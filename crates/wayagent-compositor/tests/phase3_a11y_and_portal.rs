use std::collections::BTreeMap;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use wayagent_proto::framing::memfd_ipc;
use wayagent_proto::{
    encode_frame, A11yNode, Action, ClientMessage, EventFilter, MouseButton, PortalReply,
    PortalRequestKind, ServerEvent, ServerResponse,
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

fn find_node_by_name<'a>(nodes: &'a [A11yNode], name: &str) -> Option<&'a A11yNode> {
    for n in nodes {
        if n.name == name {
            return Some(n);
        }
        if let Some(found) = find_node_by_name(&n.children, name) {
            return Some(found);
        }
    }
    None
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
fn phase3_semantic_click_ref_and_portal_save_file() {
    portal_flow(false);
}

#[test]
fn cancelled_portal_cannot_be_reused() {
    portal_flow(true);
}

fn portal_flow(cancel: bool) {
    let out_file = PathBuf::from(format!("/tmp/wayagent-p3-{cancel}-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&out_file);

    let daemon = TestDaemon::start(if cancel { "cancel" } else { "p3" });
    let sock = daemon.connect();
    let sub_sock = daemon.connect();

    // Subscribe to portal_request events
    let sub_resp = rpc(
        &sub_sock,
        &ClientMessage::Subscribe {
            filter: EventFilter {
                window_id: None,
                event_types: vec!["portal_request".into()],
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

    // Poll GetState until AT-SPI2 exposes the "Save" button
    let (state_rev, window_id, save_ref) = {
        let start = Instant::now();
        loop {
            let resp = rpc(
                &sock,
                &ClientMessage::GetState {
                    window_id: None,
                    include_bboxes: true,
                },
            );
            if let ServerResponse::State {
                state_rev,
                windows,
                trees,
            } = resp
            {
                if let Some(tree) = trees.first() {
                    if let Some(save_node) = find_node_by_name(&tree.nodes, "Save") {
                        eprintln!("Compact AT-SPI2 tree:\n{}", tree.compact_text);
                        break (
                            state_rev,
                            windows[0].window_id.clone(),
                            save_node.ref_id.clone(),
                        );
                    }
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "timed out waiting for AT-SPI2 'Save' button"
            );
            std::thread::sleep(Duration::from_millis(150));
        }
    };

    // Click "Save" using ONLY ClickRef (zero coordinates, zero screenshots!)
    let batch_resp = rpc(
        &sock,
        &ClientMessage::ExecuteBatch {
            expected_rev: state_rev,
            window_id,
            actions: vec![Action::ClickRef {
                ref_id: save_ref,
                button: MouseButton::Left,
            }],
            wait_settle_ms: None,
            return_dirty_crop: false,
        },
    );
    assert!(
        matches!(batch_resp, ServerResponse::BatchResult { executed_actions: 1, .. }),
        "expected BatchResult(1), got {batch_resp:?}"
    );

    // Catch PortalRequest event from subscriber socket
    sub_sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let ev_resp = recv_event(&sub_sock);
    let request_id = match ev_resp {
        ServerResponse::Event {
            event:
                ServerEvent::PortalRequest {
                    request_id,
                    kind: PortalRequestKind::SaveFile,
                    ..
                },
        } => request_id,
        other => panic!("expected PortalRequest(SaveFile), got {other:?}"),
    };

    if cancel {
        let wait = ClientMessage::WaitFor {
            condition: wayagent_proto::WaitCondition::PortalRequest,
            timeout_ms: 100,
        };
        assert!(matches!(rpc(&sock, &wait), ServerResponse::WaitResult { matched: true, .. }));
        let cancel = ClientMessage::RespondPortal { request_id: request_id.clone(), result: PortalReply::Cancel };
        assert!(matches!(rpc(&sock, &cancel), ServerResponse::PortalResponded { .. }));
        assert!(matches!(rpc(&sock, &wait), ServerResponse::WaitResult { matched: false, .. }));
        let replay = ClientMessage::RespondPortal {
            request_id,
            result: PortalReply::Accept { paths: vec![out_file.to_string_lossy().into_owned()] },
        };
        assert!(matches!(rpc(&sock, &replay), ServerResponse::Error { error } if error.code == wayagent_proto::ErrorCode::ErrPortalNotFound));
        assert!(!out_file.exists());
        return;
    }

    // Reply with target output file path
    let reply_resp = rpc(
        &sock,
        &ClientMessage::RespondPortal {
            request_id,
            result: PortalReply::Accept {
                paths: vec![out_file.to_string_lossy().into_owned()],
            },
        },
    );
    assert!(matches!(reply_resp, ServerResponse::PortalResponded { .. }));

    // Assert fixture app wrote the file to disk
    let start = Instant::now();
    // The file exists before its content does.
    while std::fs::read(&out_file).map_or(true, |b| b.is_empty()) {
        if start.elapsed() >= Duration::from_secs(3) {
            let st = rpc(
                &sock,
                &ClientMessage::GetState {
                    window_id: None,
                    include_bboxes: false,
                },
            );
            eprintln!("Post-portal state: {st:?}");
            panic!(
                "timed out waiting for fixture app to write {}",
                out_file.display()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let written = std::fs::read_to_string(&out_file).expect("read saved file");
    assert_eq!(written, "initial-content");
    let _ = std::fs::remove_file(&out_file);
}
