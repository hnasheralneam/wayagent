//! Regressions for batch staleness, popup input/rendering, append typing and
//! `desktop_wait` semantics. Every test drives a real daemon and GTK4 app.

use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use wayagent_proto::framing::memfd_ipc;
use wayagent_proto::{
    encode_frame, A11yNode, A11yTree, Action, ClientMessage, ErrorCode, MouseButton,
    ServerEvent, ServerResponse, SnapshotRegion, WaitCondition, WindowInfo,
};

struct Daemon {
    child: Child,
    dir: PathBuf,
    app_pid: u32,
}

impl Daemon {
    /// Start a daemon plus fixture and wait until its tree stops changing.
    fn start(tag: &str, fixture_args: &[&str]) -> Self {
        let dir = PathBuf::from(format!("/tmp/wayagent-rev-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_wayagentd"))
            .arg("--runtime-dir")
            .arg(&dir)
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn wayagentd");
        let mut daemon = Self { child, dir, app_pid: 0 };
        poll("ipc socket", || daemon.dir.join("wayagent.sock").exists().then_some(()));

        let mut cmd = vec![fixture_path()];
        cmd.extend(fixture_args.iter().map(|a| a.to_string()));
        match daemon.call(ClientMessage::LaunchApp { cmd, env: Default::default() }) {
            ServerResponse::AppLaunched { pid } => daemon.app_pid = pid,
            other => panic!("launch failed: {other:?}"),
        }
        poll("fixture tree", || (daemon.tree("w1")?.node_count > 3).then_some(()));
        daemon.stable_rev();
        daemon
    }

    fn call_with_image(&self, msg: ClientMessage) -> (ServerResponse, Option<Vec<u8>>) {
        let sock = UnixStream::connect(self.dir.join("wayagent.sock")).expect("connect");
        let frame = encode_frame(&msg).unwrap();
        memfd_ipc::send_frame_with_fd(sock.as_raw_fd(), &frame, None).unwrap();
        let (payload, fd) = memfd_ipc::recv_frame_with_fd(sock.as_raw_fd()).unwrap();
        let image = fd.map(|fd| {
            use std::io::{Read, Seek};
            let mut file = std::fs::File::from(fd);
            file.rewind().unwrap();
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).unwrap();
            bytes
        });
        (serde_json::from_slice(&payload).unwrap(), image)
    }

    fn call(&self, msg: ClientMessage) -> ServerResponse {
        self.call_with_image(msg).0
    }

    fn state(&self) -> (u64, Vec<WindowInfo>, Vec<A11yTree>) {
        match self.call(ClientMessage::GetState { window_id: None, include_bboxes: false }) {
            ServerResponse::State { state_rev, windows, trees } => (state_rev, windows, trees),
            other => panic!("expected state, got {other:?}"),
        }
    }

    fn tree(&self, window_id: &str) -> Option<A11yTree> {
        self.state().2.into_iter().find(|t| t.window_id == window_id)
    }

    fn stable_rev(&self) -> u64 {
        let mut last = (0, Instant::now());
        poll("stable state_rev", || {
            let rev = self.state().0;
            if rev != last.0 {
                last = (rev, Instant::now());
            }
            (last.1.elapsed() > Duration::from_millis(500)).then_some(rev)
        })
    }

    fn find(&self, name: &str) -> A11yNode {
        fn walk<'a>(nodes: &'a [A11yNode], name: &str) -> Option<&'a A11yNode> {
            nodes.iter().find_map(|n| {
                if n.name == name && n.role != "label" {
                    return Some(n);
                }
                walk(&n.children, name)
            })
        }
        let tree = self.tree("w1").expect("w1 tree");
        walk(&tree.nodes, name)
            .unwrap_or_else(|| panic!("no {name:?} in {}", tree.compact_text))
            .clone()
    }

    fn act(&self, rev: u64, actions: Vec<Action>) -> ServerResponse {
        self.call(ClientMessage::ExecuteBatch {
            expected_rev: rev,
            window_id: "w1".into(),
            actions,
            wait_settle_ms: None,
            return_dirty_crop: false,
        })
    }

    fn act_ok(&self, actions: Vec<Action>) {
        let resp = self.act(self.stable_rev(), actions);
        assert!(matches!(resp, ServerResponse::BatchResult { .. }), "{resp:?}");
    }

    fn wait(&self, condition: WaitCondition, timeout_ms: u64) -> bool {
        match self.call(ClientMessage::WaitFor { condition, timeout_ms }) {
            ServerResponse::WaitResult { matched, .. } => matched,
            other => panic!("expected wait result, got {other:?}"),
        }
    }

    fn signal_app(&self, signal: &str) {
        let status = Command::new("kill")
            .args([signal, &self.app_pid.to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn wait_for_text(&self, text: &str) {
        poll(text, || self.tree("w1")?.compact_text.contains(text).then_some(()));
    }

    fn snapshot(&self) -> image::RgbaImage {
        let (_, bytes) = self.call_with_image(ClientMessage::Snapshot {
            window_id: "w1".into(),
            region: SnapshotRegion::Full,
            grid_overlay: false,
        });
        image::load_from_memory(&bytes.expect("image fd")).unwrap().to_rgba8()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // SIGTERM first so wayagentd runs its isolated-session teardown (private
        // bus, AT-SPI, activated services); SIGKILL only as escalation. An instant
        // SIGKILL orphans the session bus: the SELinux domain transition on
        // dbus-daemon exec clears PR_SET_PDEATHSIG (see terminate_child_gracefully).
        wayagent_launcher::terminate_child_gracefully(&mut self.child, Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn fixture_path() -> String {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/gtk4-fixture/target/debug/gtk4-fixture");
    assert!(fixture.exists(), "build the gtk4-fixture first");
    fixture.to_string_lossy().into_owned()
}

fn poll<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn click(x: i32, y: i32) -> Action {
    Action::ClickPos { x, y, button: MouseButton::Left }
}

fn click_ref(node: &A11yNode) -> Action {
    Action::ClickRef { ref_id: node.ref_id.clone(), button: MouseButton::Left }
}

fn type_ref(node: &A11yNode, text: &str, replace: bool) -> Action {
    Action::TypeText {
        ref_id: Some(node.ref_id.clone()),
        text: text.into(),
        replace: Some(replace),
        submit: false,
    }
}

#[test]
fn modal_opening_mid_batch_stops_semantic_actions() {
    for typing in [false, true] {
        let d = Daemon::start("stale", &[]);
        let target = d.find(if typing { "Document" } else { "Save" });
        let rev = d.stable_rev();
        let action = if typing { type_ref(&target, "oops", true) } else { click_ref(&target) };
        let resp = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(400));
                d.signal_app("-USR1");
            });
            d.act(rev, vec![Action::WaitMs { ms: 1500 }, action])
        });
        match resp {
            ServerResponse::Error { error } => {
                assert_eq!(error.code, ErrorCode::ErrStaleState);
                assert!(error.current_rev.unwrap() > rev);
                assert_eq!(error.executed_actions, Some(1), "only the wait ran");
            }
            other => panic!("expected ERR_STALE_STATE, got {other:?}"),
        }
        if typing {
            assert_eq!(d.find("Document").value_len, Some("initial-content".len()));
        } else {
            assert!(!d.wait(WaitCondition::PortalRequest, 500), "Save must not have fired");
        }
    }
}

#[test]
fn popovers_are_drawn_once_and_receive_pointer_input() {
    let d = Daemon::start("popover", &["--popover"]);
    d.act_ok(vec![click(640, 56)]);
    d.stable_rev();

    // Centered 500px content plus a thin frame; a second copy used to stick out ~14px.
    let img = d.snapshot();
    let background = img.get_pixel(1100, 200);
    assert_ne!(img.get_pixel(640, 200), background, "popover not visible");
    let covered = (0..1280).filter(|x| img.get_pixel(*x, 200) != background).count();
    assert!((500..=530).contains(&covered), "popover covers {covered}px");

    d.act_ok(vec![click(640, 200)]);
    d.wait_for_text("Clicked: Popover Item");

    d.act_ok(vec![click(640, 325)]);
    d.stable_rev();
    d.act_ok(vec![click(640, 425)]);
    d.wait_for_text("Clicked: Nested Item");
}

#[test]
fn submitted_text_overwrites_a_one_line_field_unless_told_to_append() {
    let d = Daemon::start("overwrite", &[]);
    let submit = |text: &str, replace| Action::TypeText {
        ref_id: Some(d.find("Document").ref_id),
        text: text.into(),
        replace,
        submit: true,
    };
    d.act_ok(vec![submit("B6", None)]);
    d.stable_rev();
    assert_eq!(d.find("Document").value.as_deref(), Some("B6"));
    d.act_ok(vec![submit("7", Some(false))]);
    d.stable_rev();
    assert_eq!(d.find("Document").value.as_deref(), Some("B67"));
}

#[test]
fn replace_false_appends_to_existing_text() {
    let d = Daemon::start("append", &[]);
    let entry = d.find("Document");
    d.act_ok(vec![type_ref(&entry, "XY", false)]);
    d.stable_rev();
    assert_eq!(d.find("Document").value_len, Some("initial-contentXY".len()));

    // Non-ASCII takes the keyboard/clipboard fallback and must append as well.
    d.act_ok(vec![type_ref(&entry, "é", false)]);
    poll("non-ASCII append", || {
        (d.find("Document").value_len == Some("initial-contentXY".len() + 1)).then_some(())
    });

    // Two pastes in one batch must both arrive, in order, before the key that follows.
    let paste = |text: &str, replace| Action::TypeText {
        ref_id: None,
        text: text.into(),
        replace: Some(replace),
        submit: false,
    };
    let backspace = Action::PressKey { keysym: "BackSpace".into(), modifiers: vec![] };
    d.act_ok(vec![paste("twenty characters...", true), paste("and thirty characters more ...", false), backspace]);
    d.stable_rev();
    assert_eq!(d.find("Document").value_len, Some(49));

    d.act_ok(vec![type_ref(&entry, "new", true)]);
    d.stable_rev();
    assert_eq!(d.find("Document").value_len, Some(3));
}

#[test]
fn tree_changed_wait_needs_no_other_poller() {
    let d = Daemon::start("tree", &[]);
    let entry = d.find("Document");
    let rev = d.stable_rev();
    let wait = |ms| {
        d.wait(WaitCondition::TreeChanged { window_id: "w1".into(), since_rev: Some(rev) }, ms)
    };
    assert!(!wait(1500), "nothing changed yet");
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(400));
            d.act(rev, vec![type_ref(&entry, "changed", true)])
        });
        assert!(wait(5000), "change during the wait was missed");
    });
}

#[test]
fn window_opened_ignores_windows_that_have_closed() {
    let d = Daemon::start("closed", &[]);
    let opened = || WaitCondition::WindowOpened { app_id: None };
    assert!(d.wait(opened(), 500), "an open window should match at once");
    d.signal_app("-TERM");
    poll("window to close", || d.state().1.is_empty().then_some(()));
    assert!(!d.wait(opened(), 500), "matched a closed window");
}

/// Agents name the program they launched, which need not be part of the app id.
#[test]
fn window_opened_accepts_the_program_name_and_title() {
    let d = Daemon::start("named", &[]);
    for name in ["gtk4-fixture", "ORG.wayagent", "wayagent-fixture"] {
        assert!(d.wait(WaitCondition::WindowOpened { app_id: Some(name.into()) }, 1000), "{name}");
    }
    assert!(!d.wait(WaitCondition::WindowOpened { app_id: Some("firefox".into()) }, 500));
}

#[test]
fn portal_wait_ends_when_the_application_shows_its_own_file_dialog() {
    let d = Daemon::start("own-dialog", &["--file-dialog"]);
    let started = std::time::Instant::now();
    let wait = ClientMessage::WaitFor { condition: WaitCondition::PortalRequest, timeout_ms: 20_000 };
    match d.call(wait) {
        ServerResponse::WaitResult { matched: false, event: Some(ServerEvent::WindowOpened { title, .. }) } => {
            assert_eq!(title, "Own Save Dialog")
        }
        other => panic!("expected the dialog's window, got {other:?}"),
    }
    assert!(started.elapsed() < Duration::from_secs(12), "{:?}", started.elapsed());
}

/// GTK3 stops answering accessibility requests when an accessibility action opens a
/// blocking dialog. Needs Python with GTK3.
#[test]
fn gtk3_dialogs_opened_by_ref_do_not_block_the_tree() {
    let d = Daemon::start("gtk3", &[]);
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fixtures/gtk3_dialogs.py");
    let cmd = vec!["/usr/bin/python3".into(), script.into()];
    d.call(ClientMessage::LaunchApp { cmd, env: Default::default() });
    let window = |title: &str| {
        poll(title, || d.state().2.into_iter().find(|t| t.title == title && t.node_count > 1))
    };
    fn find(nodes: &[A11yNode], name: &str) -> Option<A11yNode> {
        nodes.iter().find_map(|n| (n.name == name).then(|| n.clone()).or_else(|| find(&n.children, name)))
    }
    let click_in = |title: &str, name: &str| {
        let tree = window(title);
        let node = find(&tree.nodes, name).unwrap_or_else(|| panic!("no {name} in {}", tree.compact_text));
        let (window_id, expected_rev) = (tree.window_id, d.stable_rev());
        match d.call(ClientMessage::ExecuteBatch {
            window_id,
            expected_rev,
            actions: vec![click_ref(&node)],
            wait_settle_ms: Some(300),
            return_dirty_crop: false,
        }) {
            ServerResponse::BatchResult { .. } => {}
            other => panic!("clicking {name}: {other:?}"),
        }
    };
    for (control, dialog) in [("Blocking Button", "From Button"), ("Shortcut Item", "From Shortcut Item")] {
        click_in("gtk3-dialogs", control);
        // `window` only returns once the dialog's own controls can be read.
        let started = Instant::now();
        click_in(dialog, "OK");
        assert!(started.elapsed() < Duration::from_secs(4), "{control}: {:?}", started.elapsed());
        poll("dialog to close", || d.state().1.iter().all(|w| w.title != dialog).then_some(()));
    }

    // No shortcut: the application does stop answering, but reading the state must not hang.
    click_in("gtk3-dialogs", "Plain Item");
    let started = Instant::now();
    let (_, _, trees) = d.state();
    assert!(started.elapsed() < Duration::from_secs(12), "{:?}", started.elapsed());
    assert!(trees.iter().any(|t| t.compact_text.contains("does not answer")), "{trees:?}");
}

/// List items only offer actions such as "select", which do not pick the option.
#[test]
fn click_ref_picks_a_dropdown_option() {
    let d = Daemon::start("dropdown", &["--popover"]);
    d.act_ok(vec![click_ref(&d.find("Standard"))]);
    let option = poll("open list", || {
        fn item<'a>(nodes: &'a [A11yNode]) -> Option<&'a A11yNode> {
            nodes.iter().find_map(|n| {
                let express = n.children.iter().any(|c| c.name == "Express");
                if n.role == "list_item" && express { Some(n) } else { item(&n.children) }
            })
        }
        item(&d.tree("w1")?.nodes).cloned()
    });
    d.act_ok(vec![click_ref(&option)]);
    d.wait_for_text("Chosen: 1");

    // The first pointer click after a popup closes must not be swallowed.
    d.act_ok(vec![click(640, 56)]);
    d.wait_for_text("Popover Item");
}

#[test]
fn clicks_outside_the_canvas_are_rejected() {
    let d = Daemon::start("bounds", &[]);
    match d.act(d.stable_rev(), vec![click(100, 5000)]) {
        ServerResponse::Error { error } => assert_eq!(error.code, ErrorCode::ErrInvalidAction),
        other => panic!("expected an error, got {other:?}"),
    }
}

/// GTK4 counts a notebook page's margin twice, which put clicks below small controls.
#[test]
fn controls_inside_a_notebook_page_are_hit() {
    fn find<'a>(nodes: &'a [A11yNode], name: &str) -> Option<&'a A11yNode> {
        nodes.iter().find_map(|n| {
            if n.name == name && n.role != "label" { Some(n) } else { find(&n.children, name) }
        })
    }
    let d = Daemon::start("notebook", &["--notebook"]);
    let checked = |name: &str| d.find(name).states.iter().any(|s| s == "checked");

    d.act_ok(vec![click_ref(&d.find("Strict Mode"))]);
    poll("Strict Mode checked by ref", || checked("Strict Mode").then_some(()));

    // The boxes shown to agents must point at the same place.
    let trees = match d.call(ClientMessage::GetState { window_id: None, include_bboxes: true }) {
        ServerResponse::State { trees, .. } => trees,
        other => panic!("expected state, got {other:?}"),
    };
    let (x, y) = find(&trees[0].nodes, "High").unwrap().bbox.expect("bbox").center();
    d.act_ok(vec![click(x, y)]);
    poll("High checked by position", || checked("High").then_some(()));
}

/// GTK4 buttons act 250 ms after a semantic click; the reply must not come before that.
#[test]
fn a_semantic_click_has_taken_effect_when_the_batch_returns() {
    let d = Daemon::start("click-delay", &["--popover"]);
    d.act_ok(vec![click_ref(&d.find("Menu"))]);
    d.wait_for_text("Popover Item");
    d.act_ok(vec![click_ref(&d.find("Popover Item"))]);
    let text = d.tree("w1").unwrap().compact_text;
    assert!(text.contains("Clicked: Popover Item"), "{text}");
}

#[test]
fn tree_shows_values_and_tooltips_but_not_passwords_or_hidden_controls() {
    let d = Daemon::start("values", &["--notebook"]);
    let text = d.tree("w1").unwrap().compact_text;
    assert!(text.contains("value=\"visible-value\""), "{text}");
    assert!(!text.contains("hunter2"), "password leaked: {text}");
    assert!(text.contains("button \"Rectangle Tool - Draw (R)\""), "{text}");
    assert!(!text.contains("Hidden Button"), "{text}");
}

/// A tooltip changes nothing that the agent relies on; a menu does.
#[test]
fn a_tooltip_does_not_make_the_state_stale() {
    fn find<'a>(nodes: &'a [A11yNode], name: &str) -> Option<&'a A11yNode> {
        nodes.iter().find_map(|n| {
            (n.name == name).then_some(n).or_else(|| find(&n.children, name))
        })
    }
    let d = Daemon::start("tooltip", &["--notebook"]);
    let rev = d.stable_rev();
    let trees = match d.call(ClientMessage::GetState { window_id: None, include_bboxes: true }) {
        ServerResponse::State { trees, .. } => trees,
        other => panic!("expected state, got {other:?}"),
    };
    let button = find(&trees[0].nodes, "Rectangle Tool - Draw (R)").expect("button");
    let (x, y) = button.bbox.expect("bbox").center();
    let before = d.snapshot();
    let hover = vec![Action::Scroll { x, y, dx: 0.0, dy: 1.0 }, Action::WaitMs { ms: 1500 }];
    assert!(matches!(d.act(rev, hover), ServerResponse::BatchResult { .. }));
    assert!(before != d.snapshot(), "no tooltip appeared");
    match d.act(rev, vec![click(5, 5)]) {
        ServerResponse::BatchResult { .. } => {}
        other => panic!("a tooltip made the state stale: {other:?}"),
    }

    let d = Daemon::start("menu-rev", &["--popover"]);
    let rev = d.stable_rev();
    d.act(rev, vec![click_ref(&d.find("Menu")), Action::WaitMs { ms: 300 }]);
    match d.act(rev, vec![click(5, 5)]) {
        ServerResponse::Error { error } => assert_eq!(error.code, ErrorCode::ErrStaleState),
        other => panic!("input accepted with an unseen menu open: {other:?}"),
    }
}

/// A window opening while the tree is read must not be covered by the returned revision.
#[test]
fn state_does_not_vouch_for_a_window_it_does_not_list() {
    let d = Daemon::start("state-race", &[]);
    // The read also has to find a change of its own, which is what bumps the revision.
    d.act_ok(vec![type_ref(&d.find("Document"), "changed", true)]);
    d.signal_app("-STOP");
    std::thread::scope(|scope| {
        let state = scope.spawn(|| d.state());
        std::thread::sleep(Duration::from_millis(150));
        let cmd = vec![fixture_path(), "--new-instance".into()];
        d.call(ClientMessage::LaunchApp { cmd, env: Default::default() });
        // The new window maps while the first application is still not answering.
        std::thread::sleep(Duration::from_millis(1300));
        d.signal_app("-CONT");
        let (rev, windows, _) = state.join().unwrap();
        if windows.len() == 1 {
            match d.act(rev, vec![click(5, 5)]) {
                ServerResponse::Error { error } => assert_eq!(error.code, ErrorCode::ErrStaleState),
                other => panic!("input accepted with an unseen window open: {other:?}"),
            }
        }
    });
}

/// Drag-and-drop needs the pointer to take its time, wheels report whole notches, and text
/// after a shortcut must wait for the field that the shortcut opens.
#[test]
fn dragging_scrolling_and_typing_after_a_shortcut_reach_the_application() {
    fn find(nodes: &[A11yNode], name: &str) -> Option<A11yNode> {
        nodes.iter().find_map(|n| (n.name == name).then(|| n.clone()).or_else(|| find(&n.children, name)))
    }
    let d = Daemon::start("pointer", &[]);
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fixtures/gtk3_pointer.py");
    let cmd = vec!["/usr/bin/python3".into(), script.into()];
    d.call(ClientMessage::LaunchApp { cmd, env: Default::default() });
    let tree = || match d.call(ClientMessage::GetState { window_id: None, include_bboxes: true }) {
        ServerResponse::State { trees, .. } => trees.into_iter().find(|t| t.title == "Pointer"),
        other => panic!("expected state, got {other:?}"),
    };
    poll("window", || tree().filter(|t| t.compact_text.contains("Tray")));
    let center = |name: &str| {
        let node = find(&tree().unwrap().nodes, name).unwrap_or_else(|| panic!("no {name}"));
        node.bbox.expect("bbox").center()
    };
    let act = |actions: Vec<Action>| {
        let window_id = tree().unwrap().window_id;
        match d.call(ClientMessage::ExecuteBatch {
            window_id,
            expected_rev: d.stable_rev(),
            actions,
            wait_settle_ms: Some(200),
            return_dirty_crop: false,
        }) {
            ServerResponse::BatchResult { .. } => {}
            other => panic!("{other:?}"),
        }
    };
    let wait_for = |text: &str| {
        let shown = || tree().unwrap().compact_text;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !shown().contains(text) {
            assert!(Instant::now() < deadline, "no {text:?} in {}", shown());
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    let ((x1, y1), (x2, y2)) = (center("Card"), center("Tray"));
    act(vec![Action::Drag { x1, y1, x2, y2, button: MouseButton::Left }]);
    wait_for("Dropped: card");

    let (x, y) = center("Wheel");
    act(vec![Action::Scroll { x, y, dx: 0.0, dy: 360.0 }]);
    wait_for("Scrolled: 3");
    act(vec![Action::Scroll { x, y, dx: 0.0, dy: -120.0 }]);
    wait_for("Scrolled: 2");

    let other = find(&tree().unwrap().nodes, "Other").unwrap();
    act(vec![Action::ClickRef { ref_id: other.ref_id, button: MouseButton::Right }]);
    wait_for("Pressed: button 3");

    let row = find(&tree().unwrap().nodes, "second.txt").unwrap();
    act(vec![click_ref(&row)]);
    wait_for("Selected: second.txt");

    let address = "http://127.0.0.1:8000/a-path/that-is-longer-than-one-piece?q=1";
    act(vec![
        Action::PressKey { keysym: "ctrl+l".into(), modifiers: vec![] },
        Action::TypeText { ref_id: None, text: address.into(), replace: None, submit: false },
    ]);
    wait_for(address);
}
