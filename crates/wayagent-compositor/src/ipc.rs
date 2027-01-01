use std::collections::BTreeMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::Interest;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, oneshot, Mutex, Semaphore};
use tracing::{debug, info, warn};
use wayagent_a11y::{A11yBridge, ClickRefOutcome};
use wayagent_launcher::append_chromium_flags;
use wayagent_portal::PortalManager;
use wayagent_proto::framing::memfd_ipc;
use wayagent_proto::{
    encode_frame, validate_batch, A11yTree, Action, ClientMessage, ErrorCode, ImageFormat,
    ImagePayload, ProtocolError, Rect, ServerEvent, ServerResponse, SnapshotRegion, WaitCondition, WindowInfo,
    WireError, MAX_FRAME_LEN, MAX_SETTLE_WAIT_MS, MAX_TAKEOVER_TIMEOUT_S, MAX_WAIT_FOR_MS,
};

use crate::state::CompositorCommand;

const MAX_IPC_CLIENTS: usize = 128;
const FRAME_READ_TIMEOUT: Duration = Duration::from_secs(5);
const FRAME_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

pub struct ActiveTakeoverHandle {
    pub session_id: String,
    pub window_id: String,
    pub locked_pid: u32,
    pub shutdown_tx: Option<oneshot::Sender<()>>,
}

pub struct IpcContext {
    pub socket_path: PathBuf,
    pub cmd_tx: calloop::channel::Sender<CompositorCommand>,
    pub event_tx: crate::events::EventBus,
    pub session_env: BTreeMap<String, String>,
    pub a11y: Option<A11yBridge>,
    pub portal: Option<PortalManager>,
    pub takeover: Mutex<Option<ActiveTakeoverHandle>>,
    pub takeover_config: wayagent_takeover::TakeoverConfig,
}

/// Shared `desktop_wait` condition matching, used for both the replayed
/// history and the live broadcast receiver.
fn event_matches(condition: &WaitCondition, ev: &ServerEvent) -> bool {
    match (condition, ev) {
        (WaitCondition::Settled { window_id, .. }, ServerEvent::SurfaceSettled { window_id: wid, .. }) => wid == window_id,
        (WaitCondition::WindowOpened { app_id }, ServerEvent::WindowOpened { app_id: a, .. }) => {
            app_id.as_ref().map(|want| a.contains(want)).unwrap_or(true)
        }
        (WaitCondition::TreeChanged { window_id, since_rev }, ServerEvent::TreeChanged { window_id: wid, state_rev, .. }) => {
            wid == window_id && since_rev.map(|r| *state_rev > r).unwrap_or(true)
        }
        (WaitCondition::PortalRequest, ServerEvent::PortalRequest { .. }) => true,
        (WaitCondition::HumanTakeoverCompleted { session_id }, ServerEvent::HumanTakeoverCompleted { session_id: sid, .. }) => sid == session_id,
        _ => false,
    }
}

pub async fn run_ipc_server(ctx: Arc<IpcContext>) -> Result<()> {
    if ctx.socket_path.exists() {
        let _ = std::fs::remove_file(&ctx.socket_path);
    }
    let listener = UnixListener::bind(&ctx.socket_path)
        .with_context(|| format!("bind IPC socket {}", ctx.socket_path.display()))?;
    std::fs::set_permissions(&ctx.socket_path, std::fs::Permissions::from_mode(0o600))?;
    info!(socket = %ctx.socket_path.display(), "wayagentd IPC server listening");

    let conn_limit = Arc::new(Semaphore::new(MAX_IPC_CLIENTS));

    loop {
        let permit = match conn_limit.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => break,
        };
        match listener.accept().await {
            Ok((stream, _)) => {
                let ctx_clone = ctx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(e) = handle_client(stream, ctx_clone).await {
                        debug!(error = %e, "IPC client disconnected");
                    }
                });
            }
            Err(e) => {
                drop(permit);
                warn!(error = %e, "IPC accept error; continuing");
                // Back off briefly on fd/memory exhaustion instead of spinning or exiting.
                let is_resource_err = matches!(
                    e.raw_os_error(),
                    Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
                );
                if is_resource_err {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }
    Ok(())
}

async fn recv_frame_async(stream: &UnixStream) -> Result<(Vec<u8>, Option<OwnedFd>), ProtocolError> {
    let mut hdr = [0u8; 4];
    let mut read_hdr = 0usize;
    let mut received_fd: Option<OwnedFd> = None;

    // Wait indefinitely for the first byte of the next frame (0 blocking threads).
    while read_hdr == 0 {
        stream.readable().await?;
        match stream.try_io(Interest::READABLE, || {
            memfd_ipc::recv_chunk_with_fd(stream.as_raw_fd(), &mut hdr[..], &mut received_fd)
        }) {
            Ok(0) => {
                return Err(ProtocolError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "peer closed socket",
                )));
            }
            Ok(n) => read_hdr += n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(ProtocolError::Io(e)),
        }
    }

    // Once the first byte arrives, enforce a bounded deadline for the rest of the frame.
    let rest = async {
        while read_hdr < 4 {
            stream.readable().await?;
            match stream.try_io(Interest::READABLE, || {
                memfd_ipc::recv_chunk_with_fd(
                    stream.as_raw_fd(),
                    &mut hdr[read_hdr..],
                    &mut received_fd,
                )
            }) {
                Ok(0) => {
                    return Err(ProtocolError::Io(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "peer closed socket mid-header",
                    )));
                }
                Ok(n) => read_hdr += n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(e) => return Err(ProtocolError::Io(e)),
            }
        }

        let len = u32::from_be_bytes(hdr) as usize;
        if len > MAX_FRAME_LEN {
            return Err(ProtocolError::FrameTooLarge(len, MAX_FRAME_LEN));
        }

        let mut payload = vec![0u8; len];
        let mut read_body = 0usize;
        while read_body < len {
            stream.readable().await?;
            match stream.try_io(Interest::READABLE, || {
                memfd_ipc::recv_chunk_with_fd(
                    stream.as_raw_fd(),
                    &mut payload[read_body..],
                    &mut received_fd,
                )
            }) {
                Ok(0) => {
                    return Err(ProtocolError::Io(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "peer closed socket mid-frame",
                    )));
                }
                Ok(n) => read_body += n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(e) => return Err(ProtocolError::Io(e)),
            }
        }
        Ok((payload, received_fd))
    };

    tokio::time::timeout(FRAME_READ_TIMEOUT, rest)
        .await
        .map_err(|_| {
            ProtocolError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out reading IPC frame",
            ))
        })?
}

async fn send_response_async(
    stream: &UnixStream,
    resp: &ServerResponse,
    memfd_bytes: Option<&[u8]>,
) -> Result<()> {
    let frame = encode_frame(resp)?;
    let memfd = match memfd_bytes {
        Some(bytes) => Some(memfd_ipc::create_sealed_memfd("wayagent-frame", bytes)?),
        None => None,
    };
    let attached_fd = memfd.as_ref().map(|f| f.as_raw_fd());

    let write_fut = async {
        let mut sent_header = 0usize;
        while sent_header < 4 {
            stream.writable().await?;
            let fd_opt = if sent_header == 0 { attached_fd } else { None };
            match stream.try_io(Interest::WRITABLE, || {
                memfd_ipc::send_chunk_with_fd(
                    stream.as_raw_fd(),
                    &frame[sent_header..4],
                    fd_opt,
                )
            }) {
                Ok(0) => {
                    return Err(anyhow::anyhow!("socket closed during header send"));
                }
                Ok(n) => sent_header += n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(e) => return Err(e.into()),
            }
        }

        let mut offset = 4usize;
        while offset < frame.len() {
            stream.writable().await?;
            match stream.try_io(Interest::WRITABLE, || {
                memfd_ipc::send_chunk_with_fd(stream.as_raw_fd(), &frame[offset..], None)
            }) {
                Ok(0) => {
                    return Err(anyhow::anyhow!("socket closed during payload send"));
                }
                Ok(n) => offset += n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Ok::<(), anyhow::Error>(())
    };

    tokio::time::timeout(FRAME_WRITE_TIMEOUT, write_fut)
        .await
        .map_err(|_| anyhow::anyhow!("timed out writing IPC response"))??;
    Ok(())
}

async fn handle_client(stream: UnixStream, ctx: Arc<IpcContext>) -> Result<()> {
    loop {
        let (payload, _fd) = match recv_frame_async(&stream).await {
            Ok(v) => v,
            Err(ProtocolError::FrameTooLarge(len, max)) => {
                let resp = ServerResponse::Error {
                    error: WireError::new(
                        ErrorCode::ErrInvalidAction,
                        format!("frame length {len} exceeds maximum {max}"),
                    ),
                };
                let _ = send_response_async(&stream, &resp, None).await;
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        };

        let msg: ClientMessage = match serde_json::from_slice(&payload) {
            Ok(m) => m,
            Err(e) => {
                let resp = ServerResponse::Error {
                    error: WireError::new(ErrorCode::ErrInvalidAction, format!("bad JSON: {e}")),
                };
                send_response_async(&stream, &resp, None).await?;
                continue;
            }
        };

        match msg {
            ClientMessage::Subscribe { filter } => {
                send_response_async(&stream, &ServerResponse::Subscribed, None).await?;
                let mut rx = ctx.event_tx.subscribe();
                let mut drain_buf = [0u8; 64];
                loop {
                    tokio::select! {
                        res = rx.recv() => {
                            match res {
                                Ok(ev) => {
                                    if filter.matches(&ev) {
                                        send_response_async(
                                            &stream,
                                            &ServerResponse::Event { event: ev },
                                            None,
                                        )
                                        .await?;
                                    }
                                }
                                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(broadcast::error::RecvError::Closed) => break,
                            }
                        }
                        readable = stream.readable() => {
                            if readable.is_err() {
                                break;
                            }
                            match stream.try_read(&mut drain_buf) {
                                Ok(0) => break, // Peer closed connection
                                Ok(_) => {}
                                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                                Err(_) => break,
                            }
                        }
                    }
                }
                return Ok(());
            }
            other => {
                let (resp, img_bytes) = dispatch_message(other, &ctx).await;
                send_response_async(&stream, &resp, img_bytes.as_deref()).await?;
            }
        }
    }
}

async fn dispatch_message(
    msg: ClientMessage,
    ctx: &Arc<IpcContext>,
) -> (ServerResponse, Option<Vec<u8>>) {
    match msg {
        ClientMessage::GetState {
            window_id,
            include_bboxes,
        } => match refresh_state(ctx, window_id, include_bboxes).await {
            Ok((state_rev, windows, trees)) => (
                ServerResponse::State {
                    state_rev,
                    windows,
                    trees,
                },
                None,
            ),
            Err(error) => (ServerResponse::Error { error }, None),
        },
        ClientMessage::Snapshot {
            window_id,
            region,
            grid_overlay,
        } => {
            let (tx, rx) = oneshot::channel();
            if ctx
                .cmd_tx
                .send(CompositorCommand::CaptureFrame {
                    window_id,
                    region,
                    reply: tx,
                })
                .is_err()
            {
                return (
                    ServerResponse::Error {
                        error: WireError::new(ErrorCode::ErrInternal, "compositor channel closed"),
                    },
                    None,
                );
            }
            match rx.await {
                Ok(Ok(cap)) => {
                    let should_grid = grid_overlay;
                    let rgba = if should_grid {
                        match wayagent_vision::apply_som_grid(&cap.rgba, cap.width, cap.height) {
                            Ok(g) => g,
                            Err(e) => {
                                return (
                                    ServerResponse::Error {
                                        error: WireError::new(
                                            ErrorCode::ErrInternal,
                                            format!("grid overlay failed: {e}"),
                                        ),
                                    },
                                    None,
                                );
                            }
                        }
                    } else {
                        cap.rgba
                    };
                    match wayagent_vision::encode_rgba(rgba, cap.width, cap.height, ImageFormat::Png)
                    {
                        Ok(png_bytes) => {
                            let header = ImagePayload::memfd_header(
                                cap.width,
                                cap.height,
                                ImageFormat::Png,
                                png_bytes.len(),
                            );
                            (
                                ServerResponse::SnapshotResult {
                                    state_rev: cap.state_rev,
                                    window_id: cap.window_id,
                                    grid_applied: should_grid,
                                    image: header,
                                },
                                Some(png_bytes),
                            )
                        }
                        Err(e) => (
                            ServerResponse::Error {
                                error: WireError::new(
                                    ErrorCode::ErrInternal,
                                    format!("encode PNG failed: {e}"),
                                ),
                            },
                            None,
                        ),
                    }
                }
                Ok(Err(err)) => (ServerResponse::Error { error: err }, None),
                Err(_) => (
                    ServerResponse::Error {
                        error: WireError::new(ErrorCode::ErrInternal, "compositor dropped reply"),
                    },
                    None,
                ),
            }
        }
        ClientMessage::ExecuteBatch {
            expected_rev,
            window_id,
            actions,
            wait_settle_ms,
            return_dirty_crop,
        } => {
            if let Err(e) = validate_batch(&actions) {
                return (
                    ServerResponse::Error {
                        error: WireError::new(ErrorCode::ErrInvalidAction, e.to_string()),
                    },
                    None,
                );
            }
            if let Some(wait_ms) = wait_settle_ms {
                if wait_ms > MAX_SETTLE_WAIT_MS {
                    return (
                        ServerResponse::Error {
                            error: WireError::new(
                                ErrorCode::ErrInvalidAction,
                                format!(
                                    "wait_settle_ms ({wait_ms}) exceeds maximum {MAX_SETTLE_WAIT_MS}"
                                ),
                            ),
                        },
                        None,
                    );
                }
            }

            let mut batch = Batch {
                ctx,
                window_id: &window_id,
                rev: expected_rev,
                executed: 0,
                dirty: None,
                pending: Vec::new(),
                click_done: false,
                text_entered: false,
                keys_from: None,
            };
            let events = ctx.event_tx.subscribe();
            if let Err(mut error) = batch.run(actions).await {
                error.executed_actions = Some(batch.executed);
                return (ServerResponse::Error { error }, None);
            }
            let (new_rev, executed_actions) = (batch.rev, batch.executed);
            let batch_click_done = batch.click_done;
            let mut last_dirty = batch.dirty;

            let mut settled = false;
            if let Some(wait_ms) = wait_settle_ms {
                // After a semantic click the response may already be drawn; otherwise only
                // what happens from here on answers the last input.
                let mut rx = if batch_click_done { events } else { ctx.event_tx.subscribe() };
                let deadline = tokio::time::sleep(Duration::from_millis(wait_ms));
                tokio::pin!(deadline);
                loop {
                    tokio::select! {
                        _ = &mut deadline => break,
                        res = rx.recv() => {
                            if let Ok(ServerEvent::SurfaceSettled { window_id: wid, dirty_rect, .. }) = res {
                                if wid == window_id {
                                    settled = true;
                                    if dirty_rect.is_some() {
                                        last_dirty = dirty_rect;
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
            }

            let (dirty_crop, memfd_bytes) = if return_dirty_crop {
                let (tx, rx) = oneshot::channel();
                let _ = ctx.cmd_tx.send(CompositorCommand::CaptureFrame {
                    window_id: window_id.clone(),
                    region: SnapshotRegion::DirtyOnly,
                    reply: tx,
                });
                if let Ok(Ok(cap)) = rx.await {
                    if let Ok(png) = wayagent_vision::encode_rgba(
                        cap.rgba,
                        cap.width,
                        cap.height,
                        ImageFormat::Png,
                    ) {
                        (
                            Some(ImagePayload::memfd_header(
                                cap.width,
                                cap.height,
                                ImageFormat::Png,
                                png.len(),
                            )),
                            Some(png),
                        )
                    } else {
                        (None, None)
                    }
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            };

            let (tx, rx) = oneshot::channel();
            let _ = ctx.cmd_tx.send(CompositorCommand::CheckRev { reply: tx });
            let current_rev = rx.await.ok().filter(|rev| *rev != new_rev);

            (
                ServerResponse::BatchResult {
                    new_rev,
                    current_rev,
                    executed_actions,
                    settled,
                    compact_tree: None,
                    dirty_rect: last_dirty,
                    dirty_crop,
                },
                memfd_bytes,
            )
        }
        ClientMessage::LaunchApp { cmd, env } => {
            if cmd.is_empty() {
                return (
                    ServerResponse::Error {
                        error: WireError::new(ErrorCode::ErrInvalidAction, "empty cmd"),
                    },
                    None,
                );
            }
            let final_cmd = append_chromium_flags(&cmd);
            let mut command = Command::new(&final_cmd[0]);
            command
                .args(&final_cmd[1..])
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("DBUS_SESSION_BUS_ADDRESS")
                .env_remove("AT_SPI_BUS_ADDRESS")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit());
            for (k, v) in &ctx.session_env {
                command.env(k, v);
            }
            for (k, v) in env {
                command.env(k, v);
            }
            wayagent_launcher::session::configure_child_pdeathsig(&mut command);
            match tokio::process::Command::from(command).spawn() {
                Ok(mut child) => {
                    let pid = child.id().unwrap_or(0);
                    info!(pid, cmd = ?final_cmd, "launched app inside isolated session");
                    tokio::spawn(async move {
                        let _ = child.wait().await;
                    });
                    (ServerResponse::AppLaunched { pid }, None)
                }
                Err(e) => (
                    ServerResponse::Error {
                        error: WireError::new(
                            ErrorCode::ErrInvalidAction,
                            format!("failed to spawn {}: {e}", final_cmd[0]),
                        ),
                    },
                    None,
                ),
            }
        }
        ClientMessage::WaitFor {
            condition,
            timeout_ms,
        } => {
            if timeout_ms > MAX_WAIT_FOR_MS {
                return (
                    ServerResponse::Error {
                        error: WireError::new(
                            ErrorCode::ErrInvalidAction,
                            format!("timeout_ms ({timeout_ms}) exceeds maximum {MAX_WAIT_FOR_MS}"),
                        ),
                    },
                    None,
                );
            }
            let deadline = tokio::time::sleep(Duration::from_millis(timeout_ms));
            tokio::pin!(deadline);

            if let WaitCondition::Settled {
                ref window_id,
                quiet_ms,
            } = condition
            {
                let (tx, rx) = oneshot::channel();
                if ctx
                    .cmd_tx
                    .send(CompositorCommand::CheckSettled {
                        window_id: window_id.clone(),
                        quiet_ms: quiet_ms.unwrap_or(150),
                        reply: tx,
                    })
                    .is_ok()
                {
                    tokio::select! {
                        _ = &mut deadline => {
                            return (ServerResponse::WaitResult { matched: false, event: None }, None);
                        }
                        res = rx => {
                            if let Ok(Some((state_rev, dirty_rect))) = res {
                                return (
                                    ServerResponse::WaitResult {
                                        matched: true,
                                        event: Some(ServerEvent::SurfaceSettled {
                                            state_rev,
                                            window_id: window_id.clone(),
                                            dirty_rect,
                                        }),
                                    },
                                    None,
                                );
                            }
                        }
                    }
                }
            }
            // Subscribe first, then replay: an event sent in between lands in
            // either `rx` or the history, never in neither.
            let mut rx = ctx.event_tx.subscribe();
            if let Some(ev) = replay_event(ctx, &condition).await {
                return (ServerResponse::WaitResult { matched: true, event: Some(ev) }, None);
            }
            let live = async {
                loop {
                    match rx.recv().await {
                        Ok(ev) if event_matches(&condition, &ev) => return ev,
                        Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
                        _ => {}
                    }
                }
            };
            let crawl = async {
                match &condition {
                    WaitCondition::TreeChanged { window_id, .. } => watch_tree(ctx, window_id).await,
                    _ => std::future::pending().await,
                }
            };
            let named_window = async {
                match &condition {
                    WaitCondition::WindowOpened { app_id: Some(name) } => named_window(ctx, name).await,
                    _ => std::future::pending().await,
                }
            };
            let own_dialog = async {
                match &condition {
                    WaitCondition::PortalRequest => own_file_dialog(ctx).await,
                    _ => std::future::pending().await,
                }
            };
            let (matched, event) = tokio::select! {
                ev = live => (true, Some(ev)),
                ev = named_window => (true, Some(ev)),
                ev = own_dialog => (false, Some(ev)),
                _ = crawl => (false, None),
                _ = &mut deadline => (false, None),
            };
            (ServerResponse::WaitResult { matched, event }, None)
        }
        ClientMessage::RespondPortal { request_id, result } => {
            let Some(ref portal) = ctx.portal else {
                return (
                    ServerResponse::Error {
                        error: WireError::new(ErrorCode::ErrInternal, "portal service unavailable"),
                    },
                    None,
                );
            };
            match portal.respond(&request_id, result).await {
                Ok(()) => (ServerResponse::PortalResponded { request_id }, None),
                Err(e) => {
                    warn!(%request_id, error = %e, "RespondPortal failed");
                    (
                        ServerResponse::Error {
                            error: WireError::new(ErrorCode::ErrPortalNotFound, e.to_string()),
                        },
                        None,
                    )
                }
            }
        }
        ClientMessage::RequestTakeover {
            window_id,
            reason,
            timeout_s,
        } => {
            if timeout_s == 0 || timeout_s > MAX_TAKEOVER_TIMEOUT_S {
                return (
                    ServerResponse::Error {
                        error: WireError::new(
                            ErrorCode::ErrInvalidAction,
                            format!(
                                "timeout_s ({timeout_s}) must be in 1..={MAX_TAKEOVER_TIMEOUT_S}"
                            ),
                        ),
                    },
                    None,
                );
            }
            if ctx.takeover.lock().await.is_some() {
                return (
                    ServerResponse::Error {
                        error: WireError::new(
                            ErrorCode::ErrHumanControlActive,
                            "another human takeover session is already active",
                        ),
                    },
                    None,
                );
            }
            let session_id = format!("tk-{}", uuid::Uuid::new_v4().simple());
            let (tx, rx) = oneshot::channel();
            if ctx
                .cmd_tx
                .send(CompositorCommand::StartTakeover {
                    session_id: session_id.clone(),
                    window_id: window_id.clone(),
                    reason: reason.clone(),
                    reply: tx,
                })
                .is_err()
            {
                return (
                    ServerResponse::Error {
                        error: WireError::new(ErrorCode::ErrInternal, "compositor channel closed"),
                    },
                    None,
                );
            }
            let (locked_pid, _rev) = match rx.await {
                Ok(Ok(v)) => v,
                Ok(Err(err)) => return (ServerResponse::Error { error: err }, None),
                Err(_) => {
                    return (
                        ServerResponse::Error {
                            error: WireError::new(
                                ErrorCode::ErrInternal,
                                "compositor dropped StartTakeover reply",
                            ),
                        },
                        None,
                    )
                }
            };

            // Privacy curtain: drop all AT-SPI2 events & crawls for locked PID
            if let Some(ref a11y) = ctx.a11y {
                a11y.lock_pid(locked_pid).await;
            }

            let (tk_tx, mut tk_rx) = tokio::sync::mpsc::channel(64);
            let handle = match wayagent_takeover::spawn_takeover_server(
                &ctx.takeover_config,
                &reason,
                tk_tx,
            )
            .await {
                Ok(h) => h,
                Err(e) => {
                    // Roll back takeover state
                    let (rtx, _rrx) = oneshot::channel();
                    let _ = ctx.cmd_tx.send(CompositorCommand::EndTakeover {
                        session_id: session_id.clone(),
                        reply: rtx,
                    });
                    if let Some(ref a11y) = ctx.a11y {
                        a11y.unlock_pid(locked_pid).await;
                    }
                    return (
                        ServerResponse::Error {
                            error: WireError::new(
                                ErrorCode::ErrInternal,
                                format!("spawn takeover server: {e}"),
                            ),
                        },
                        None,
                    );
                }
            };

            let url = handle.url.clone();
            {
                let mut slot = ctx.takeover.lock().await;
                *slot = Some(ActiveTakeoverHandle {
                    session_id: session_id.clone(),
                    window_id: window_id.clone(),
                    locked_pid,
                    shutdown_tx: Some(handle.shutdown_tx),
                });
            }

            // Spawn background coordinator for human input, tile capture, release & timeout
            let ctx_bg = ctx.clone();
            let sid_bg = session_id.clone();
            let wid_bg = window_id.clone();
            let reason_bg = reason.clone();
            let mut win_events = ctx_bg.event_tx.subscribe();
            tokio::spawn(async move {
                let deadline = tokio::time::sleep(Duration::from_secs(timeout_s.max(1)));
                tokio::pin!(deadline);

                loop {
                    tokio::select! {
                        _ = &mut deadline => {
                            info!(session_id = %sid_bg, "takeover timed out; releasing control");
                            finish_takeover(&ctx_bg, &sid_bg, &reason_bg).await;
                            break;
                        }
                        ev = win_events.recv() => {
                            match ev {
                                Ok(ServerEvent::WindowClosed { ref window_id, .. })
                                | Ok(ServerEvent::PopupClosed { ref window_id, .. })
                                    if window_id == &wid_bg =>
                                {
                                    info!(session_id = %sid_bg, window_id = %wid_bg, "takeover window closed; releasing control");
                                    finish_takeover(&ctx_bg, &sid_bg, "window_closed").await;
                                    break;
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                    finish_takeover(&ctx_bg, &sid_bg, "compositor_closed").await;
                                    break;
                                }
                                _ => {}
                            }
                        }
                        ev = tk_rx.recv() => {
                            let Some(ev) = ev else {
                                info!(session_id = %sid_bg, "takeover channel closed; cleaning up");
                                finish_takeover(&ctx_bg, &sid_bg, "server_closed").await;
                                break;
                            };
                            match ev {
                                wayagent_takeover::TakeoverEvent::Input(action) => {
                                    let (itx, irx) = oneshot::channel();
                                    let _ = ctx_bg.cmd_tx.send(CompositorCommand::HumanInput {
                                        window_id: wid_bg.clone(),
                                        action,
                                        reply: itx,
                                    });
                                    let _ = irx.await;
                                }
                                wayagent_takeover::TakeoverEvent::RequestFrame(ftx) => {
                                    let (ctx_tx, ctx_rx) = oneshot::channel();
                                    let _ = ctx_bg.cmd_tx.send(CompositorCommand::CaptureTakeoverFrame {
                                        window_id: wid_bg.clone(),
                                        reply: ctx_tx,
                                    });
                                    if let Ok(Ok(cap)) = ctx_rx.await {
                                        let encoded = wayagent_vision::encode_rgba(
                                            cap.rgba,
                                            cap.width,
                                            cap.height,
                                            ImageFormat::Webp,
                                        ).ok();
                                        let _ = ftx.send(encoded.map(|b| (cap.width, cap.height, ImageFormat::Webp, b)));
                                    } else {
                                        let _ = ftx.send(None);
                                    }
                                }
                                wayagent_takeover::TakeoverEvent::Released => {
                                    info!(session_id = %sid_bg, "human released control");
                                    finish_takeover(&ctx_bg, &sid_bg, &reason_bg).await;
                                    break;
                                }
                            }
                        }
                    }
                }
            });

            (
                ServerResponse::TakeoverStarted {
                    session_id,
                    window_id,
                    url,
                    expires_in_s: timeout_s,
                },
                None,
            )
        }
        ClientMessage::CancelTakeover { session_id } => {
            match finish_takeover(ctx, &session_id, "cancelled").await {
                Some(rev) => (
                    ServerResponse::TakeoverCancelled {
                        session_id,
                        state_rev: rev,
                    },
                    None,
                ),
                None => (
                    ServerResponse::Error {
                        error: WireError::new(
                            ErrorCode::ErrTakeoverNotFound,
                            format!("takeover session {session_id} not active"),
                        ),
                    },
                    None,
                ),
            }
        }
        ClientMessage::Subscribe { .. } => unreachable!(),
    }
}

/// Fetch windows and re-crawl their trees, bumping `state_rev` (and emitting
/// `TreeChanged`) for every tree that differs from the previous crawl.
/// Resolves once a window goes by `name`: its app id, title or program, ignoring case.
/// Agents usually know the command they launched, and some applications (LibreOffice)
/// only set their final app id after the window has opened.
async fn named_window(ctx: &Arc<IpcContext>, name: &str) -> ServerEvent {
    let name = name.to_lowercase();
    loop {
        if let Ok((state_rev, windows)) = list_windows(ctx, None).await {
            let found = windows.into_iter().find(|w| {
                w.app_id.to_lowercase().contains(&name)
                    || w.title.to_lowercase().contains(&name)
                    || program_name(w.pid).is_some_and(|p| p.to_lowercase() == name)
            });
            if let Some(w) = found {
                return ServerEvent::WindowOpened {
                    state_rev,
                    window_id: w.window_id,
                    app_id: w.app_id,
                    title: w.title,
                };
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn program_name(pid: u32) -> Option<String> {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let program = String::from_utf8_lossy(cmdline.split(|b| *b == 0).next()?).into_owned();
    Some(program.rsplit('/').next()?.to_string())
}

/// Resolves once an application shows its own file dialog, which means that no portal
/// request is coming.
async fn own_file_dialog(ctx: &Arc<IpcContext>) -> ServerEvent {
    loop {
        tokio::time::sleep(OWN_DIALOG_POLL).await;
        let Ok((_, windows)) = list_windows(ctx, None).await else { continue };
        for w in windows.into_iter().filter(|w| w.is_popup && !w.privacy_locked) {
            // Detached, so that the wait ending mid-crawl cannot lose a detected change.
            let (task_ctx, id) = (ctx.clone(), w.window_id.clone());
            let crawl = tokio::spawn(async move { refresh_state(&task_ctx, Some(id), false).await });
            let Ok(Ok((state_rev, _, trees))) = crawl.await else {
                continue;
            };
            if trees.iter().any(|t| is_file_dialog(&t.nodes)) {
                return ServerEvent::WindowOpened {
                    state_rev,
                    window_id: w.window_id,
                    app_id: w.app_id,
                    title: w.title,
                };
            }
        }
    }
}

/// GTK3 has a role for file dialogs. GTK4 does not, so also accept a dialog with a text
/// field and a button named Save or Open. Missing one only costs the rest of the wait.
fn is_file_dialog(nodes: &[wayagent_proto::A11yNode]) -> bool {
    fn any(nodes: &[wayagent_proto::A11yNode], f: &dyn Fn(&wayagent_proto::A11yNode) -> bool) -> bool {
        nodes.iter().any(|n| f(n) || any(&n.children, f))
    }
    any(nodes, &|n| n.role == "file_chooser")
        || (any(nodes, &|n| n.states.iter().any(|s| s == "editable"))
            && any(nodes, &|n| n.role == "button" && matches!(n.name.as_str(), "Save" | "Open")))
}

async fn refresh_state(
    ctx: &Arc<IpcContext>,
    window_id: Option<String>,
    include_bboxes: bool,
) -> Result<(u64, Vec<WindowInfo>, Vec<A11yTree>), WireError> {
    let mut attempt = 1;
    loop {
        let (listed_rev, listed) = list_windows(ctx, window_id.clone()).await?;
        // Always list every window, so a dialog blocking the requested one is noticed.
        let (listed_rev, listed) = match window_id {
            Some(_) => list_windows(ctx, None).await?,
            None => (listed_rev, listed),
        };
        let mut windows = listed.clone();
        let (state_rev, trees, raced) =
            crawl_windows(ctx, window_id.as_deref(), listed_rev, &mut windows, include_bboxes).await;
        if !raced {
            return Ok((state_rev, windows, trees));
        }
        // Something changed during the crawl. Returning the newest revision with this
        // older view would let a batch through against a dialog the caller never saw.
        if attempt == MAX_STATE_ATTEMPTS {
            let (_, now) = list_windows(ctx, None).await?;
            let ids = |w: &[WindowInfo]| w.iter().map(|w| w.window_id.clone()).collect::<Vec<_>>();
            let same = ids(&now) == ids(&listed);
            return Ok((if same { state_rev } else { listed_rev }, windows, trees));
        }
        attempt += 1;
    }
}

/// Crawl the listed windows. Returns the revision after publishing their changes, and
/// whether anything else bumped the revision meanwhile.
async fn crawl_windows(
    ctx: &Arc<IpcContext>,
    only: Option<&str>,
    mut state_rev: u64,
    windows: &mut [WindowInfo],
    include_bboxes: bool,
) -> (u64, Vec<A11yTree>, bool) {
    let mut trees = Vec::new();
    let mut raced = false;
    let Some(ref a11y) = ctx.a11y else {
        return (state_rev, trees, raced);
    };
    for w in windows
        .iter_mut()
        .filter(|w| !w.privacy_locked && only.is_none_or(|id| id == w.window_id))
    {
        let Ok((mut tree, changed)) = a11y
            .crawl_window(
                &w.window_id,
                w.pid,
                &w.app_id,
                &w.title,
                w.width,
                w.height,
                state_rev,
                include_bboxes,
            )
            .await
        else {
            continue;
        };
        w.a11y_node_count = tree.node_count;
        if changed {
            let (btx, brx) = oneshot::channel();
            let _ = ctx.cmd_tx.send(CompositorCommand::BumpRevFromA11y {
                window_id: w.window_id.clone(),
                node_count: tree.node_count,
                reply: btx,
            });
            if let Ok(new_rev) = brx.await {
                let old_prefix = format!("# rev={state_rev} ");
                if tree.compact_text.starts_with(&old_prefix) {
                    tree.compact_text
                        .replace_range(0..old_prefix.len(), &format!("# rev={new_rev} "));
                }
                raced |= new_rev != state_rev + 1;
                state_rev = new_rev;
                tree.state_rev = new_rev;
                let _ = ctx.event_tx.send(ServerEvent::TreeChanged {
                    state_rev: new_rev,
                    window_id: w.window_id.clone(),
                    hash: tree.hash.clone(),
                    compact_tree: tree.compact_text.clone(),
                });
            }
        }
        trees.push(tree);
    }
    let (tx, rx) = oneshot::channel();
    let _ = ctx.cmd_tx.send(CompositorCommand::CheckRev { reply: tx });
    if let Ok(now) = rx.await {
        raced |= now != state_rev;
    }
    (state_rev, trees, raced)
}

async fn list_windows(
    ctx: &IpcContext,
    window_id: Option<String>,
) -> Result<(u64, Vec<WindowInfo>), WireError> {
    let (tx, rx) = oneshot::channel();
    ctx.cmd_tx
        .send(CompositorCommand::GetState {
            window_id,
            reply: tx,
        })
        .map_err(|_| WireError::new(ErrorCode::ErrInternal, "compositor channel closed"))?;
    rx.await
        .map_err(|_| WireError::new(ErrorCode::ErrInternal, "compositor dropped reply"))?
}

/// Find a past event that satisfies `condition` and still holds.
async fn replay_event(ctx: &IpcContext, condition: &WaitCondition) -> Option<ServerEvent> {
    let open_windows = match condition {
        // Portals replay their own pending queue.
        WaitCondition::PortalRequest => return ctx.portal.as_ref()?.first_pending_event().await,
        // Without a baseline revision, "changed" can only mean "from now on".
        WaitCondition::TreeChanged { since_rev: None, .. } => return None,
        WaitCondition::WindowOpened { .. } => list_windows(ctx, None).await.ok()?.1,
        _ => Vec::new(),
    };
    ctx.event_tx.history().into_iter().rev().find(|ev| {
        event_matches(condition, ev)
            && match ev {
                ServerEvent::WindowOpened { window_id, .. } => {
                    open_windows.iter().any(|w| &w.window_id == window_id)
                }
                _ => true,
            }
    })
}

/// Re-crawl a window while someone waits for its tree to change; `refresh_state`
/// emits the event. Never returns.
async fn watch_tree(ctx: &Arc<IpcContext>, window_id: &str) {
    const MIN_INTERVAL: Duration = Duration::from_millis(150);
    // Accessibility changes are not always accompanied by a redraw.
    const MAX_INTERVAL: Duration = Duration::from_secs(1);

    let mut commits = ctx.event_tx.subscribe_commits();
    loop {
        commits.borrow_and_update();
        let started = tokio::time::Instant::now();
        // Detached, so that a wait ending mid-crawl cannot lose the change it found.
        let (task_ctx, wid) = (ctx.clone(), window_id.to_string());
        let _ = tokio::spawn(async move { refresh_state(&task_ctx, Some(wid), false).await }).await;
        // Spend at most about half the time crawling, however large the tree is.
        tokio::time::sleep(started.elapsed().max(MIN_INTERVAL)).await;
        let _ = tokio::time::timeout(MAX_INTERVAL, commits.changed()).await;
    }
}

async fn finish_takeover(ctx: &Arc<IpcContext>, session_id: &str, reason: &str) -> Option<u64> {
    let handle = {
        let mut slot = ctx.takeover.lock().await;
        match slot.as_ref() {
            Some(h) if h.session_id == session_id => slot.take(),
            _ => None,
        }
    }?;

    // 1. Shut down axum HTTP/WS server & revoke token immediately
    if let Some(tx) = handle.shutdown_tx {
        let _ = tx.send(());
    }

    // 2. Restore AgentControl, clear transient clipboard, bump state_rev
    let (tx, rx) = oneshot::channel();
    let _ = ctx.cmd_tx.send(CompositorCommand::EndTakeover {
        session_id: session_id.to_string(),
        reply: tx,
    });
    let (window_id, state_rev) = match rx.await {
        Ok(Ok(v)) => v,
        _ => (handle.window_id.clone(), 0),
    };

    // 3. Re-enable AT-SPI2 for the unlocked PID & fetch fresh post-login tree
    let mut compact_tree = None;
    if let Some(ref a11y) = ctx.a11y {
        a11y.unlock_pid(handle.locked_pid).await;
        let (stx, srx) = oneshot::channel();
        if ctx
            .cmd_tx
            .send(CompositorCommand::GetState {
                window_id: Some(window_id.clone()),
                reply: stx,
            })
            .is_ok()
        {
            if let Ok(Ok((_, wins))) = srx.await {
                if let Some(w) = wins.first() {
                    if let Ok((tree, _)) = a11y
                        .crawl_window(
                            &w.window_id,
                            w.pid,
                            &w.app_id,
                            &w.title,
                            w.width,
                            w.height,
                            state_rev,
                            false,
                        )
                        .await
                    {
                        compact_tree = Some(tree.compact_text);
                    }
                }
            }
        }
    }

    // 4. Emit HumanTakeoverCompleted wake event
    let _ = ctx.event_tx.send(ServerEvent::HumanTakeoverCompleted {
        session_id: session_id.to_string(),
        window_id,
        state_rev,
        reason: reason.to_string(),
        compact_tree,
    });

    Some(state_rev)
}

/// GTK4 buttons play a 250 ms press animation before a semantic click takes effect.
const SEMANTIC_CLICK_DELAY: Duration = Duration::from_millis(300);

/// How long an application gets to lay out its window again, at least and at most.
const LAYOUT_DELAY: Duration = Duration::from_millis(100);
const LAYOUT_LIMIT: Duration = Duration::from_millis(600);

/// Calc occasionally needed more than 200 ms.
const CLICK_TO_KEY_DELAY: Duration = Duration::from_millis(500);

/// Longer text is pasted, as are line breaks and characters that are not on the keyboard.
const MAX_KEYED_TEXT: usize = 256;

/// The same inside web pages. React drops a key after 50 updates in a row (error 185), and
/// keys that come in quickly are such a row if the page updates something with the text.
const MAX_KEYED_WEB_TEXT: usize = 40;

/// Browsers pass the text on to another process before it appears.
const PASTE_INSERT_DELAY: Duration = Duration::from_millis(200);

/// Two clicks in the same instant are not always taken for a double click.
const DOUBLE_CLICK_GAP: Duration = Duration::from_millis(80);

/// GTK's file dialogs look up a typed path first and ignore a click on Save until then.
const TEXT_TO_CLICK_DELAY: Duration = Duration::from_millis(250);

const ARRIVE_TO_SCROLL_DELAY: Duration = Duration::from_millis(50);
const SHORTCUT_TO_TEXT_DELAY: Duration = Duration::from_millis(300);

/// Leaves a portal request time to arrive first.
const OWN_DIALOG_POLL: Duration = Duration::from_millis(1000);

/// How often to retry a state read that raced with a window opening or closing.
const MAX_STATE_ATTEMPTS: usize = 3;

/// Whether a key press may open or focus something else. Selecting everything, moving the
/// caret and plain letters do not.
fn may_move_focus(action: &Action) -> bool {
    let Action::PressKey { keysym, modifiers } = action else {
        return false;
    };
    let (key, extra) = wayagent_proto::parse_key(keysym);
    let shortcut = modifiers
        .iter()
        .chain(&extra)
        .any(|m| !matches!(m, wayagent_proto::Modifier::Shift));
    let function_key = key.len() > 1 && key.starts_with(['F', 'f']) && key[1..].parse::<u8>().is_ok();
    (shortcut && !key.eq_ignore_ascii_case("a")) || key.eq_ignore_ascii_case("return") || function_key
}

/// One `ExecuteBatch` in progress.
struct Batch<'a> {
    ctx: &'a Arc<IpcContext>,
    window_id: &'a str,
    rev: u64,
    executed: usize,
    dirty: Option<Rect>,
    /// Compositor input not sent yet. The flag marks the step that completes a
    /// requested action, since one action can expand into several steps.
    pending: Vec<(Action, bool)>,
    /// The batch ended with a semantic click that the application has had time to handle.
    click_done: bool,
    text_entered: bool,
    /// When a focus change made by this batch has had time to happen.
    keys_from: Option<tokio::time::Instant>,
}

impl Batch<'_> {
    async fn run(&mut self, actions: Vec<Action>) -> Result<(), WireError> {
        self.check().await?;
        for action in actions {
            match action {
                Action::WaitMs { ms } => {
                    self.flush().await?;
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    self.executed += 1;
                }
                Action::ClickRef { ref_id, button } => {
                    if std::mem::take(&mut self.text_entered) {
                        self.flush().await?;
                        tokio::time::sleep(TEXT_TO_CLICK_DELAY).await;
                    }
                    self.let_layout_land(&ref_id).await?;
                    let mut a11y = self.ready_for_semantic_action().await?;
                    if let Some((x, y)) = a11y.closed_list_of(self.window_id, &ref_id).await {
                        // The options of a closed list are in the tree but not on screen.
                        self.pending.push((Action::ClickPos { x, y, button }, false));
                        self.flush().await?;
                        tokio::time::sleep(CLICK_TO_KEY_DELAY).await;
                        a11y = self.ready_for_semantic_action().await?;
                        if a11y.closed_list_of(self.window_id, &ref_id).await.is_some() {
                            return Err(WireError::new(
                                ErrorCode::ErrInvalidAction,
                                format!("{ref_id} is an option of a list that was closed. The list has been clicked: call desktop_state and pick the option from the open list"),
                            ));
                        }
                    }
                    // Accessibility actions stand for the left button only.
                    if button != wayagent_proto::MouseButton::Left {
                        let bbox = a11y.ref_bbox(self.window_id, &ref_id).await.ok_or_else(|| {
                            WireError::new(
                                ErrorCode::ErrRefNotFound,
                                format!("{ref_id} not found, or it has no position on screen"),
                            )
                        })?;
                        let (x, y) = bbox.center();
                        self.pending.push((Action::ClickPos { x, y, button }, true));
                        continue;
                    }
                    match a11y.click_ref(self.window_id, &ref_id).await {
                        Ok(ClickRefOutcome::ExecutedSemantically) => {
                            self.executed += 1;
                            tokio::time::sleep(SEMANTIC_CLICK_DELAY).await;
                            self.click_done = true;
                        }
                        Ok(ClickRefOutcome::FallbackClickPos(x, y)) => {
                            self.pending.push((Action::ClickPos { x, y, button }, true));
                        }
                        Ok(ClickRefOutcome::PickOption(steps)) => {
                            self.let_click_land().await?;
                            let arrow = if steps < 0 { "Up" } else { "Down" };
                            for _ in 0..steps.abs() {
                                self.pending.push((press(arrow, vec![]), false));
                            }
                            self.pending.push((press("Return", vec![]), true));
                        }
                        Ok(ClickRefOutcome::PressShortcut(key, modifiers)) => {
                            self.let_click_land().await?;
                            self.pending.push((press(&key, modifiers), true));
                        }
                        Err(e) => {
                            return Err(WireError::new(ErrorCode::ErrRefNotFound, e.to_string()))
                        }
                    }
                }
                Action::TypeText {
                    ref_id: Some(ref_id),
                    text,
                    replace,
                    submit,
                } => {
                    self.let_layout_land(&ref_id).await?;
                    let replace = match replace {
                        Some(replace) => replace,
                        // A person who confirms a one-line field with Return means what they
                        // typed, not that behind what was there: an address, a cell, a search.
                        None if submit => {
                            let a11y = self.ready_for_semantic_action().await?;
                            a11y.is_one_line_field(self.window_id, &ref_id).await
                        }
                        None => false,
                    };
                    self.type_into_ref(&ref_id, text, replace, submit).await?;
                    self.text_entered = true;
                }
                Action::TypeText {
                    ref_id: None,
                    text,
                    replace,
                    submit,
                } => {
                    let replace = replace.unwrap_or(false);
                    // Short text is typed as keys anyway.
                    if !replace && crate::input::types_via_clipboard(&text) && self.on_sheet().await? {
                        self.type_into_cells(&text, submit).await?;
                    } else {
                        self.type_into_focus(text, replace, submit, None).await?;
                    }
                    self.text_entered = true;
                }
                key @ Action::PressKey { .. } => {
                    self.let_click_land().await?;
                    self.pending.push((key, true));
                }
                Action::DoubleClick { ref_id, mut x, mut y } => {
                    if let Some(ref_id) = ref_id {
                        self.let_layout_land(&ref_id).await?;
                        let a11y = self.ready_for_semantic_action().await?;
                        (x, y) = a11y.double_click_point(self.window_id, &ref_id).await.ok_or_else(|| {
                            WireError::new(
                                ErrorCode::ErrRefNotFound,
                                format!("{ref_id} not found, or it has no position on screen"),
                            )
                        })?;
                    }
                    self.flush().await?;
                    let click = Action::ClickPos { x, y, button: wayagent_proto::MouseButton::Left };
                    self.pending.push((click.clone(), false));
                    self.flush().await?;
                    tokio::time::sleep(DOUBLE_CLICK_GAP).await;
                    self.pending.push((click, true));
                    self.flush().await?;
                    // It usually opens something that the next action is meant for.
                    tokio::time::sleep(CLICK_TO_KEY_DELAY).await;
                }
                Action::DragRef { from_ref, to_ref, button } => {
                    self.let_layout_land(&from_ref).await?;
                    let a11y = self.ready_for_semantic_action().await?;
                    let mut ends = [(0, 0); 2];
                    // The target first: finding an element may scroll the page to it.
                    for (end, ref_id) in ends.iter_mut().zip([&to_ref, &from_ref]) {
                        let bbox = a11y.ref_bbox(self.window_id, ref_id).await.ok_or_else(|| {
                            WireError::new(
                                ErrorCode::ErrRefNotFound,
                                format!("{ref_id} not found, or it has no position on screen"),
                            )
                        })?;
                        *end = bbox.center();
                    }
                    let [_, (x1, y1)] = ends;
                    let target = a11y.position(self.window_id, &to_ref).await;
                    let (x2, y2) = target.map_or(ends[0], |bbox| bbox.center());
                    self.pending.push((Action::Drag { x1, y1, x2, y2, button }, true));
                    self.flush().await?;
                    tokio::time::sleep(crate::input::DRAG_TIME).await;
                }
                drag @ Action::Drag { .. } => {
                    self.pending.push((drag, true));
                    self.flush().await?;
                    tokio::time::sleep(crate::input::DRAG_TIME).await;
                }
                Action::Scroll { x, y, dx, dy } => {
                    // Firefox loses a scroll that comes along with the pointer's arrival.
                    let arrive = Action::Scroll { x, y, dx: 0.0, dy: 0.0 };
                    self.pending.push((arrive, false));
                    self.flush().await?;
                    tokio::time::sleep(ARRIVE_TO_SCROLL_DELAY).await;
                    self.pending.push((Action::Scroll { x, y, dx, dy }, true));
                }
                other => self.pending.push((other, true)),
            }
        }
        self.flush().await
    }

    /// An action can move what follows it: choosing an option closes the list and the page
    /// below it shifts. Before a later action of the batch, let that happen and wait until
    /// the element stays in place, or its old position would be clicked.
    async fn let_layout_land(&mut self, ref_id: &str) -> Result<(), WireError> {
        self.flush().await?;
        if self.executed == 0 {
            return Ok(());
        }
        let a11y = self.ready_for_semantic_action().await?;
        tokio::time::sleep(LAYOUT_DELAY).await;
        let deadline = tokio::time::Instant::now() + LAYOUT_LIMIT;
        let mut last = a11y.position(self.window_id, ref_id).await;
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(40)).await;
            let now = a11y.position(self.window_id, ref_id).await;
            if now == last {
                break;
            }
            last = now;
        }
        Ok(())
    }

    /// Applications may move the focus some time after a click. LibreOffice does, and a
    /// Return sent right behind the click is then lost.
    async fn let_click_land(&mut self) -> Result<(), WireError> {
        if matches!(self.pending.last(), Some((Action::ClickPos { .. }, _))) {
            self.flush().await?;
        }
        if let Some(ready) = self.keys_from.take() {
            tokio::time::sleep_until(ready).await;
        }
        Ok(())
    }

    /// A shortcut can open the field that the text is meant for. Browsers do so with a
    /// delay, and without a pause the first characters are lost.
    async fn let_shortcut_land(&mut self) -> Result<(), WireError> {
        if matches!(self.pending.last(), Some((key, _)) if may_move_focus(key)) {
            self.flush().await?;
            tokio::time::sleep(SHORTCUT_TO_TEXT_DELAY).await;
        }
        Ok(())
    }

    async fn type_into_ref(
        &mut self,
        ref_id: &str,
        text: String,
        replace: bool,
        submit: bool,
    ) -> Result<(), WireError> {
        let a11y = self.ready_for_semantic_action().await?;
        // A click would choose another cell, and what is typed overwrites the active one.
        if a11y.off_sheet(self.window_id, ref_id).await {
            // From the name box, this returns to the active cell. Given the focus by the
            // accessibility interface, LibreOffice goes to A1.
            self.pending.push((press("Escape", vec![]), false));
            self.flush().await?;
        }
        if a11y.focus_sheet(self.window_id, ref_id).await {
            self.keys_from = Some(tokio::time::Instant::now() + CLICK_TO_KEY_DELAY);
            return self.type_into_cells(&text, submit).await;
        }
        // Set as contents, line breaks would stay inside the one paragraph.
        if text.contains('\n') && a11y.write_at_paragraph(self.window_id, ref_id, replace).await {
            self.keys_from = Some(tokio::time::Instant::now() + CLICK_TO_KEY_DELAY);
            return self.type_into_focus(text, false, submit, Some(ref_id)).await;
        }
        let typed = a11y
            .type_text_ref(self.window_id, ref_id, &text, replace)
            .await
            .map_err(|e| WireError::new(ErrorCode::ErrRefNotFound, e.to_string()))?;
        if typed {
            // This moves the focus as well.
            self.keys_from = Some(tokio::time::Instant::now() + CLICK_TO_KEY_DELAY);
            if submit {
                self.let_click_land().await?;
                self.pending.push((press("Return", vec![]), true));
            } else {
                self.executed += 1;
            }
            return Ok(());
        }

        let Some(bbox) = a11y.ref_bbox(self.window_id, ref_id).await else {
            return Err(WireError::new(
                ErrorCode::ErrRefNotFound,
                format!("ref_id {ref_id} supports no semantic text input and has no bbox"),
            ));
        };
        let (x, y) = bbox.center();
        let click = Action::ClickPos {
            x,
            y,
            button: wayagent_proto::MouseButton::Left,
        };
        self.pending.push((click, false));
        self.let_click_land().await?;
        if !replace {
            // The click leaves the caret mid-text; append at the end instead.
            self.pending
                .push((press("End", vec![wayagent_proto::Modifier::Ctrl]), false));
        }
        self.type_into_focus(text.clone(), replace, false, Some(ref_id)).await?;
        if !crate::input::can_type_by_key(&text) || text.len() > MAX_KEYED_TEXT {
            if let Some(rest) = a11y.missing_after_paste(self.window_id, ref_id, &text).await {
                self.type_by_key(&rest).await?;
            }
        }
        a11y.let_typing_land(self.window_id, ref_id, &text).await;
        if submit {
            self.pending.push((press("Return", vec![]), false));
        }
        Ok(())
    }

    async fn on_sheet(&mut self) -> Result<bool, WireError> {
        self.let_shortcut_land().await?;
        self.flush().await?;
        match &self.ctx.a11y {
            Some(a11y) => Ok(a11y.on_sheet(self.window_id).await),
            None => Ok(false),
        }
    }

    /// Type into a spreadsheet from its active cell on: tabs and line breaks go to the next
    /// cell as keys. Pasted, a line break would end up inside the cell.
    async fn type_into_cells(&mut self, text: &str, submit: bool) -> Result<(), WireError> {
        let executed = self.executed;
        for part in text.split_inclusive(['\t', '\n']) {
            let cell = part.trim_end_matches(['\t', '\n', '\r']);
            if !cell.is_empty() {
                if !crate::input::can_type_by_key(cell) || cell.len() > MAX_KEYED_TEXT {
                    // LibreOffice loses the next key after a paste onto a cell, and the paste
                    // itself in a cell opened with a single F2.
                    for key in ["Delete", "F2", "F2"] {
                        self.pending.push((press(key, vec![]), false));
                    }
                }
                self.type_into_focus(cell.to_string(), false, false, None).await?;
                self.executed = executed;
            }
            match part.chars().last() {
                Some('\t') => self.pending.push((press("Tab", vec![]), false)),
                Some('\n') => self.pending.push((press("Return", vec![]), false)),
                _ => {}
            }
        }
        if submit {
            self.pending.push((press("Return", vec![]), true));
        } else {
            self.flush().await?;
            self.executed = executed + 1;
        }
        Ok(())
    }

    /// Type through the compositor, with key presses where possible: they arrive in order
    /// and work in terminals and web pages. Other text is pasted, which the application
    /// completes asynchronously, so wait for it: later input would otherwise overtake it.
    /// `field` is the ref that is typed into; without it, the focused element counts.
    async fn type_into_focus(
        &mut self,
        text: String,
        replace: bool,
        submit: bool,
        field: Option<&str>,
    ) -> Result<(), WireError> {
        self.let_shortcut_land().await?;
        self.let_click_land().await?;
        let typing = |text: String, replace| Action::TypeText {
            ref_id: None,
            text,
            replace: Some(replace),
            submit: false,
        };
        let by_key = text.len() <= MAX_KEYED_TEXT && crate::input::can_type_by_key(&text);
        // Some targets lose keys that come in quickly. A paste arrives in one piece.
        let mut paste = !by_key;
        let length = text.chars().count();
        if by_key && length > crate::input::MAX_KEYED_CHARS {
            self.flush().await?;
            if let Some(a11y) = &self.ctx.a11y {
                // While LibreOffice loads its dictionaries, keys can overtake each other.
                paste = a11y.writes_prose(self.window_id).await
                    || (length > MAX_KEYED_WEB_TEXT && a11y.types_into_page(self.window_id, field).await);
            }
        }
        if by_key && paste {
            debug!("pasting text that could be typed");
        }
        if !paste {
            if replace {
                self.pending.push((typing(String::new(), true), false));
            }
            self.type_by_key(&text).await?;
        } else {
            self.pending.push((typing(text.clone(), replace), false));
            self.flush().await?;
            if !self.paste_accepted().await {
                if !crate::input::can_type_by_key(&text) {
                    return Err(WireError::new(
                        ErrorCode::ErrTimeout,
                        "the application did not accept the pasted text; is a text field focused?",
                    ));
                }
                self.type_by_key(&text).await?;
            }
        }
        if submit {
            self.pending.push((press("Return", vec![]), true));
        } else {
            self.executed += 1;
        }
        Ok(())
    }

    async fn type_by_key(&mut self, text: &str) -> Result<(), WireError> {
        // In small pieces, so that a busy application can keep up.
        let chars: Vec<char> = text.chars().collect();
        for piece in chars.chunks(crate::input::MAX_KEYED_CHARS) {
            let typing = Action::TypeText {
                ref_id: None,
                text: piece.iter().collect(),
                replace: None,
                submit: false,
            };
            self.pending.push((typing, false));
            self.flush().await?;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }

    /// Whether the application fetched the pasted text in time.
    async fn paste_accepted(&self) -> bool {
        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(crate::input::PASTE_TIMEOUT_MS);
        while tokio::time::Instant::now() < deadline {
            let (tx, rx) = oneshot::channel();
            let _ = self
                .ctx
                .cmd_tx
                .send(CompositorCommand::PasteDelivered { reply: tx });
            if rx.await.unwrap_or(false) {
                // Fetched; leave the application a moment to insert it.
                tokio::time::sleep(PASTE_INSERT_DELAY).await;
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let _ = self.ctx.cmd_tx.send(CompositorCommand::CancelPaste);
        false
    }

    /// Accessibility actions bypass the compositor's own revision and takeover
    /// checks, so repeat them right before each one. The application can still
    /// open a window between this check and the D-Bus call.
    async fn ready_for_semantic_action(&mut self) -> Result<A11yBridge, WireError> {
        self.flush().await?;
        self.check().await?;
        self.ctx
            .a11y
            .clone()
            .ok_or_else(|| WireError::new(ErrorCode::ErrInternal, "AT-SPI2 bridge unavailable"))
    }

    async fn check(&self) -> Result<(), WireError> {
        send_batch_chunk(self.ctx, self.rev, self.window_id, vec![])
            .await
            .map(|_| ())
    }

    async fn flush(&mut self) -> Result<(), WireError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        self.click_done = false;
        let ends_with_click = matches!(self.pending.last(), Some((Action::ClickPos { .. }, _)));
        let (steps, completes): (Vec<_>, Vec<_>) = self.pending.drain(..).unzip();
        let count = |n: usize| completes[..n].iter().filter(|c| **c).count();
        match send_batch_chunk(self.ctx, self.rev, self.window_id, steps).await {
            Ok((rev, ran, dirty)) => {
                self.rev = rev;
                self.executed += count(ran);
                self.dirty = dirty;
                if ends_with_click {
                    self.keys_from = Some(tokio::time::Instant::now() + CLICK_TO_KEY_DELAY);
                }
                Ok(())
            }
            Err(e) => {
                self.executed += count(e.executed_actions.unwrap_or(0));
                Err(e)
            }
        }
    }
}

fn press(keysym: &str, modifiers: Vec<wayagent_proto::Modifier>) -> Action {
    Action::PressKey {
        keysym: keysym.into(),
        modifiers,
    }
}

async fn send_batch_chunk(
    ctx: &Arc<IpcContext>,
    expected_rev: u64,
    window_id: &str,
    actions: Vec<Action>,
) -> Result<(u64, usize, Option<wayagent_proto::Rect>), WireError> {
    let (tx, rx) = oneshot::channel();
    ctx.cmd_tx
        .send(CompositorCommand::ExecuteActions {
            expected_rev,
            window_id: window_id.to_string(),
            actions,
            reply: tx,
        })
        .map_err(|_| WireError::new(ErrorCode::ErrInternal, "compositor channel closed"))?;
    rx.await
        .map_err(|_| WireError::new(ErrorCode::ErrInternal, "compositor dropped reply"))?
}
