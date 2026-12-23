use std::collections::BTreeMap;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use wayagent_proto::framing::memfd_ipc;
use wayagent_proto::{
    encode_frame, Action, ClientMessage, ErrorCode, MouseButton, ServerResponse, SnapshotRegion,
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
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn wayagentd");

        // Wait for wayagent.sock to appear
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

fn rpc(sock: &UnixStream, msg: &ClientMessage) -> (ServerResponse, Option<Vec<u8>>) {
    let frame = encode_frame(msg).expect("encode");
    memfd_ipc::send_frame_with_fd(sock.as_raw_fd(), &frame, None).expect("send");
    let (payload, fd) = memfd_ipc::recv_frame_with_fd(sock.as_raw_fd()).expect("recv");
    let resp: ServerResponse = serde_json::from_slice(&payload).expect("json");
    let bytes = fd.map(|f| memfd_ipc::read_memfd(f, 0).expect("read memfd"));
    (resp, bytes)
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

fn read_proc_cpu_ticks(pid: u32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("read /proc/pid/stat");
    // Field 14 = utime, Field 15 = stime (after closing ')' of comm)
    let after_comm = stat.rsplit_once(')').unwrap().1;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    let utime: u64 = fields[11].parse().unwrap();
    let stime: u64 = fields[12].parse().unwrap();
    utime + stime
}

#[test]
fn phase1_and_2_headless_gtk4_render_locking_and_idle_cpu() {
    let fixture = fixture_bin();
    assert!(
        fixture.exists(),
        "gtk4-fixture binary not built at {}",
        fixture.display()
    );

    let daemon = TestDaemon::start("p1p2");
    let sock = daemon.connect();

    // Launch GTK4 fixture app inside isolated compositor session
    let (resp, _) = rpc(
        &sock,
        &ClientMessage::LaunchApp {
            cmd: vec![fixture.to_string_lossy().into_owned()],
            env: BTreeMap::new(),
        },
    );
    let app_pid = match resp {
        ServerResponse::AppLaunched { pid } => pid,
        other => panic!("expected AppLaunched, got {other:?}"),
    };

    // Wait for w1 to map and commit its initial frame
    let (mut rev, window_id) = {
        let start = Instant::now();
        loop {
            let (resp, _) = rpc(
                &sock,
                &ClientMessage::GetState {
                    window_id: None,
                    include_bboxes: false,
                },
            );
            if let ServerResponse::State { state_rev, windows, .. } = resp {
                if let Some(w) = windows.first() {
                    break (state_rev, w.window_id.clone());
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "timed out waiting for fixture window"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };

    // Give GTK4 a moment to finish initial paint
    std::thread::sleep(Duration::from_millis(400));

    // Phase 1 Gate: Capture initial non-blank PNG via SCM_RIGHTS memfd
    let (snap1_resp, snap1_bytes) = rpc(
        &sock,
        &ClientMessage::Snapshot {
            window_id: window_id.clone(),
            region: SnapshotRegion::Full,
            grid_overlay: false,
        },
    );
    match snap1_resp {
        ServerResponse::SnapshotResult { state_rev, .. } => {
            rev = state_rev;
        }
        other => panic!("expected SnapshotResult, got {other:?}"),
    }
    let png1 = snap1_bytes.expect("expected memfd PNG bytes");
    assert!(png1.starts_with(&[0x89, 0x50, 0x4E, 0x47]), "valid PNG header");
    let img1 = image::load_from_memory(&png1).expect("decode png1").to_rgba8();
    let unique_colors: std::collections::HashSet<[u8; 4]> =
        img1.pixels().take(200_000).map(|p| p.0).collect();
    assert!(
        unique_colors.len() > 2,
        "snapshot should be non-blank (found {} unique colors)",
        unique_colors.len()
    );

    // Phase 1 Gate: Inject keystrokes into entry box and verify pixel buffer diff > 0
    let (batch_resp, dirty_bytes) = rpc(
        &sock,
        &ClientMessage::ExecuteBatch {
            expected_rev: rev,
            window_id: window_id.clone(),
            actions: vec![
                Action::ClickPos {
                    x: 200,
                    y: 72,
                    button: MouseButton::Left,
                },
                Action::WaitMs { ms: 80 },
                Action::TypeText {
                    ref_id: None,
                    text: "HELLO-WAYAGENT".into(),
                    replace: Some(false),
                    submit: false,
                },
            ],
            wait_settle_ms: Some(500),
            return_dirty_crop: true,
        },
    );
    match batch_resp {
        ServerResponse::BatchResult {
            new_rev,
            executed_actions,
            ..
        } => {
            assert_eq!(executed_actions, 3);
            rev = new_rev;
        }
        other => panic!("expected BatchResult, got {other:?}"),
    }
    assert!(dirty_bytes.is_some(), "expected dirty crop memfd bytes");

    std::thread::sleep(Duration::from_millis(200));
    let (_, snap2_bytes) = rpc(
        &sock,
        &ClientMessage::Snapshot {
            window_id: window_id.clone(),
            region: SnapshotRegion::Full,
            grid_overlay: false,
        },
    );
    let png2 = snap2_bytes.expect("expected second PNG");
    let img2 = image::load_from_memory(&png2).expect("decode png2").to_rgba8();
    let diff_pixels = img1
        .as_raw()
        .chunks_exact(4)
        .zip(img2.as_raw().chunks_exact(4))
        .filter(|(a, b)| a != b)
        .count();
    assert!(
        diff_pixels > 0,
        "expected pixel diff > 0 after typing into GTK4 entry"
    );

    // Phase 2 Gate: Idle CPU < 1% over 3 seconds
    std::thread::sleep(Duration::from_millis(400));
    let daemon_pid = daemon.child.id();
    let ticks_before = read_proc_cpu_ticks(daemon_pid);
    let wall_start = Instant::now();
    std::thread::sleep(Duration::from_secs(3));
    let wall_secs = wall_start.elapsed().as_secs_f64();
    let ticks_after = read_proc_cpu_ticks(daemon_pid);
    let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let cpu_secs = (ticks_after.saturating_sub(ticks_before)) as f64 / clk_tck;
    let cpu_pct = (cpu_secs / wall_secs) * 100.0;
    eprintln!("Idle CPU over {wall_secs:.2}s: {cpu_pct:.3}% ({ticks_after} - {ticks_before} ticks)");
    assert!(
        cpu_pct < 1.0,
        "expected idle CPU < 1%, measured {cpu_pct:.2}%"
    );

    // Phase 2 Gate: Stale state_rev race condition test via SIGUSR1 modal popup
    let stale_rev = rev;
    unsafe {
        libc::kill(app_pid as libc::pid_t, libc::SIGUSR1);
    }
    // Wait until state_rev increments from the modal popup
    let start = Instant::now();
    loop {
        let (resp, _) = rpc(
            &sock,
            &ClientMessage::GetState {
                window_id: None,
                include_bboxes: false,
            },
        );
        if let ServerResponse::State { state_rev, .. } = resp {
            if state_rev > stale_rev {
                break;
            }
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "timed out waiting for modal popup to bump state_rev"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // Attempt ExecuteBatch with the stale expected_rev -> MUST return ERR_STALE_STATE
    let (stale_resp, _) = rpc(
        &sock,
        &ClientMessage::ExecuteBatch {
            expected_rev: stale_rev,
            window_id: window_id.clone(),
            actions: vec![Action::ClickPos {
                x: 100,
                y: 100,
                button: MouseButton::Left,
            }],
            wait_settle_ms: None,
            return_dirty_crop: false,
        },
    );
    match stale_resp {
        ServerResponse::Error { error } => {
            assert_eq!(error.code, ErrorCode::ErrStaleState);
            assert!(error.current_rev.unwrap_or(0) > stale_rev);
        }
        other => panic!("expected ERR_STALE_STATE, got {other:?}"),
    }
}

fn window_count(sock: &UnixStream) -> usize {
    sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let (result, _) = rpc(sock, &ClientMessage::GetState {
        window_id: None,
        include_bboxes: false,
    });
    match result {
        ServerResponse::State { windows, .. } => windows.len(),
        other => panic!("unexpected state response {other:?}"),
    }
}

#[test]
fn isolated_sessions_survive_application_exit() {
    let a = TestDaemon::start("isolated-a");
    let b = TestDaemon::start("isolated-b");
    let first = a.connect();
    let second = b.connect();
    let (result, _) = rpc(&first, &ClientMessage::LaunchApp {
        cmd: vec![fixture_bin().to_string_lossy().into_owned()],
        env: BTreeMap::new(),
    });
    let ServerResponse::AppLaunched { pid } = result else {
        panic!("fixture failed to launch");
    };
    for expected in [1, 0] {
        if expected == 0 {
            assert!(Command::new("kill").args(["-KILL", &pid.to_string()]).status().unwrap().success());
        }
        let start = Instant::now();
        while window_count(&first) != expected {
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(window_count(&second), 0);
    }
}

#[test]
fn restart_and_reconnect_under_load() {
    for _ in 0..3 {
        let start = Instant::now();
        let daemon = TestDaemon::start("restart");
        let sock = daemon.connect();
        assert_eq!(window_count(&sock), 0);
        eprintln!("Time to first state {:?}", start.elapsed());
        let rss = || {
            let status = std::fs::read_to_string(format!("/proc/{}/status", daemon.child.id())).unwrap();
            status.lines().find_map(|line| line.strip_prefix("VmRSS:"))
                .unwrap().split_whitespace().next().unwrap().parse::<u64>().unwrap()
        };
        let initial = rss();
        for _ in 0..10 {
            let peer = daemon.connect();
            for _ in 0..50 {
                assert_eq!(window_count(&peer), 0);
            }
        }
        let end = rss();
        eprintln!("RSS KiB {initial} to {end}");
        assert!(end < initial + 32768, "growth exceeded 32 MiB over 500 state requests");
        assert_eq!(window_count(&sock), 0);
    }
}
