use std::time::Instant;

use smithay::backend::renderer::utils::on_commit_buffer_handler;
use smithay::desktop::{
    find_popup_root_surface, get_popup_toplevel_coords, PopupKeyboardGrab, PopupKind,
    PopupPointerGrab, PopupUngrabStrategy, Window,
};
use smithay::input::pointer::Focus;
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_seat::WlSeat;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, Resource};
use smithay::utils::{Rectangle, Serial};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    with_states, CompositorClientState, CompositorHandler, CompositorState, SurfaceAttributes,
};
use smithay::wayland::output::OutputHandler;
use smithay::wayland::selection::data_device::{
    set_data_device_focus, ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
};
use smithay::wayland::selection::{SelectionHandler, SelectionTarget};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
    XdgToplevelSurfaceData,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::{
    delegate_compositor, delegate_data_device, delegate_output, delegate_seat, delegate_shm,
    delegate_xdg_shell,
};
use tracing::{info, warn};
use wayagent_proto::{Rect, ServerEvent};

use crate::state::{ClientState, ControlMode, WayAgentState, DEFAULT_OUTPUT_HEIGHT, DEFAULT_OUTPUT_WIDTH};

pub fn surface_has_frame_callbacks(surface: &WlSurface) -> bool {
    with_states(surface, |states| {
        !states
            .cached_state
            .get::<SurfaceAttributes>()
            .current()
            .frame_callbacks
            .is_empty()
    })
}

impl CompositorHandler for WayAgentState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<ClientState>().unwrap().compositor_state
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        self.event_tx.notify_commit();

        // Extract damage & frame callback presence
        let (has_callbacks, damage_rects) = with_states(surface, |states| {
            let mut guard = states.cached_state.get::<SurfaceAttributes>();
            let attrs = guard.current();
            let has_cb = !attrs.frame_callbacks.is_empty();
            let mut rects = Vec::new();
            for d in &attrs.damage {
                let r = match d {
                    smithay::wayland::compositor::Damage::Buffer(r) => Rect {
                        x: r.loc.x,
                        y: r.loc.y,
                        width: r.size.w,
                        height: r.size.h,
                    },
                    smithay::wayland::compositor::Damage::Surface(r) => Rect {
                        x: r.loc.x,
                        y: r.loc.y,
                        width: r.size.w,
                        height: r.size.h,
                    },
                };
                rects.push(r);
            }
            (has_cb, rects)
        });

        // Handle initial configure for unconfigured xdg_toplevels
        if let Some(window) = self
            .space
            .elements()
            .find(|w| w.toplevel().map(|t| t.wl_surface() == surface).unwrap_or(false))
            .cloned()
        {
            if let Some(toplevel) = window.toplevel() {
                let initial_configure_sent = with_states(surface, |states| {
                    states
                        .data_map
                        .get::<XdgToplevelSurfaceData>()
                        .map(|d| d.lock().unwrap().initial_configure_sent)
                        .unwrap_or(false)
                });
                if !initial_configure_sent {
                    toplevel.with_pending_state(|s| {
                        s.size = Some((DEFAULT_OUTPUT_WIDTH, DEFAULT_OUTPUT_HEIGHT).into());
                        s.states.set(xdg_toplevel::State::Activated);
                        // Fills its canvas: no shadow, so every toolkit reports the same coordinates.
                        s.states.set(xdg_toplevel::State::Maximized);
                    });
                    toplevel.send_configure();
                }
            }
        }

        // Update managed window metadata & damage tracking
        let now = Instant::now();
        let mut any_meaningful = false;
        let mut metadata_changed = false;
        let mut to_announce = Vec::new();

        for managed in self.windows.values_mut() {
            if managed
                .window
                .toplevel()
                .map(|t| t.wl_surface() == surface)
                .unwrap_or(false)
            {
                managed.window.on_commit();

                // Sync title & app_id
                let (new_title, new_app_id) = with_states(surface, |states| {
                    if let Some(data) = states.data_map.get::<XdgToplevelSurfaceData>() {
                        let d = data.lock().unwrap();
                        (d.title.clone(), d.app_id.clone())
                    } else {
                        (None, None)
                    }
                });
                let mut window_meta_changed = false;
                if let Some(t) = new_title {
                    if managed.title != t {
                        managed.title = t;
                        metadata_changed = true;
                        window_meta_changed = true;
                    }
                }
                if let Some(a) = new_app_id {
                    if managed.app_id != a {
                        managed.app_id = a;
                        metadata_changed = true;
                        window_meta_changed = true;
                    }
                }
                // Announce the window once its metadata is known: either the
                // deferred first-commit event, or a re-announcement when a
                // previously empty app_id finally arrives.
                if managed.open_event_pending
                    || (window_meta_changed
                        && managed.open_event_needs_metadata
                        && !managed.app_id.is_empty())
                {
                    managed.open_event_pending = false;
                    managed.open_event_needs_metadata = managed.app_id.is_empty();
                    to_announce.push((
                        managed.window_id.clone(),
                        managed.app_id.clone(),
                        managed.title.clone(),
                    ));
                }

                if damage_rects.is_empty() {
                    managed.needs_render = true;
                    managed.last_meaningful_commit_at = now;
                    managed.settled = false;
                    any_meaningful = true;
                } else {
                    let origin = managed.window.geometry().loc;
                    for r in &damage_rects {
                        let on_canvas = Rect {
                            x: r.x - origin.x,
                            y: r.y - origin.y,
                            ..*r
                        };
                        if managed.record_damage(on_canvas, now) {
                            any_meaningful = true;
                        }
                    }
                }
                break;
            }
        }

        if metadata_changed {
            self.bump_rev();
        }
        for (window_id, app_id, title) in to_announce {
            self.focus_window(&window_id);
            let _ = self.event_tx.send(ServerEvent::WindowOpened {
                state_rev: self.state_rev,
                window_id,
                app_id,
                title,
            });
        }

        // Check popup commits and mark parent window dirty for rendering
        self.popups.commit(surface);
        if let Some(popup) = self.popups.find_popup(surface) {
            if let Ok(root_surface) = find_popup_root_surface(&popup) {
                for managed in self.windows.values_mut() {
                    if managed
                        .window
                        .toplevel()
                        .map(|t| t.wl_surface() == &root_surface)
                        .unwrap_or(false)
                    {
                        managed.needs_render = true;
                        let r = wayagent_proto::Rect {
                            x: 0,
                            y: 0,
                            width: managed.width,
                            height: managed.height,
                        };
                        if managed.record_damage(r, now) {
                            any_meaningful = true;
                        }
                        break;
                    }
                }
            }
        }

        if has_callbacks {
            self.pending_frame_callbacks += 1;
            self.arm_frame_pacer();
        }

        if any_meaningful {
            self.schedule_settle_check();
        }
    }
}

impl BufferHandler for WayAgentState {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl ShmHandler for WayAgentState {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl XdgShellHandler for WayAgentState {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let wl_surface = surface.wl_surface().clone();
        let pid = wl_surface
            .client()
            .and_then(|c| c.get_credentials(&self.display_handle).ok())
            .map(|c| c.pid as u32)
            .unwrap_or(0);

        let (title, app_id, parent) = with_states(&wl_surface, |states| {
            if let Some(data) = states.data_map.get::<XdgToplevelSurfaceData>() {
                let d = data.lock().unwrap();
                (
                    d.title.clone().unwrap_or_default(),
                    d.app_id.clone().unwrap_or_default(),
                    d.parent.clone(),
                )
            } else {
                (String::new(), String::new(), None)
            }
        });

        let parent_window_id = parent.and_then(|p| {
            self.windows
                .values()
                .find(|w| w.window.toplevel().map(|t| t.wl_surface() == &p).unwrap_or(false))
                .map(|w| w.window_id.clone())
        });
        let is_popup = parent_window_id.is_some();

        surface.with_pending_state(|s| {
            s.size = Some((DEFAULT_OUTPUT_WIDTH, DEFAULT_OUTPUT_HEIGHT).into());
            s.states.set(xdg_toplevel::State::Activated);
            // Fills its canvas: no shadow, so every toolkit reports the same coordinates.
            s.states.set(xdg_toplevel::State::Maximized);
        });
        surface.send_configure();

        let window = Window::new_wayland_window(surface);
        if let Err(e) =
            self.allocate_virtual_window(window, pid, app_id, title, is_popup, parent_window_id)
        {
            warn!(error = %e, "failed to allocate virtual window for toplevel");
        }
    }

    fn title_changed(&mut self, surface: ToplevelSurface) {
        self.sync_metadata(&surface);
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        let wl_surface = surface.wl_surface();
        let found = self
            .windows
            .iter()
            .find(|(_, w)| {
                w.window
                    .toplevel()
                    .map(|t| t.wl_surface() == wl_surface)
                    .unwrap_or(false)
            })
            .map(|(k, w)| (k.clone(), w.is_popup));

        if let Some((wid, is_popup)) = found {
            if let Some(managed) = self.windows.remove(&wid) {
                self.space.unmap_elem(&managed.window);
                self.space.unmap_output(&managed.output);
                self.display_handle.remove_global::<Self>(managed.output_global);
                let rev = self.bump_rev();
                if is_popup {
                    let _ = self.event_tx.send(ServerEvent::PopupClosed {
                        state_rev: rev,
                        window_id: wid.clone(),
                    });
                } else {
                    let _ = self.event_tx.send(ServerEvent::WindowClosed {
                        state_rev: rev,
                        window_id: wid.clone(),
                    });
                }
                info!(window_id = %wid, state_rev = rev, "unmapped virtual window");
                // Back to the newest remaining window, as on any desktop.
                let next = self.windows.values().max_by_key(|w| w.index);
                if let Some(next) = next.map(|w| w.window_id.clone()) {
                    self.focus_window(&next);
                }
            }
        }
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        self.place_popup(&surface, positioner);
        if let Err(e) = self.popups.track_popup(PopupKind::Xdg(surface.clone())) {
            warn!(error = %e, "failed to track popup");
        }
        let _ = surface.send_configure();
        // Only a grab changes what input does (see `grab`). A tooltip must not
        // invalidate the agent's view of the window.
        let rev = self.state_rev;
        self.popup_seq += 1;
        let popup_id = format!("popup-{}", self.popup_seq);
        self.popup_ids
            .insert(surface.wl_surface().id(), popup_id.clone());
        let parent_wid = find_popup_root_surface(&PopupKind::Xdg(surface.clone()))
            .ok()
            .and_then(|p| {
                self.windows
                    .values()
                    .find(|w| w.window.toplevel().map(|t| t.wl_surface() == &p).unwrap_or(false))
                    .map(|w| w.window_id.clone())
            })
            .unwrap_or_default();
        let _ = self.event_tx.send(ServerEvent::PopupOpened {
            state_rev: rev,
            window_id: popup_id,
            parent_window_id: parent_wid,
        });
    }

    fn popup_destroyed(&mut self, surface: PopupSurface) {
        for managed in self.windows.values_mut() {
            managed.needs_render = true;
        }
        let id = surface.wl_surface().id();
        let rev = if self.grabbing_popups.remove(&id) { self.bump_rev() } else { self.state_rev };
        let popup_id = self
            .popup_ids
            .remove(&id)
            .unwrap_or_else(|| format!("popup-{rev}"));
        let _ = self.event_tx.send(ServerEvent::PopupClosed {
            state_rev: rev,
            window_id: popup_id,
        });
    }

    fn grab(&mut self, surface: PopupSurface, _seat: WlSeat, serial: Serial) {
        if self.grabbing_popups.insert(surface.wl_surface().id()) {
            self.bump_rev();
        }
        let popup = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&popup) else {
            return;
        };
        let seat = self.seat.clone();
        let mut grab = match self.popups.grab_popup(root.clone(), popup, &seat, serial) {
            Ok(grab) => grab,
            Err(e) => {
                warn!(error = %e, "popup grab refused");
                return;
            }
        };
        let previous = grab.previous_serial().unwrap_or(serial);
        let keyboard = seat.get_keyboard();
        let pointer = seat.get_pointer();
        let held_elsewhere = keyboard
            .as_ref()
            .is_some_and(|k| k.is_grabbed() && !k.has_grab(serial) && !k.has_grab(previous))
            || pointer
                .as_ref()
                .is_some_and(|p| p.is_grabbed() && !p.has_grab(serial) && !p.has_grab(previous));
        if held_elsewhere {
            grab.ungrab(PopupUngrabStrategy::All);
            return;
        }
        if let Some(keyboard) = keyboard {
            keyboard.set_focus(self, grab.current_grab(), serial);
            keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        }
        if let Some(pointer) = pointer {
            pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        }
        self.popup_grab = Some((root, grab));
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        self.place_popup(&surface, positioner);
        surface.send_repositioned(token);
    }

    fn parent_changed(&mut self, surface: ToplevelSurface) {
        let wl_surface = surface.wl_surface();
        let parent = with_states(wl_surface, |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .and_then(|d| d.lock().unwrap().parent.clone())
        });
        let parent_wid = parent.and_then(|p| {
            self.windows
                .values()
                .find(|w| w.window.toplevel().map(|t| t.wl_surface() == &p).unwrap_or(false))
                .map(|w| w.window_id.clone())
        });
        if let Some(pwid) = parent_wid {
            if let Some(managed) = self.windows.values_mut().find(|w| {
                w.window
                    .toplevel()
                    .map(|t| t.wl_surface() == wl_surface)
                    .unwrap_or(false)
            }) {
                managed.is_popup = true;
                managed.parent_window_id = Some(pwid.clone());
                let wid = managed.window_id.clone();
                let rev = self.bump_rev();
                let _ = self.event_tx.send(ServerEvent::PopupOpened {
                    state_rev: rev,
                    window_id: wid,
                    parent_window_id: pwid,
                });
            }
        }
    }
}

impl WayAgentState {
    /// During a takeover the clipboard may hold a secret the human copied, so only
    /// the application they are using may see it.
    fn may_use_clipboard(&self, client: &Client) -> bool {
        match self.control_mode {
            ControlMode::AgentControl => true,
            ControlMode::HumanTakeover { locked_pid, .. } => client
                .get_credentials(&self.display_handle)
                .is_ok_and(|c| c.pid as u32 == locked_pid),
        }
    }

    /// Give a window the keyboard as soon as it opens. Some applications drop the first
    /// key when it arrives together with the focus.
    fn focus_window(&mut self, window_id: &str) {
        if !matches!(self.control_mode, ControlMode::AgentControl) || self.popup_grab.is_some() {
            return;
        }
        let surface = self
            .windows
            .get(window_id)
            .and_then(|w| Some(w.window.toplevel()?.wl_surface().clone()));
        if let (Some(surface), Some(keyboard)) = (surface, self.seat.get_keyboard()) {
            let serial = self.next_serial();
            keyboard.set_focus(self, Some(surface), serial);
        }
    }

    /// Take over a changed title or app id. Applications may not redraw afterwards, so this
    /// cannot wait for the next commit.
    fn sync_metadata(&mut self, surface: &ToplevelSurface) {
        let (title, app_id) = with_states(surface.wl_surface(), |states| {
            let data = states.data_map.get::<XdgToplevelSurfaceData>();
            data.map(|d| d.lock().unwrap())
                .map(|d| (d.title.clone(), d.app_id.clone()))
                .unwrap_or_default()
        });
        let window = self
            .windows
            .values_mut()
            .find(|w| w.window.toplevel() == Some(surface) && !w.open_event_pending);
        let Some(window) = window else { return };
        let mut changed = false;
        for (current, new) in [(&mut window.title, title), (&mut window.app_id, app_id)] {
            if let Some(new) = new.filter(|new| new != current) {
                *current = new;
                changed = true;
            }
        }
        if changed {
            self.bump_rev();
        }
    }

    /// Position a popup, flipping or sliding it (as its positioner allows) to stay on the canvas.
    fn place_popup(&self, surface: &PopupSurface, positioner: PositionerState) {
        let popup = PopupKind::Xdg(surface.clone());
        let managed = find_popup_root_surface(&popup).ok().and_then(|root| {
            self.windows
                .values()
                .find(|w| w.window.toplevel().is_some_and(|t| t.wl_surface() == &root))
        });
        let geometry = match managed {
            Some(w) => {
                let mut canvas = Rectangle::from_size((w.width, w.height).into());
                canvas.loc -= get_popup_toplevel_coords(&popup);
                positioner.get_unconstrained_geometry(canvas)
            }
            None => positioner.get_geometry(),
        };
        surface.with_pending_state(|s| {
            s.geometry = geometry;
            s.positioner = positioner;
        });
    }
}

impl SeatHandler for WayAgentState {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&Self::KeyboardFocus>) {
        // Clients are only offered the clipboard while they hold data-device focus.
        let client = focused
            .and_then(|surface| surface.client())
            .filter(|client| self.may_use_clipboard(client));
        set_data_device_focus(&self.display_handle, seat, client);
    }
    fn cursor_image(
        &mut self,
        _seat: &Seat<Self>,
        _image: smithay::input::pointer::CursorImageStatus,
    ) {
    }
}

impl SelectionHandler for WayAgentState {
    type SelectionUserData = ();

    fn send_selection(
        &mut self,
        _ty: SelectionTarget,
        _mime_type: String,
        fd: std::os::unix::io::OwnedFd,
        _seat: Seat<Self>,
        _user_data: &Self::SelectionUserData,
    ) {
        if let Some(text) = self
            .pending_paste_text
            .as_deref()
            .or(self.clipboard_text.as_deref())
        {
            let mut file = std::fs::File::from(fd);
            let text = text.to_string();
            // A slow reader must not block the compositor once the pipe is full.
            std::thread::spawn(move || {
                use std::io::Write;
                let _ = file.write_all(text.as_bytes());
            });
            self.paste_delivered = true;
        }
    }
}

impl ClientDndGrabHandler for WayAgentState {}
impl ServerDndGrabHandler for WayAgentState {}

impl DataDeviceHandler for WayAgentState {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

impl OutputHandler for WayAgentState {}

delegate_compositor!(WayAgentState);
delegate_shm!(WayAgentState);
delegate_xdg_shell!(WayAgentState);
delegate_seat!(WayAgentState);
delegate_data_device!(WayAgentState);
delegate_output!(WayAgentState);
