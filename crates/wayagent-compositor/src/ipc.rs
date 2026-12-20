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
    encode_frame, validate_batch, Action, ClientMessage, ErrorCode, ImageFormat, ImagePayload,
    ProtocolError, ServerEvent, ServerResponse, SnapshotRegion, WaitCondition, WireError,
    MAX_FRAME_LEN, MAX_SETTLE_WAIT_MS, MAX_TAKEOVER_TIMEOUT_S, MAX_WAIT_FOR_MS,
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
        } => {
            let (tx, rx) = oneshot::channel();
            if ctx
                .cmd_tx
                .send(CompositorCommand::GetState {
                    window_id,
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
                Ok(Ok((mut state_rev, mut windows))) => {
                    let mut trees = Vec::new();
                    if let Some(ref a11y) = ctx.a11y {
                        for w in &mut windows {
                            if w.privacy_locked {
                                continue;
                            }
                            if let Ok((mut tree, changed)) = a11y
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
                            {
                                w.a11y_node_count = tree.node_count;
                                if changed {
                                    let (btx, brx) = oneshot::channel();
                                    if ctx
                                        .cmd_tx
                                        .send(CompositorCommand::BumpRevFromA11y {
                                            window_id: w.window_id.clone(),
                                            node_count: tree.node_count,
                                            reply: btx,
                                        })
                                        .is_ok()
                                    {
                                        if let Ok(new_rev) = brx.await {
                                            let old_prefix = format!("# rev={state_rev} ");
                                            let new_prefix = format!("# rev={new_rev} ");
                                            state_rev = new_rev;
                                            tree.state_rev = new_rev;
                                            if tree.compact_text.starts_with(&old_prefix) {
                                                tree.compact_text.replace_range(
                                                    0..old_prefix.len(),
                                                    &new_prefix,
                                                );
                                            }
                                            let _ = ctx.event_tx.send(ServerEvent::TreeChanged {
                                                state_rev: new_rev,
                                                window_id: w.window_id.clone(),
                                                hash: tree.hash.clone(),
                                                compact_tree: tree.compact_text.clone(),
                                            });
                                        }
                                    }
                                }
                                trees.push(tree);
                            }
                        }
                    }
                    (
                        ServerResponse::State {
                            state_rev,
                            windows,
                            trees,
                        },
                        None,
                    )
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

            // First check optimistic concurrency & takeover lock on compositor
            match send_batch_chunk(ctx, expected_rev, &window_id, vec![]).await {
                Ok(_) => {}
                Err(err) => return (ServerResponse::Error { error: err }, None),
            }

            let mut total_executed = 0usize;
            let mut last_rev = expected_rev;
            let mut last_dirty = None;
            let mut current_chunk = Vec::new();

            for act in actions {
                match act {
                    Action::WaitMs { ms } => {
                        if !current_chunk.is_empty() {
                            match send_batch_chunk(
                                ctx,
                                last_rev,
                                &window_id,
                                std::mem::take(&mut current_chunk),
                            )
                            .await
                            {
                                Ok((rev, n, dirty)) => {
                                    last_rev = rev;
                                    total_executed += n;
                                    last_dirty = dirty;
                                }
                                Err(err) => return (ServerResponse::Error { error: err }, None),
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                        total_executed += 1;
                    }
                    Action::ClickRef { ref_id, button } => {
                        // Flush any prior compositor actions first
                        if !current_chunk.is_empty() {
                            match send_batch_chunk(
                                ctx,
                                last_rev,
                                &window_id,
                                std::mem::take(&mut current_chunk),
                            )
                            .await
                            {
                                Ok((rev, n, dirty)) => {
                                    last_rev = rev;
                                    total_executed += n;
                                    last_dirty = dirty;
                                }
                                Err(err) => return (ServerResponse::Error { error: err }, None),
                            }
                        }
                        let Some(ref a11y) = ctx.a11y else {
                            return (
                                ServerResponse::Error {
                                    error: WireError::new(
                                        ErrorCode::ErrInternal,
                                        "AT-SPI2 bridge unavailable",
                                    ),
                                },
                                None,
                            );
                        };
                        match a11y.click_ref(&window_id, &ref_id).await {
                            Ok(ClickRefOutcome::ExecutedSemantically) => {
                                total_executed += 1;
                            }
                            Ok(ClickRefOutcome::FallbackClickPos(x, y)) => {
                                current_chunk.push(Action::ClickPos { x, y, button });
                            }
                            Err(e) => {
                                return (
                                    ServerResponse::Error {
                                        error: WireError::new(
                                            ErrorCode::ErrRefNotFound,
                                            e.to_string(),
                                        ),
                                    },
                                    None,
                                );
                            }
                        }
                    }
                    Action::TypeText {
                        ref_id: Some(ref_id),
                        text,
                        replace,
                        submit,
                    } => {
                        if !current_chunk.is_empty() {
                            match send_batch_chunk(
                                ctx,
                                last_rev,
                                &window_id,
                                std::mem::take(&mut current_chunk),
                            )
                            .await
                            {
                                Ok((rev, n, dirty)) => {
                                    last_rev = rev;
                                    total_executed += n;
                                    last_dirty = dirty;
                                }
                                Err(err) => return (ServerResponse::Error { error: err }, None),
                            }
                        }
                        let Some(ref a11y) = ctx.a11y else {
                            return (
                                ServerResponse::Error {
                                    error: WireError::new(
                                        ErrorCode::ErrInternal,
                                        "AT-SPI2 bridge unavailable",
                                    ),
                                },
                                None,
                            );
                        };
                        let mut done_semantically = false;
                        match a11y.type_text_ref(&window_id, &ref_id, &text).await {
                            Ok(true) => {
                                done_semantically = true;
                                total_executed += 1;
                                if submit {
                                    current_chunk.push(Action::PressKey {
                                        keysym: "Return".into(),
                                        modifiers: vec![],
                                    });
                                }
                            }
                            Ok(false) => {
                                let Some(bbox) = a11y.ref_bbox(&window_id, &ref_id).await else {
                                    return (
                                        ServerResponse::Error {
                                            error: WireError::new(
                                                ErrorCode::ErrRefNotFound,
                                                format!(
                                                    "ref_id {ref_id} supports no semantic text input and has no bbox"
                                                ),
                                            ),
                                        },
                                        None,
                                    );
                                };
                                let (cx, cy) = bbox.center();
                                current_chunk.push(Action::ClickPos {
                                    x: cx,
                                    y: cy,
                                    button: wayagent_proto::MouseButton::Left,
                                });
                            }
                            Err(e) => {
                                return (
                                    ServerResponse::Error {
                                        error: WireError::new(
                                            ErrorCode::ErrRefNotFound,
                                            e.to_string(),
                                        ),
                                    },
                                    None,
                                );
                            }
                        }
                        if !done_semantically {
                            current_chunk.push(Action::TypeText {
                                ref_id: None,
                                text,
                                replace,
                                submit,
                            });
                        }
                    }
                    other => {
                        current_chunk.push(other);
                    }
                }
            }

            if !current_chunk.is_empty() {
                match send_batch_chunk(ctx, last_rev, &window_id, current_chunk).await {
                    Ok((rev, n, dirty)) => {
                        last_rev = rev;
                        total_executed += n;
                        last_dirty = dirty;
                    }
                    Err(err) => return (ServerResponse::Error { error: err }, None),
                }
            }

            let mut settled = false;
            if let Some(wait_ms) = wait_settle_ms {
                let mut rx = ctx.event_tx.subscribe();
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

            (
                ServerResponse::BatchResult {
                    new_rev: last_rev,
                    executed_actions: total_executed,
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
                            ErrorCode::ErrInternal,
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
            if matches!(condition, WaitCondition::PortalRequest) {
                if let Some(ref portal) = ctx.portal {
                    tokio::select! {
                        _ = &mut deadline => {
                            return (ServerResponse::WaitResult { matched: false, event: None }, None);
                        }
                        ev_opt = portal.first_pending_event() => {
                            if let Some(ev) = ev_opt {
                                return (
                                    ServerResponse::WaitResult {
                                        matched: true,
                                        event: Some(ev),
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
            if !matches!(&condition, WaitCondition::PortalRequest) {
                // Portals replay their own pending queue above; every other
                // condition can match events that fired before this wait started.
                for ev in ctx.event_tx.history().into_iter().rev() {
                    if event_matches(&condition, &ev) {
                        return (ServerResponse::WaitResult { matched: true, event: Some(ev) }, None);
                    }
                }
            }
            loop {
                tokio::select! {
                    _ = &mut deadline => {
                        return (ServerResponse::WaitResult { matched: false, event: None }, None);
                    }
                    res = rx.recv() => {
                        let Ok(ev) = res else { continue; };
                        if event_matches(&condition, &ev) {
                            return (ServerResponse::WaitResult { matched: true, event: Some(ev) }, None);
                        }
                    }
                }
            }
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
            let handle = match wayagent_takeover::spawn_takeover_server(&reason, tk_tx).await {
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
