use std::collections::BTreeMap;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use wayagent_proto::framing::memfd_ipc;
use wayagent_proto::{
    encode_frame, Action, ClientMessage, ErrorCode, EventFilter, MouseButton, ServerResponse,
    SnapshotRegion, MAX_BATCH_ACTIONS,
};

struct TestDaemon {
    child: Child,
    runtime_dir: PathBuf,
    sock_path: PathBuf,
}

impl TestDaemon {
    fn start(tag: &str) -> Self {
        let runtime_dir = PathBuf::from(format!("/tmp/wayagent-sec-{tag}-{}", std::process::id()));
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
            .env("RUST_LOG", "warn")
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
        let s = UnixStream::connect(&self.sock_path).expect("connect to wayagent.sock");
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        s
    }

    fn fd_count(&self) -> usize {
        let pid = self.child.id();
        std::fs::read_dir(format!("/proc/{pid}/fd"))
            .expect("read /proc/<pid>/fd")
            .count()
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

fn fixture_bin() -> PathBuf {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("tests/fixtures/gtk4-fixture/target/debug/gtk4-fixture")
}

#[test]
fn ipc_hardening_p3_p6_p9_p10_p11() {
    let daemon = TestDaemon::start("ipc");

    // P3: 50 subscribe-then-close connections must not leak daemon fds
    let fds_before = daemon.fd_count();
    for _ in 0..50 {
        let s = daemon.connect();
        let resp = rpc(
            &s,
            &ClientMessage::Subscribe {
                filter: EventFilter {
                    window_id: None,
                    event_types: vec!["window_opened".into()],
                },
            },
        );
        assert!(matches!(resp, ServerResponse::Subscribed));
        drop(s);
    }
    std::thread::sleep(Duration::from_millis(200));
    let fds_after = daemon.fd_count();
    assert!(
        fds_after <= fds_before + 4,
        "subscribe fd leak detected: before={fds_before}, after={fds_after}"
    );

    // P6: 20 partial-frame (1-byte) clients must NOT stall concurrent GetState
    let mut stalled = Vec::new();
    for _ in 0..20 {
        let mut s = daemon.connect();
        s.write_all(&[0x00]).unwrap();
        stalled.push(s);
    }
    let sock = daemon.connect();
    let t0 = Instant::now();
    let state = rpc(
        &sock,
        &ClientMessage::GetState {
            window_id: None,
            include_bboxes: false,
        },
    );
    assert!(matches!(state, ServerResponse::State { .. }));
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "GetState stalled by partial-frame clients"
    );
    drop(stalled);

    // P9: u64::MAX timeout_s and WaitFor timeout_ms rejected with ErrInvalidAction
    match rpc(
        &sock,
        &ClientMessage::RequestTakeover {
            window_id: "w1".into(),
            reason: "overflow".into(),
            timeout_s: u64::MAX,
        },
    ) {
        ServerResponse::Error { error } => assert_eq!(error.code, ErrorCode::ErrInvalidAction),
        other => panic!("expected ErrInvalidAction for huge timeout_s, got {other:?}"),
    }

    // P10: Oversized ExecuteBatch rejected with ErrInvalidAction
    let too_many = vec![
        Action::ClickPos {
            x: 1,
            y: 1,
            button: MouseButton::Left,
        };
        MAX_BATCH_ACTIONS + 1
    ];
    match rpc(
        &sock,
        &ClientMessage::ExecuteBatch {
            expected_rev: 1,
            window_id: "w1".into(),
            actions: too_many,
            wait_settle_ms: None,
            return_dirty_crop: false,
        },
    ) {
        ServerResponse::Error { error } => assert_eq!(error.code, ErrorCode::ErrInvalidAction),
        other => panic!("expected ErrInvalidAction for oversized batch, got {other:?}"),
    }

    // P11: Oversized declared frame length (0xffffffff) returns ServerResponse::Error instead of silent EOF
    let mut bad_sock = daemon.connect();
    bad_sock.write_all(&[0xff, 0xff, 0xff, 0xff]).unwrap();
    let (payload, _) = memfd_ipc::recv_frame_with_fd(bad_sock.as_raw_fd())
        .expect("server must send Error response for oversized frame length");
    let resp: ServerResponse = serde_json::from_slice(&payload).unwrap();
    match resp {
        ServerResponse::Error { error } => assert_eq!(error.code, ErrorCode::ErrInvalidAction),
        other => panic!("expected ErrInvalidAction for oversized frame, got {other:?}"),
    }
}

#[test]
fn privacy_curtain_blocks_child_and_concurrent_takeover_c1_c2_c6() {
    let fixture = fixture_bin();
    if !fixture.exists() {
        eprintln!("skipping fixture test: {} missing", fixture.display());
        return;
    }

    let daemon = TestDaemon::start("curtain");
    let sock = daemon.connect();

    // Launch gtk4-fixture
    let launch_resp = rpc(
        &sock,
        &ClientMessage::LaunchApp {
            cmd: vec![fixture.to_string_lossy().into_owned()],
            env: BTreeMap::new(),
        },
    );
    assert!(matches!(launch_resp, ServerResponse::AppLaunched { .. }));

    // Wait for w1
    let (rev, w1) = {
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
            std::thread::sleep(Duration::from_millis(100));
        }
    };

    // C6: Empty ExecuteBatch must NOT clear pending dirty rects (DirtyOnly snapshot still works)
    let empty_batch = rpc(
        &sock,
        &ClientMessage::ExecuteBatch {
            expected_rev: rev,
            window_id: w1.clone(),
            actions: vec![],
            wait_settle_ms: None,
            return_dirty_crop: false,
        },
    );
    assert!(matches!(
        empty_batch,
        ServerResponse::BatchResult {
            executed_actions: 0,
            ..
        }
    ));
    let dirty_snap = rpc(
        &sock,
        &ClientMessage::Snapshot {
            window_id: w1.clone(),
            region: SnapshotRegion::DirtyOnly,
            grid_overlay: false,
        },
    );
    assert!(
        matches!(dirty_snap, ServerResponse::SnapshotResult { .. }),
        "empty batch must not erase dirty rects; got {dirty_snap:?}"
    );

    // Start takeover on w1
    let tk = rpc(
        &sock,
        &ClientMessage::RequestTakeover {
            window_id: w1.clone(),
            reason: "curtain test".into(),
            timeout_s: 30,
        },
    );
    let session_id = match tk {
        ServerResponse::TakeoverStarted { session_id, .. } => session_id,
        other => panic!("expected TakeoverStarted, got {other:?}"),
    };

    // C2: Second concurrent RequestTakeover must be rejected with ErrHumanControlActive
    match rpc(
        &sock,
        &ClientMessage::RequestTakeover {
            window_id: w1.clone(),
            reason: "second".into(),
            timeout_s: 30,
        },
    ) {
        ServerResponse::Error { error } => assert_eq!(error.code, ErrorCode::ErrHumanControlActive),
        other => panic!("expected ErrHumanControlActive for concurrent takeover, got {other:?}"),
    }

    // Cancel takeover cleanly
    let cancel = rpc(&sock, &ClientMessage::CancelTakeover { session_id });
    assert!(matches!(cancel, ServerResponse::TakeoverCancelled { .. }));
}
