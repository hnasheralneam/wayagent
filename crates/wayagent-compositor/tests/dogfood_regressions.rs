use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use wayagent_proto::framing::memfd_ipc;
use wayagent_proto::{
    encode_frame, A11yNode, Action, ClientMessage, ErrorCode, Modifier, MouseButton, PortalReply,
    ServerEvent, ServerResponse, WaitCondition,
};

struct DaemonGuard {
    child: Child,
    runtime_dir: PathBuf,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        // SIGTERM first so wayagentd runs its isolated-session teardown (private
        // bus, AT-SPI, activated services); SIGKILL only as escalation. An instant
        // SIGKILL orphans the session bus: the SELinux domain transition on
        // dbus-daemon exec clears PR_SET_PDEATHSIG (see terminate_child_gracefully).
        wayagent_launcher::terminate_child_gracefully(&mut self.child, Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&self.runtime_dir);
    }
}

fn fixture_binary() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir.parent().unwrap().parent().unwrap();
    let bin = root.join("tests/fixtures/gtk4-fixture/target/debug/gtk4-fixture");
    assert!(
        bin.exists(),
        "gtk4-fixture binary not found at {}; build it first",
        bin.display()
    );
    bin
}

async fn ipc_call(sock: &Path, msg: ClientMessage) -> ServerResponse {
    let sock = sock.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut stream = StdUnixStream::connect(&sock).expect("connect ipc");
        let frame = encode_frame(&msg).expect("encode");
        std::io::Write::write_all(&mut stream, &frame).expect("write");
        let (bytes, _fd) = memfd_ipc::recv_frame_with_fd(stream.as_raw_fd()).expect("read");
        serde_json::from_slice::<ServerResponse>(&bytes).expect("decode")
    })
    .await
    .expect("spawn_blocking")
}

fn find_ref_by_name<'a>(nodes: &'a [A11yNode], want_role: &str, want_name: &str) -> Option<&'a str> {
    for n in nodes {
        if n.role.contains(want_role) && n.name.contains(want_name) {
            return Some(&n.ref_id);
        }
        if let Some(r) = find_ref_by_name(&n.children, want_role, want_name) {
            return Some(r);
        }
    }
    None
}

fn tree_contains_name(nodes: &[A11yNode], substr: &str) -> bool {
    for n in nodes {
        if n.name.contains(substr) || tree_contains_name(&n.children, substr) {
            return true;
        }
    }
    false
}

#[test]
fn dogfood_regressions_e2e() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let runtime_dir =
            PathBuf::from(format!("/tmp/wayagent-dogfood-reg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&runtime_dir);
        std::fs::create_dir_all(&runtime_dir).unwrap();

        let daemon_bin = env!("CARGO_BIN_EXE_wayagentd");
        let child = Command::new(daemon_bin)
            .arg("--runtime-dir")
            .arg(&runtime_dir)
            .arg("--wayland-display")
            .arg("wayagent-df-0")
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn wayagentd");
        let _guard = DaemonGuard {
            child,
            runtime_dir: runtime_dir.clone(),
        };

        let sock = runtime_dir.join("wayagent.sock");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !sock.exists() {
            assert!(Instant::now() < deadline, "IPC socket did not appear");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Launch gtk4-fixture
        let resp = ipc_call(
            &sock,
            ClientMessage::LaunchApp {
                cmd: vec![fixture_binary().to_string_lossy().to_string()],
                env: Default::default(),
            },
        )
        .await;
        assert!(matches!(resp, ServerResponse::AppLaunched { .. }));

        // B1: Wait for window + populated a11y tree
        let (mut rev, win_id, save_ref, entry_ref) = loop {
            let resp = ipc_call(
                &sock,
                ClientMessage::GetState {
                    window_id: None,
                    include_bboxes: true,
                },
            )
            .await;
            if let ServerResponse::State {
                state_rev,
                windows,
                trees,
            } = resp
            {
                if let (Some(w), Some(t)) = (windows.first(), trees.first()) {
                    let save = find_ref_by_name(&t.nodes, "button", "Save").map(str::to_string);
                    let entry = find_ref_by_name(&t.nodes, "text", "Document")
                        .or_else(|| find_ref_by_name(&t.nodes, "entry", "Document"))
                        .map(str::to_string);
                    if let (Some(s), Some(e)) = (save, entry) {
                        break (state_rev, w.window_id.clone(), s, e);
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };

        // B7.3: WaitCondition::Settled on an already-quiescent window should match quickly
        tokio::time::sleep(Duration::from_millis(250)).await;
        let settled = ipc_call(
            &sock,
            ClientMessage::WaitFor {
                condition: WaitCondition::Settled {
                    window_id: win_id.clone(),
                    quiet_ms: Some(100),
                },
                timeout_ms: 1500,
            },
        )
        .await;
        match settled {
            ServerResponse::WaitResult { matched, event } => {
                assert!(matched, "B7.3: quiescent window should match Settled immediately");
                assert!(matches!(event, Some(ServerEvent::SurfaceSettled { .. })));
            }
            other => panic!("unexpected Settled response: {other:?}"),
        }

        // B3: Test US-QWERTY press_key (Ctrl+a, BackSpace, then 's', 'a', 'v', 'e')
        // First click the entry to focus it, then select-all and type via press_key.
        let act_resp = ipc_call(
            &sock,
            ClientMessage::ExecuteBatch {
                expected_rev: rev,
                window_id: win_id.clone(),
                actions: vec![
                    Action::ClickRef {
                        ref_id: entry_ref.clone(),
                        button: MouseButton::Left,
                    },
                    Action::PressKey {
                        keysym: "a".into(),
                        modifiers: vec![Modifier::Ctrl],
                    },
                    Action::PressKey {
                        keysym: "BackSpace".into(),
                        modifiers: vec![],
                    },
                    Action::PressKey {
                        keysym: "s".into(),
                        modifiers: vec![],
                    },
                    Action::PressKey {
                        keysym: "a".into(),
                        modifiers: vec![],
                    },
                    Action::PressKey {
                        keysym: "v".into(),
                        modifiers: vec![],
                    },
                    Action::PressKey {
                        keysym: "e".into(),
                        modifiers: vec![],
                    },
                ],
                wait_settle_ms: Some(150),
                return_dirty_crop: false,
            },
        )
        .await;
        if let ServerResponse::BatchResult { new_rev, .. } = act_resp {
            rev = new_rev;
        } else {
            panic!("B3 press_key batch failed: {act_resp:?}");
        }

        // B2 (part 1): Trigger SaveFile portal and CANCEL it — app must NOT SIGSEGV!
        let _ = ipc_call(
            &sock,
            ClientMessage::ExecuteBatch {
                expected_rev: rev,
                window_id: win_id.clone(),
                actions: vec![Action::ClickRef {
                    ref_id: save_ref.clone(),
                    button: MouseButton::Left,
                }],
                wait_settle_ms: None,
                return_dirty_crop: false,
            },
        )
        .await;

        let portal_wait = ipc_call(
            &sock,
            ClientMessage::WaitFor {
                condition: WaitCondition::PortalRequest,
                timeout_ms: 5000,
            },
        )
        .await;
        let cancel_req_id = match portal_wait {
            ServerResponse::WaitResult {
                matched: true,
                event: Some(ServerEvent::PortalRequest { request_id, .. }),
            } => request_id,
            other => panic!("expected PortalRequest for cancel test, got {other:?}"),
        };

        let cancel_resp = ipc_call(
            &sock,
            ClientMessage::RespondPortal {
                request_id: cancel_req_id,
                result: PortalReply::Cancel,
            },
        )
        .await;
        assert!(matches!(cancel_resp, ServerResponse::PortalResponded { .. }));

        // Verify app is still alive and status reflects Cancelled
        tokio::time::sleep(Duration::from_millis(250)).await;
        let state_after_cancel = ipc_call(
            &sock,
            ClientMessage::GetState {
                window_id: Some(win_id.clone()),
                include_bboxes: false,
            },
        )
        .await;
        match state_after_cancel {
            ServerResponse::State {
                state_rev,
                windows,
                trees,
            } => {
                assert_eq!(windows.len(), 1, "B2: app must stay alive after portal cancel");
                assert!(
                    tree_contains_name(&trees[0].nodes, "Cancelled"),
                    "B2: expected Cancelled status in tree:\n{}",
                    trees[0].compact_text
                );
                rev = state_rev;
            }
            other => panic!("unexpected state after cancel: {other:?}"),
        }

        // B2 (part 2) + B3 verification: Trigger SaveFile again and save to a nested
        // non-existent directory; verify parent dirs are created and content is "save" (US-QWERTY)!
        let _ = ipc_call(
            &sock,
            ClientMessage::ExecuteBatch {
                expected_rev: rev,
                window_id: win_id.clone(),
                actions: vec![Action::ClickRef {
                    ref_id: save_ref.clone(),
                    button: MouseButton::Left,
                }],
                wait_settle_ms: None,
                return_dirty_crop: false,
            },
        )
        .await;

        let portal_wait2 = ipc_call(
            &sock,
            ClientMessage::WaitFor {
                condition: WaitCondition::PortalRequest,
                timeout_ms: 5000,
            },
        )
        .await;
        let save_req_id = match portal_wait2 {
            ServerResponse::WaitResult {
                matched: true,
                event: Some(ServerEvent::PortalRequest { request_id, .. }),
            } => request_id,
            other => panic!("expected PortalRequest for save test, got {other:?}"),
        };

        let nested_out = runtime_dir.join("nested/sub/dir/out.txt");
        let accept_resp = ipc_call(
            &sock,
            ClientMessage::RespondPortal {
                request_id: save_req_id,
                result: PortalReply::Accept {
                    paths: vec![nested_out.to_string_lossy().to_string()],
                },
            },
        )
        .await;
        assert!(matches!(accept_resp, ServerResponse::PortalResponded { .. }));

        let save_deadline = Instant::now() + Duration::from_secs(3);
        // The file exists before its content does.
    while std::fs::read(&nested_out).map_or(true, |b| b.is_empty()) {
            assert!(
                Instant::now() < save_deadline,
                "B2 nit: nested save file was not created at {}",
                nested_out.display()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let saved_text = std::fs::read_to_string(&nested_out).unwrap();
        assert_eq!(
            saved_text, "save",
            "B3: US-QWERTY press_key should have typed 'save', got {:?}",
            saved_text
        );

        // B7.4: Per-window takeover curtain — lock w1, verify w1 is blocked with ErrHumanControlActive
        let tk = ipc_call(
            &sock,
            ClientMessage::RequestTakeover {
                window_id: win_id.clone(),
                reason: "dogfood-test".into(),
                timeout_s: 30,
            },
        )
        .await;
        let session_id = match tk {
            ServerResponse::TakeoverStarted { session_id, .. } => session_id,
            other => panic!("expected HumanTakeoverStarted, got {other:?}"),
        };

        let blocked = ipc_call(
            &sock,
            ClientMessage::ExecuteBatch {
                expected_rev: rev,
                window_id: win_id.clone(),
                actions: vec![Action::PressKey {
                    keysym: "Escape".into(),
                    modifiers: vec![],
                }],
                wait_settle_ms: None,
                return_dirty_crop: false,
            },
        )
        .await;
        match blocked {
            ServerResponse::Error { error } => {
                assert_eq!(error.code, ErrorCode::ErrHumanControlActive);
            }
            other => panic!("expected ErrHumanControlActive on locked window, got {other:?}"),
        }

        let _ = ipc_call(
            &sock,
            ClientMessage::CancelTakeover { session_id },
        )
        .await;
    });
}
