use std::collections::BTreeMap;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;
use wayagent_proto::framing::memfd_ipc;
use wayagent_proto::{
    encode_frame, Action, ClientMessage, ErrorCode, EventFilter, MouseButton, ServerEvent,
    ServerResponse, SnapshotRegion,
};

struct TestDaemon {
    child: Child,
    runtime_dir: PathBuf,
    sock_path: PathBuf,
}

impl TestDaemon {
    fn start(tag: &str) -> Self {
        let runtime_dir = PathBuf::from(format!("/tmp/wayagent-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&runtime_dir);
        std::fs::create_dir_all(&runtime_dir).unwrap();
        let sock_path = runtime_dir.join("wayagent.sock");

        let wayagentd = env!("CARGO_BIN_EXE_wayagentd");
        let child = Command::new(wayagentd)
            .args([
                "--runtime-dir",
                runtime_dir.to_str().unwrap(),
                "--wayland-display",
                "wayagent-0",
            ])
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn wayagentd");

        let start = Instant::now();
        while !sock_path.exists() {
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(50));
        }
        Self {
            child,
            runtime_dir,
            sock_path,
        }
    }

    fn connect(&self) -> UnixStream {
        UnixStream::connect(&self.sock_path).expect("connect to wayagent.sock")
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        // SIGTERM first so wayagentd runs its isolated-session teardown (private
        // bus, AT-SPI, activated services); SIGKILL only as escalation. An instant
        // SIGKILL orphans the session bus: the SELinux domain transition on
        // dbus-daemon exec clears PR_SET_PDEATHSIG (see terminate_child_gracefully).
        wayagent_launcher::terminate_child_gracefully(&mut self.child, Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&self.runtime_dir);
    }
}

fn rpc(sock: &UnixStream, msg: &ClientMessage) -> ServerResponse {
    let frame = encode_frame(msg).expect("encode");
    memfd_ipc::send_frame_with_fd(sock.as_raw_fd(), &frame, None).expect("send");
    let (payload, _fd) = memfd_ipc::recv_frame_with_fd(sock.as_raw_fd()).expect("recv");
    serde_json::from_slice(&payload).expect("json")
}

fn recv_event(sock: &UnixStream) -> ServerResponse {
    let (payload, _fd) = memfd_ipc::recv_frame_with_fd(sock.as_raw_fd()).expect("recv event");
    serde_json::from_slice(&payload).expect("json")
}

fn fixture_bin() -> PathBuf {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("tests/fixtures/gtk4-fixture/target/debug/gtk4-fixture")
}

#[tokio::test]
async fn phase4_privacy_curtain_ws_takeover_and_release() {
    let daemon = TestDaemon::start("p4");
    let sock = daemon.connect();
    let sub_sock = daemon.connect();

    let sub_resp = rpc(
        &sub_sock,
        &ClientMessage::Subscribe {
            filter: EventFilter {
                window_id: None,
                event_types: vec!["human_takeover_completed".into()],
            },
        },
    );
    assert!(matches!(sub_resp, ServerResponse::Subscribed));

    // Launch gtk4-fixture
    let launch_resp = rpc(
        &sock,
        &ClientMessage::LaunchApp {
            cmd: vec![fixture_bin().to_string_lossy().into_owned()],
            env: BTreeMap::new(),
        },
    );
    assert!(matches!(launch_resp, ServerResponse::AppLaunched { .. }));

    // Wait for w1
    let (rev_before, window_id) = {
        let start = Instant::now();
        loop {
            if let ServerResponse::State {
                state_rev, windows, ..
            } = rpc(
                &sock,
                &ClientMessage::GetState {
                    window_id: None,
                    include_bboxes: false,
                },
            ) {
                if let Some(w) = windows.first() {
                    break (state_rev, w.window_id.clone());
                }
            }
            assert!(start.elapsed() < Duration::from_secs(10));
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };

    // Request human takeover
    let tk_resp = rpc(
        &sock,
        &ClientMessage::RequestTakeover {
            window_id: window_id.clone(),
            reason: "MFA verification".into(),
            timeout_s: 30,
        },
    );
    let (session_id, url) = match tk_resp {
        ServerResponse::TakeoverStarted {
            session_id, url, ..
        } => (session_id, url),
        other => panic!("expected TakeoverStarted, got {other:?}"),
    };

    // 1. Verify privacy curtain blocks GetState, Snapshot, and ExecuteBatch
    match rpc(
        &sock,
        &ClientMessage::GetState {
            window_id: Some(window_id.clone()),
            include_bboxes: false,
        },
    ) {
        ServerResponse::Error { error } => assert_eq!(error.code, ErrorCode::ErrPrivacyCurtain),
        other => panic!("expected ERR_PRIVACY_CURTAIN on GetState, got {other:?}"),
    }

    match rpc(
        &sock,
        &ClientMessage::Snapshot {
            window_id: window_id.clone(),
            region: SnapshotRegion::Full,
            grid_overlay: false,
        },
    ) {
        ServerResponse::Error { error } => assert_eq!(error.code, ErrorCode::ErrPrivacyCurtain),
        other => panic!("expected ERR_PRIVACY_CURTAIN on Snapshot, got {other:?}"),
    }

    match rpc(
        &sock,
        &ClientMessage::ExecuteBatch {
            expected_rev: rev_before,
            window_id: window_id.clone(),
            actions: vec![Action::ClickPos {
                x: 50,
                y: 50,
                button: MouseButton::Left,
            }],
            wait_settle_ms: None,
            return_dirty_crop: false,
        },
    ) {
        ServerResponse::Error { error } => {
            assert_eq!(error.code, ErrorCode::ErrHumanControlActive)
        }
        other => panic!("expected ERR_HUMAN_CONTROL_ACTIVE on ExecuteBatch, got {other:?}"),
    }

    // 2. Build WS URL from one-time token URL and verify invalid token is rejected
    let parsed = url::Url::parse(&url).expect("parse takeover url");
    let host_port = format!("{}:{}", parsed.host_str().unwrap(), parsed.port().unwrap());
    let token = parsed
        .query_pairs()
        .find(|(k, _)| k == "token")
        .map(|(_, v)| v.into_owned())
        .expect("token query param");
    assert_eq!(token.len(), 64, "256-bit hex token");

    let bad_ws_url = format!("ws://{host_port}/ws?token=deadbeef");
    assert!(
        tokio_tungstenite::connect_async(&bad_ws_url).await.is_err(),
        "invalid token must be rejected"
    );

    // 3. Connect headless WS client with valid one-time token
    let ws_url = format!("ws://{host_port}/ws?token={token}");
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .expect("connect valid takeover WS");

    // Receive valid tile frame
    let tile_msg = tokio::time::timeout(Duration::from_secs(5), ws_stream.next())
        .await
        .expect("tile timeout")
        .expect("ws stream item")
        .expect("ws ok");
    let tile_text = tile_msg.into_text().expect("tile text");
    let tile_val: serde_json::Value = serde_json::from_str(&tile_text).expect("tile json");
    assert_eq!(tile_val["type"], "tile");
    let b64 = tile_val["data_b64"].as_str().expect("data_b64");
    let raw_img = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .expect("decode b64");
    assert!(
        raw_img.starts_with(b"RIFF") || raw_img.starts_with(&[0x89, 0x50, 0x4E, 0x47]),
        "valid WebP or PNG tile"
    );

    // Send synthetic human click + release command
    ws_stream
        .send(Message::Text(
            r#"{"type":"click","x":200,"y":72,"button":"left"}"#.into(),
        ))
        .await
        .expect("send click");
    ws_stream
        .send(Message::Text(r#"{"type":"release"}"#.into()))
        .await
        .expect("send release");

    // 4. Verify subscriber receives HumanTakeoverCompleted with incremented state_rev
    sub_sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let ev = tokio::task::spawn_blocking(move || recv_event(&sub_sock))
        .await
        .unwrap();
    match ev {
        ServerResponse::Event {
            event:
                ServerEvent::HumanTakeoverCompleted {
                    session_id: sid,
                    state_rev,
                    compact_tree,
                    ..
                },
        } => {
            assert_eq!(sid, session_id);
            assert!(state_rev > rev_before);
            assert!(compact_tree.is_some(), "post-takeover tree included");
        }
        other => panic!("expected HumanTakeoverCompleted, got {other:?}"),
    }

    // 5. Verify WS server shut down (subsequent connection refused)
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        tokio_tungstenite::connect_async(&ws_url).await.is_err(),
        "WS server must shut down after release"
    );

    // 6. Verify agent perception is restored
    let post_state = rpc(
        &sock,
        &ClientMessage::GetState {
            window_id: Some(window_id),
            include_bboxes: false,
        },
    );
    assert!(matches!(post_state, ServerResponse::State { .. }));
}
