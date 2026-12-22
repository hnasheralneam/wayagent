//! Regression test for B8: `desktop_wait` used to miss events that fired
//! before the wait started (only portals replayed pending requests), so
//! `window_opened` burned its full timeout on an already-open window.

use std::collections::BTreeMap;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use wayagent_proto::framing::memfd_ipc;
use wayagent_proto::{
    encode_frame, ClientMessage, ServerEvent, ServerResponse, WaitCondition,
};

struct TestDaemon {
    child: Child,
    runtime_dir: PathBuf,
    sock_path: PathBuf,
}

impl TestDaemon {
    fn start(tag: &str) -> Self {
        let runtime_dir = PathBuf::from(format!(
            "/tmp/wayagent-test-{tag}-{}",
            std::process::id()
        ));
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
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn wayagentd");

        let start = Instant::now();
        while !sock_path.exists() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "timed out waiting for wayagent.sock"
            );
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
fn window_opened_wait_replays_already_open_window() {
    let fixture = fixture_bin();
    assert!(
        fixture.exists(),
        "gtk4-fixture binary not built at {}",
        fixture.display()
    );

    let daemon = TestDaemon::start("waitreplay");
    let sock = daemon.connect();

    let resp = rpc(
        &sock,
        &ClientMessage::LaunchApp {
            cmd: vec![fixture.to_string_lossy().into_owned()],
            env: BTreeMap::new(),
        },
    );
    assert!(
        matches!(resp, ServerResponse::AppLaunched { .. }),
        "expected AppLaunched, got {resp:?}"
    );

    // Wait until the window is actually mapped, so WindowOpened has fired.
    let start = Instant::now();
    loop {
        let resp = rpc(
            &sock,
            &ClientMessage::GetState {
                window_id: None,
                include_bboxes: false,
            },
        );
        if let ServerResponse::State { windows, .. } = resp {
            if !windows.is_empty() {
                break;
            }
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "timed out waiting for fixture window"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // The bug: this wait used to subscribe *after* the event and time out.
    let start = Instant::now();
    let resp = rpc(
        &sock,
        &ClientMessage::WaitFor {
            condition: WaitCondition::WindowOpened {
                app_id: Some("org.wayagent.Fixture".to_string()),
            },
            timeout_ms: 5000,
        },
    );
    let elapsed = start.elapsed();
    match resp {
        ServerResponse::WaitResult {
            matched: true,
            event: Some(ServerEvent::WindowOpened { app_id, title, .. }),
        } => {
            assert_eq!(app_id, "org.wayagent.Fixture", "event app_id must be populated");
            assert!(!title.is_empty(), "event title must be populated");
        }
        other => panic!("expected replayed window_opened, got {other:?}"),
    }
    assert!(
        elapsed < Duration::from_secs(3),
        "window_opened should replay instantly, took {elapsed:?}"
    );

    // Portal waits must still block when there is no pending request:
    // replay must not resurrect already-answered portal requests.
    let resp = rpc(
        &sock,
        &ClientMessage::WaitFor {
            condition: WaitCondition::PortalRequest,
            timeout_ms: 400,
        },
    );
    assert!(
        matches!(
            resp,
            ServerResponse::WaitResult {
                matched: false,
                event: None,
                ..
            }
        ),
        "expected portal wait to time out, got {resp:?}"
    );
}
