use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use calloop::{LoopHandle, RegistrationToken};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::pixman::PixmanRenderer;
use smithay::backend::renderer::Offscreen;
use smithay::desktop::{PopupGrab, PopupManager, Space, Window};
use smithay::input::{Seat, SeatState};
use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
use smithay::reexports::wayland_server::backend::{GlobalId, ObjectId};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::DisplayHandle;
use smithay::utils::{Buffer as BufferCoords, Point, Size, Transform};
use smithay::wayland::compositor::{CompositorClientState, CompositorState};
use smithay::wayland::output::OutputManagerState;
use smithay::wayland::selection::data_device::DataDeviceState;
use smithay::wayland::shell::xdg::XdgShellState;
use smithay::wayland::shm::ShmState;
use tokio::sync::oneshot;
use tracing::{debug, info, warn};
use wayagent_proto::{
    Action, ErrorCode, Rect, ServerEvent, SnapshotRegion, WindowInfo, WireError,
};

pub const DEFAULT_OUTPUT_WIDTH: i32 = 1280;
pub const DEFAULT_OUTPUT_HEIGHT: i32 = 720;
pub const OUTPUT_STRIDE_X: i32 = 4096;
pub const CURSOR_BLINK_MAX_W: i32 = 20;
pub const CURSOR_BLINK_MAX_H: i32 = 28;
pub const CURSOR_BLINK_WINDOW_MS: u64 = 1200;
pub const DEFAULT_SETTLE_QUIET_MS: u64 = 100;

#[derive(Debug, Clone)]
pub struct CompositorConfig {
    pub runtime_dir: PathBuf,
    pub wayland_display: String,
    pub socket_path: PathBuf,
    pub enable_xwayland: bool,
    pub session_env: BTreeMap<String, String>,
}

#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl smithay::reexports::wayland_server::backend::ClientData for ClientState {
    fn initialized(&self, _client_id: smithay::reexports::wayland_server::backend::ClientId) {}
    fn disconnected(
        &self,
        _client_id: smithay::reexports::wayland_server::backend::ClientId,
        _reason: smithay::reexports::wayland_server::backend::DisconnectReason,
    ) {
    }
}

pub struct ManagedWindow {
    pub window_id: String,
    pub index: usize,
    pub window: Window,
    pub output: Output,
    pub output_global: GlobalId,
    pub offscreen: pixman::Image<'static, 'static>,
    pub damage_tracker: OutputDamageTracker,
    pub pid: u32,
    pub app_id: String,
    pub title: String,
    pub width: i32,
    pub height: i32,
    pub is_popup: bool,
    pub parent_window_id: Option<String>,
    pub damage_history: VecDeque<(Rect, Instant)>,
    pub dirty_rects: Vec<Rect>,
    pub last_meaningful_commit_at: Instant,
    pub settled: bool,
    pub needs_render: bool,
    pub a11y_node_count: usize,
    /// `WindowOpened` is deferred until the first commit so the event carries
    /// the toplevel's real app_id/title (both are set after `new_toplevel`).
    pub open_event_pending: bool,
    /// True when the open event went out with an empty app_id; a later
    /// metadata update re-announces the window with its real app_id.
    pub open_event_needs_metadata: bool,
}

impl ManagedWindow {
    pub fn info(&self, privacy_locked: bool) -> WindowInfo {
        WindowInfo {
            window_id: self.window_id.clone(),
            app_id: self.app_id.clone(),
            title: self.title.clone(),
            pid: self.pid,
            width: self.width,
            height: self.height,
            is_popup: self.is_popup,
            parent_window_id: self.parent_window_id.clone(),
            privacy_locked,
            a11y_node_count: self.a11y_node_count,
        }
    }

    /// Record a surface damage rect, filtering out cursor-blink / small spinner loops.
    /// Returns true if this was meaningful (non-blink) damage.
    pub fn record_damage(&mut self, rect: Rect, now: Instant) -> bool {
        if rect.is_empty() {
            return false;
        }
        // Prune old history
        while let Some((_, ts)) = self.damage_history.front() {
            if now.duration_since(*ts).as_millis() as u64 > CURSOR_BLINK_WINDOW_MS {
                self.damage_history.pop_front();
            } else {
                break;
            }
        }

        let is_small = rect.width <= CURSOR_BLINK_MAX_W && rect.height <= CURSOR_BLINK_MAX_H;
        let repeats_same_rect = is_small
            && self
                .damage_history
                .iter()
                .any(|(prev, _)| *prev == rect);

        if self.damage_history.len() >= 10 {
            self.damage_history.pop_front();
        }
        self.damage_history.push_back((rect, now));

        self.needs_render = true;
        if repeats_same_rect {
            debug!(win = %self.window_id, ?rect, "suppressed cursor-blink damage");
            return false;
        }

        self.dirty_rects.push(rect);
        self.last_meaningful_commit_at = now;
        self.settled = false;
        true
    }
}

#[derive(Debug, Clone)]
pub enum ControlMode {
    AgentControl,
    HumanTakeover {
        session_id: String,
        window_id: String,
        locked_pid: u32,
        reason: String,
    },
}

pub struct RawFrameCapture {
    pub state_rev: u64,
    pub window_id: String,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub dirty_rect: Option<Rect>,
    pub a11y_node_count: usize,
}

pub enum CompositorCommand {
    GetState {
        window_id: Option<String>,
        reply: oneshot::Sender<Result<(u64, Vec<WindowInfo>), WireError>>,
    },
    CaptureFrame {
        window_id: String,
        region: SnapshotRegion,
        reply: oneshot::Sender<Result<RawFrameCapture, WireError>>,
    },
    ExecuteActions {
        expected_rev: u64,
        window_id: String,
        actions: Vec<Action>,
        reply: oneshot::Sender<Result<(u64, usize, Option<Rect>), WireError>>,
    },
    CheckRev {
        reply: oneshot::Sender<u64>,
    },
    PasteDelivered {
        reply: oneshot::Sender<bool>,
    },
    /// Stop offering the text: it is about to be typed instead.
    CancelPaste,
    CheckSettled {
        window_id: String,
        quiet_ms: u64,
        reply: oneshot::Sender<Option<(u64, Option<Rect>)>>,
    },
    BumpRevFromA11y {
        window_id: String,
        node_count: usize,
        reply: oneshot::Sender<u64>,
    },
    StartTakeover {
        session_id: String,
        window_id: String,
        reason: String,
        reply: oneshot::Sender<Result<(u32, u64), WireError>>,
    },
    EndTakeover {
        session_id: String,
        reply: oneshot::Sender<Result<(String, u64), WireError>>,
    },
    HumanInput {
        window_id: String,
        action: Action,
        reply: oneshot::Sender<Result<(), WireError>>,
    },
    CaptureTakeoverFrame {
        window_id: String,
        reply: oneshot::Sender<Result<RawFrameCapture, WireError>>,
    },
}

pub struct WayAgentState {
    pub display_handle: DisplayHandle,
    pub loop_handle: LoopHandle<'static, WayAgentState>,
    pub config: CompositorConfig,

    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub shm_state: ShmState,
    pub output_manager_state: OutputManagerState,
    pub seat_state: SeatState<WayAgentState>,
    pub data_device_state: DataDeviceState,
    pub seat: Seat<WayAgentState>,
    pub space: Space<Window>,
    pub popups: PopupManager,
    pub renderer: PixmanRenderer,
    pub _default_output: Output,

    pub windows: BTreeMap<String, ManagedWindow>,
    pub popup_ids: HashMap<ObjectId, String>,
    pub popup_seq: u64,
    /// Popups that took an input grab, which menus do and tooltips do not.
    pub grabbing_popups: HashSet<ObjectId>,
    /// Root toplevel and grab of the currently open menu/popover chain.
    pub popup_grab: Option<(WlSurface, PopupGrab<WayAgentState>)>,
    pub next_window_idx: usize,
    pub state_rev: u64,
    pub start_time: Instant,

    pub pending_frame_callbacks: usize,
    pub frame_timer_token: Option<RegistrationToken>,
    pub settle_timer_token: Option<RegistrationToken>,
    pub paste_clear_timer_token: Option<RegistrationToken>,

    pub control_mode: ControlMode,
    pub event_tx: crate::events::EventBus,
    pub clipboard_text: Option<String>,
    pub pending_paste_text: Option<String>,
    /// The focused application has fetched the latest pasted text.
    pub paste_delivered: bool,
    pub serial_counter: u32,
}

impl WayAgentState {
    pub fn new(
        display_handle: DisplayHandle,
        loop_handle: LoopHandle<'static, WayAgentState>,
        config: CompositorConfig,
        event_tx: crate::events::EventBus,
    ) -> Result<Self> {
        let compositor_state = CompositorState::new::<Self>(&display_handle);
        let xdg_shell_state = XdgShellState::new::<Self>(&display_handle);
        let shm_state = ShmState::new::<Self>(&display_handle, vec![]);
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&display_handle);
        let mut seat_state = SeatState::new();
        let data_device_state = DataDeviceState::new::<Self>(&display_handle);

        let mut seat = seat_state.new_wl_seat(&display_handle, "wayagent-seat-0");
        seat.add_keyboard(
            smithay::input::keyboard::XkbConfig {
                layout: "us",
                ..Default::default()
            },
            200,
            25,
        )?;
        seat.add_pointer();

        let renderer = PixmanRenderer::new()?;

        // Advertise a default virtual wl_output at startup so clients that require
        // a monitor before creating their first window (Chromium/Electron, GIMP, Krita)
        // never see 0 outputs. Positioned at (-OUTPUT_STRIDE_X, 0) so it does not
        // overlap per-window virtual outputs (0, 4096, 8192, ...).
        let default_output = Output::new(
            "wayagent-out-default".to_string(),
            PhysicalProperties {
                size: (338, 190).into(),
                subpixel: Subpixel::None,
                make: "WayAgent".into(),
                model: "VirtualCanvas".into(),
            },
        );
        let default_mode = Mode {
            size: (DEFAULT_OUTPUT_WIDTH, DEFAULT_OUTPUT_HEIGHT).into(),
            refresh: 30_000,
        };
        default_output.change_current_state(
            Some(default_mode),
            Some(Transform::Normal),
            None,
            Some(Point::from((-OUTPUT_STRIDE_X, 0))),
        );
        default_output.set_preferred(default_mode);
        let _default_global = default_output.create_global::<Self>(&display_handle);
        let mut space = Space::default();
        space.map_output(&default_output, Point::from((-OUTPUT_STRIDE_X, 0)));

        Ok(Self {
            display_handle,
            loop_handle,
            config,
            compositor_state,
            xdg_shell_state,
            shm_state,
            output_manager_state,
            seat_state,
            data_device_state,
            seat,
            space,
            popups: PopupManager::default(),
            renderer,
            _default_output: default_output,
            windows: BTreeMap::new(),
            popup_ids: HashMap::new(),
            popup_seq: 0,
            grabbing_popups: HashSet::new(),
            popup_grab: None,
            next_window_idx: 0,
            state_rev: 1,
            start_time: Instant::now(),
            pending_frame_callbacks: 0,
            frame_timer_token: None,
            settle_timer_token: None,
            paste_clear_timer_token: None,
            control_mode: ControlMode::AgentControl,
            event_tx,
            clipboard_text: None,
            pending_paste_text: None,
            paste_delivered: false,
            serial_counter: 1,
        })
    }

    pub fn next_serial(&mut self) -> smithay::utils::Serial {
        self.serial_counter = self.serial_counter.wrapping_add(1);
        smithay::utils::Serial::from(self.serial_counter)
    }

    pub fn bump_rev(&mut self) -> u64 {
        self.state_rev += 1;
        self.state_rev
    }

    pub fn is_window_privacy_locked(&self, window_id: &str) -> bool {
        let ControlMode::HumanTakeover {
            window_id: ref locked_wid,
            locked_pid,
            ..
        } = self.control_mode
        else {
            return false;
        };
        if locked_wid == window_id {
            return true;
        }
        if let Some(w) = self.windows.get(window_id) {
            if locked_pid != 0 && w.pid == locked_pid {
                return true;
            }
        }
        // Walk parent_window_id chain with a cycle guard so child/popup toplevels
        // parented to the taken-over window are also covered by the privacy curtain.
        let mut cur = window_id;
        for _ in 0..32 {
            let Some(parent) = self
                .windows
                .get(cur)
                .and_then(|w| w.parent_window_id.as_deref())
            else {
                break;
            };
            if parent == locked_wid {
                return true;
            }
            cur = parent;
        }
        false
    }

    pub fn allocate_virtual_window(
        &mut self,
        window: Window,
        pid: u32,
        app_id: String,
        title: String,
        is_popup: bool,
        parent_window_id: Option<String>,
    ) -> Result<String> {
        let idx = self.next_window_idx;
        self.next_window_idx += 1;
        let window_id = format!("w{}", idx + 1);

        let output = Output::new(
            format!("wayagent-out-{window_id}"),
            PhysicalProperties {
                size: (338, 190).into(), // ~96 DPI for 1280x720
                subpixel: Subpixel::None,
                make: "WayAgent".into(),
                model: "VirtualCanvas".into(),
            },
        );
        let mode = Mode {
            size: (DEFAULT_OUTPUT_WIDTH, DEFAULT_OUTPUT_HEIGHT).into(),
            refresh: 30_000,
        };
        let loc = Point::from(((idx as i32) * OUTPUT_STRIDE_X, 0));
        // Applications see every screen at the origin, where their window is. Told of the
        // real place, GTK3 moves its popup lists there and nobody sees them.
        output.change_current_state(Some(mode), Some(Transform::Normal), None, Some((0, 0).into()));
        output.set_preferred(mode);
        let output_global = output.create_global::<Self>(&self.display_handle);

        self.space.map_output(&output, loc);
        self.space.map_element(window.clone(), loc, false);
        if let Some(tl) = window.toplevel() {
            output.enter(tl.wl_surface());
        }

        let buf_size: Size<i32, BufferCoords> = (DEFAULT_OUTPUT_WIDTH, DEFAULT_OUTPUT_HEIGHT).into();
        let offscreen: pixman::Image<'static, 'static> = self.renderer.create_buffer(
            smithay::backend::allocator::Fourcc::Argb8888,
            buf_size,
        )?;
        let damage_tracker = OutputDamageTracker::from_output(&output);

        let now = Instant::now();
        let managed = ManagedWindow {
            window_id: window_id.clone(),
            index: idx,
            window,
            output,
            output_global,
            offscreen,
            damage_tracker,
            pid,
            app_id: app_id.clone(),
            title: title.clone(),
            width: DEFAULT_OUTPUT_WIDTH,
            height: DEFAULT_OUTPUT_HEIGHT,
            is_popup,
            parent_window_id: parent_window_id.clone(),
            damage_history: VecDeque::with_capacity(12),
            dirty_rects: vec![Rect {
                x: 0,
                y: 0,
                width: DEFAULT_OUTPUT_WIDTH,
                height: DEFAULT_OUTPUT_HEIGHT,
            }],
            last_meaningful_commit_at: now,
            settled: false,
            needs_render: true,
            a11y_node_count: 0,
            open_event_pending: !is_popup,
            open_event_needs_metadata: false,
        };
        self.windows.insert(window_id.clone(), managed);
        let rev = self.bump_rev();

        if is_popup {
            let _ = self.event_tx.send(ServerEvent::PopupOpened {
                state_rev: rev,
                window_id: window_id.clone(),
                parent_window_id: parent_window_id.unwrap_or_default(),
            });
        }
        // Toplevel `WindowOpened` is deferred to the first commit: at
        // `new_toplevel` time the client has not sent set_app_id/set_title
        // yet, so an immediate event would carry empty metadata and an
        // app_id-filtered `desktop_wait` could never match it.

        info!(%window_id, pid, state_rev = rev, "mapped virtual window");
        Ok(window_id)
    }

    pub fn arm_frame_pacer(&mut self) {
        if self.frame_timer_token.is_some() {
            return;
        }
        let timer = calloop::timer::Timer::from_duration(Duration::from_millis(33));
        match self.loop_handle.insert_source(timer, |_, _, state| {
            state.on_frame_tick()
        }) {
            Ok(token) => {
                self.frame_timer_token = Some(token);
            }
            Err(e) => warn!(error = %e, "failed to arm frame pacer timer"),
        }
    }

    pub fn on_frame_tick(&mut self) -> calloop::timer::TimeoutAction {
        let elapsed = self.start_time.elapsed();

        let mut remaining_callbacks = 0usize;
        for managed in self.windows.values() {
            managed.window.send_frame(
                &managed.output,
                elapsed,
                Some(Duration::ZERO),
                |_, _| Some(managed.output.clone()),
            );
            // Check if surface still has pending frame callbacks after send_frame
            if let Some(toplevel) = managed.window.toplevel() {
                if crate::handlers::surface_has_frame_callbacks(toplevel.wl_surface()) {
                    remaining_callbacks += 1;
                }
            }
        }
        let _ = self.display_handle.flush_clients();

        self.pending_frame_callbacks = remaining_callbacks;
        if remaining_callbacks > 0 {
            calloop::timer::TimeoutAction::ToDuration(Duration::from_millis(33))
        } else {
            // 0 Hz idle CPU!
            self.frame_timer_token = None;
            calloop::timer::TimeoutAction::Drop
        }
    }

    pub fn schedule_settle_check(&mut self) {
        if self.settle_timer_token.is_some() {
            return;
        }
        let timer = calloop::timer::Timer::from_duration(Duration::from_millis(
            DEFAULT_SETTLE_QUIET_MS + 10,
        ));
        if let Ok(token) = self.loop_handle.insert_source(timer, |_, _, state| {
            state.check_settled_windows()
        }) {
            self.settle_timer_token = Some(token);
        }
    }

    fn check_settled_windows(&mut self) -> calloop::timer::TimeoutAction {
        let now = Instant::now();
        let mut any_unsettled = false;
        let mut settled_events = Vec::new();

        for managed in self.windows.values_mut() {
            if !managed.settled {
                let quiet = now
                    .duration_since(managed.last_meaningful_commit_at)
                    .as_millis() as u64;
                if quiet >= DEFAULT_SETTLE_QUIET_MS {
                    managed.settled = true;
                    let dirty = wayagent_vision::merge_and_pad_rects(
                        &managed.dirty_rects,
                        16,
                        managed.width,
                        managed.height,
                    );
                    settled_events.push((managed.window_id.clone(), dirty));
                } else {
                    any_unsettled = true;
                }
            }
        }

        for (window_id, dirty_rect) in settled_events {
            let _ = self.event_tx.send(ServerEvent::SurfaceSettled {
                state_rev: self.state_rev,
                window_id,
                dirty_rect,
            });
        }

        if any_unsettled {
            calloop::timer::TimeoutAction::ToDuration(Duration::from_millis(40))
        } else {
            self.settle_timer_token = None;
            calloop::timer::TimeoutAction::Drop
        }
    }

    pub fn render_dirty_windows(&mut self) {
        let win_ids: Vec<String> = self
            .windows
            .iter()
            .filter(|(_, w)| w.needs_render)
            .map(|(k, _)| k.clone())
            .collect();
        for id in win_ids {
            if let Err(e) = crate::renderer::render_window(self, &id) {
                warn!(window_id = %id, error = %e, "render_window failed");
            }
        }
    }

    pub fn window_not_found(&self, window_id: &str) -> String {
        let open: Vec<String> = self
            .windows
            .values()
            .filter(|w| !self.is_window_privacy_locked(&w.window_id))
            .map(|w| format!("{} {:?}", w.window_id, w.title))
            .collect();
        format!("window {window_id} not found; open windows: [{}]", open.join(", "))
    }

    pub fn handle_command(&mut self, cmd: CompositorCommand) {
        match cmd {
            CompositorCommand::GetState { window_id, reply } => {
                if let Some(ref wid) = window_id {
                    if self.is_window_privacy_locked(wid) {
                        let _ = reply.send(Err(WireError::new(
                            ErrorCode::ErrPrivacyCurtain,
                            format!("window {wid} is behind human takeover privacy curtain"),
                        )));
                        return;
                    }
                    if let Some(w) = self.windows.get(wid) {
                        let _ = reply.send(Ok((self.state_rev, vec![w.info(false)])));
                    } else {
                        let _ = reply.send(Err(WireError::new(
                            ErrorCode::ErrWindowNotFound,
                            self.window_not_found(wid),
                        )));
                    }
                } else {
                    // Untargeted listing: keep privacy-locked windows visible but
                    // redacted, so a polling agent sees that a window exists behind
                    // the curtain instead of concluding every window closed. The
                    // title can reveal page content, so it is blanked; no tree is
                    // ever crawled for a locked window (see crawl_windows).
                    let list = self
                        .windows
                        .values()
                        .map(|w| {
                            if self.is_window_privacy_locked(&w.window_id) {
                                let mut info = w.info(true);
                                info.title = String::new();
                                info.a11y_node_count = 0;
                                info
                            } else {
                                w.info(false)
                            }
                        })
                        .collect();
                    let _ = reply.send(Ok((self.state_rev, list)));
                }
            }
            CompositorCommand::CaptureFrame {
                window_id,
                region,
                reply,
            } => {
                if self.is_window_privacy_locked(&window_id) {
                    let _ = reply.send(Err(WireError::new(
                        ErrorCode::ErrPrivacyCurtain,
                        format!("window {window_id} is behind human takeover privacy curtain"),
                    )));
                    return;
                }
                let res = crate::renderer::capture_window_rgba(self, &window_id, region);
                let _ = reply.send(res);
            }
            CompositorCommand::CaptureTakeoverFrame { window_id, reply } => {
                if !self.is_window_privacy_locked(&window_id) {
                    let _ = reply.send(Err(WireError::new(
                        ErrorCode::ErrTakeoverNotFound,
                        format!("human takeover is not active for window {window_id}"),
                    )));
                    return;
                }
                let res =
                    crate::renderer::capture_window_rgba(self, &window_id, SnapshotRegion::Full);
                let _ = reply.send(res);
            }
            CompositorCommand::ExecuteActions {
                expected_rev,
                window_id,
                actions,
                reply,
            } => {
                if self.is_window_privacy_locked(&window_id) {
                    let _ = reply.send(Err(WireError::new(
                        ErrorCode::ErrHumanControlActive,
                        "human takeover is active on this window; agent seat is detached",
                    )));
                    return;
                }
                if expected_rev != self.state_rev {
                    let _ = reply.send(Err(WireError::stale_state(
                        expected_rev,
                        self.state_rev,
                        None,
                    )));
                    return;
                }
                if !self.windows.contains_key(&window_id) {
                    let _ = reply.send(Err(WireError::new(
                        ErrorCode::ErrWindowNotFound,
                        self.window_not_found(&window_id),
                    )));
                    return;
                }
                if actions.is_empty() {
                    let dirty = self.windows.get(&window_id).and_then(|w| {
                        wayagent_vision::merge_and_pad_rects(&w.dirty_rects, 16, w.width, w.height)
                    });
                    let _ = reply.send(Ok((self.state_rev, 0, dirty)));
                    return;
                }

                // Clear dirty rects before non-empty batch to track post-action damage
                if let Some(w) = self.windows.get_mut(&window_id) {
                    w.dirty_rects.clear();
                }

                let mut executed = 0usize;
                for act in actions {
                    if let Err(mut e) = crate::input::execute_action(self, &window_id, &act) {
                        e.executed_actions = Some(executed);
                        let _ = reply.send(Err(e));
                        return;
                    }
                    executed += 1;
                }
                let _ = self.display_handle.flush_clients();
                self.arm_frame_pacer();
                self.schedule_settle_check();

                let dirty = self.windows.get(&window_id).and_then(|w| {
                    wayagent_vision::merge_and_pad_rects(&w.dirty_rects, 16, w.width, w.height)
                });
                let _ = reply.send(Ok((self.state_rev, executed, dirty)));
            }
            CompositorCommand::CheckRev { reply } => {
                let _ = reply.send(self.state_rev);
            }
            CompositorCommand::CancelPaste => self.pending_paste_text = None,
            CompositorCommand::PasteDelivered { reply } => {
                let _ = reply.send(self.paste_delivered);
            }
            CompositorCommand::CheckSettled {
                window_id,
                quiet_ms,
                reply,
            } => {
                let res = self.windows.get(&window_id).and_then(|w| {
                    let elapsed_ms = w.last_meaningful_commit_at.elapsed().as_millis() as u64;
                    if w.settled || elapsed_ms >= quiet_ms {
                        let dirty = wayagent_vision::merge_and_pad_rects(
                            &w.dirty_rects,
                            16,
                            w.width,
                            w.height,
                        );
                        Some((self.state_rev, dirty))
                    } else {
                        None
                    }
                });
                let _ = reply.send(res);
            }
            CompositorCommand::BumpRevFromA11y {
                window_id,
                node_count,
                reply,
            } => {
                if let Some(w) = self.windows.get_mut(&window_id) {
                    w.a11y_node_count = node_count;
                }
                let rev = self.bump_rev();
                let _ = reply.send(rev);
            }
            CompositorCommand::StartTakeover {
                session_id,
                window_id,
                reason,
                reply,
            } => {
                if matches!(self.control_mode, ControlMode::HumanTakeover { .. }) {
                    let _ = reply.send(Err(WireError::new(
                        ErrorCode::ErrHumanControlActive,
                        "another human takeover session is already active",
                    )));
                    return;
                }
                let Some(w) = self.windows.get(&window_id) else {
                    let _ = reply.send(Err(WireError::new(
                        ErrorCode::ErrWindowNotFound,
                        self.window_not_found(&window_id),
                    )));
                    return;
                };
                let pid = w.pid;
                self.control_mode = ControlMode::HumanTakeover {
                    session_id,
                    window_id,
                    locked_pid: pid,
                    reason,
                };
                let rev = self.bump_rev();
                let _ = reply.send(Ok((pid, rev)));
            }
            CompositorCommand::EndTakeover { session_id, reply } => {
                let wid = match &self.control_mode {
                    ControlMode::HumanTakeover {
                        session_id: sid,
                        window_id,
                        ..
                    } if sid == &session_id => window_id.clone(),
                    _ => {
                        let _ = reply.send(Err(WireError::new(
                            ErrorCode::ErrTakeoverNotFound,
                            format!("takeover session {session_id} not active"),
                        )));
                        return;
                    }
                };
                self.control_mode = ControlMode::AgentControl;
                // Clipboard access was decided under takeover rules; the next action refocuses.
                if let Some(kbd) = self.seat.get_keyboard() {
                    let serial = self.next_serial();
                    kbd.set_focus(self, None, serial);
                }
                // Clear transient clipboard buffer on takeover exit
                self.clipboard_text = None;
                self.pending_paste_text = None;
                smithay::wayland::selection::data_device::clear_data_device_selection(
                    &self.display_handle,
                    &self.seat,
                );
                let rev = self.bump_rev();
                let _ = reply.send(Ok((wid, rev)));
            }
            CompositorCommand::HumanInput {
                window_id,
                action,
                reply,
            } => {
                if !self.is_window_privacy_locked(&window_id) {
                    let _ = reply.send(Err(WireError::new(
                        ErrorCode::ErrTakeoverNotFound,
                        format!("human takeover is not active for window {window_id}"),
                    )));
                    return;
                }
                let res = crate::input::execute_action(self, &window_id, &action);
                let _ = self.display_handle.flush_clients();
                self.arm_frame_pacer();
                let _ = reply.send(res);
            }
        }
    }
}
