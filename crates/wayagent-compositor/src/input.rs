use std::time::Duration;

use smithay::backend::input::{Axis, AxisSource, ButtonState, KeyState};
use smithay::desktop::{PopupUngrabStrategy, Window, WindowSurfaceType};
use smithay::input::keyboard::FilterResult;
use smithay::input::pointer::{AxisFrame, ButtonEvent, MotionEvent};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point};
use smithay::wayland::selection::data_device::set_data_device_selection;
use wayagent_proto::{parse_key, Action, ErrorCode, Modifier, MouseButton, WireError};
use xkbcommon::xkb;

use crate::state::WayAgentState;

// Linux evdev button codes (from linux/input-event-codes.h)
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

// Linux evdev keycodes (XKB keycode = evdev + 8)
const KEY_LEFTSHIFT: u32 = 42;
const KEY_LEFTCTRL: u32 = 29;
const KEY_LEFTALT: u32 = 56;
const KEY_LEFTMETA: u32 = 125;
const KEY_A: u32 = 30;
const KEY_BACKSPACE: u32 = 14;
const KEY_V: u32 = 47;
const KEY_ENTER: u32 = 28;

const DRAG_STEP: Duration = Duration::from_millis(25);
/// The pointer arrives after this many steps and rests for the others before the release.
const DRAG_MOVES: u32 = 12;
const DRAG_STEPS: u32 = 18;
/// How long a drag takes, with a margin for the timer.
pub const DRAG_TIME: Duration = Duration::from_millis(25 * 18 + 100);

const PIXELS_PER_NOTCH: f64 = 120.0;
const MAX_NOTCHES: f64 = 200.0;
/// What a Wayland wheel reports for one notch.
const WHEEL_NOTCH_VALUE: f64 = 10.0;

/// How much text goes out as key presses in one step.
pub const MAX_KEYED_CHARS: usize = 16;
/// How long an application may take to fetch pasted text.
pub const PASTE_TIMEOUT_MS: u64 = 1000;

pub fn execute_action(
    state: &mut WayAgentState,
    window_id: &str,
    action: &Action,
) -> Result<(), WireError> {
    let (window, wl_surface, app_id, canvas) = {
        let Some(managed) = state.windows.get(window_id) else {
            return Err(WireError::new(
                ErrorCode::ErrWindowNotFound,
                format!("window {window_id} not found"),
            ));
        };
        let surf = managed
            .window
            .toplevel()
            .ok_or_else(|| WireError::new(ErrorCode::ErrInternal, "window has no toplevel"))?
            .wl_surface()
            .clone();
        (
            managed.window.clone(),
            surf,
            managed.app_id.clone(),
            (managed.width, managed.height),
        )
    };

    release_stale_popup_grab(state, &wl_surface);

    // Ensure keyboard focus is on target surface
    let serial = state.next_serial();
    if let Some(kbd) = state.seat.get_keyboard() {
        kbd.set_focus(state, Some(wl_surface.clone()), serial);
    }

    match action {
        Action::ClickPos { x, y, button } => {
            let (width, height) = canvas;
            if !(0..width).contains(x) || !(0..height).contains(y) {
                return Err(WireError::new(
                    ErrorCode::ErrInvalidAction,
                    format!("click at {x},{y} is outside the {width}x{height} window; scroll it into view first"),
                ));
            }
            inject_click(state, &window, *x as f64, *y as f64, *button);
            Ok(())
        }
        Action::Drag {
            x1,
            y1,
            x2,
            y2,
            button,
        } => {
            start_drag(
                state,
                window,
                window_id.to_string(),
                (*x1 as f64, *y1 as f64),
                (*x2 as f64, *y2 as f64),
                *button,
            );
            Ok(())
        }
        Action::ClickRef { .. } | Action::DoubleClick { .. } | Action::DragRef { .. } => {
            // Refs are resolved in IPC layer via wayagent-a11y before reaching here,
            // or falls back to ClickPos when bbox is known.
            Err(WireError::new(
                ErrorCode::ErrInvalidAction,
                "refs must be resolved to positions first",
            ))
        }
        Action::TypeText {
            text,
            replace,
            submit,
            ..
        } => {
            if *replace == Some(true) {
                send_evdev_key_tap(state, KEY_A, &[Modifier::Ctrl]);
                send_evdev_key_tap(state, KEY_BACKSPACE, &[]);
            }
            inject_text(state, &app_id, text);
            if *submit {
                send_evdev_key_tap(state, KEY_ENTER, &[]);
            }
            Ok(())
        }
        Action::PressKey { keysym, modifiers } => {
            let (name, extra) = parse_key(keysym);
            let mut chars = name.chars();
            let sym = match (chars.next(), chars.next()) {
                // "/" or "?" rather than "slash" or "question".
                (Some(ch), None) => xkb::Keysym::from_char(ch),
                _ => xkb::keysym_from_name(&name, xkb::KEYSYM_CASE_INSENSITIVE),
            };
            if sym == xkb::Keysym::NoSymbol {
                return Err(WireError::new(
                    ErrorCode::ErrInvalidAction,
                    format!("unknown keysym '{keysym}'"),
                ));
            }
            if let Some((evdev_code, needs_shift)) = find_evdev_for_keysym(sym) {
                let mut mods = modifiers.clone();
                for m in extra {
                    if !mods.contains(&m) {
                        mods.push(m);
                    }
                }
                if needs_shift && !mods.contains(&Modifier::Shift) {
                    mods.push(Modifier::Shift);
                }
                send_evdev_key_tap(state, evdev_code, &mods);
                Ok(())
            } else {
                Err(WireError::new(
                    ErrorCode::ErrInvalidAction,
                    format!("keysym '{keysym}' not mapped in current XKB keymap"),
                ))
            }
        }
        Action::Scroll { x, y, dx, dy } => {
            inject_scroll(state, &window, *x as f64, *y as f64, *dx, *dy);
            Ok(())
        }
        Action::WaitMs { ms } => {
            // WaitMs is handled asynchronously in the tokio IPC runner so we NEVER block calloop.
            let _ = ms;
            Ok(())
        }
    }
}

/// Topmost surface (popup, subsurface or toplevel) under a canvas point, with the
/// surface's origin in canvas coordinates. The canvas starts at the window geometry.
fn pointer_focus(window: &Window, at: (f64, f64)) -> Option<(WlSurface, Point<f64, Logical>)> {
    let geometry = window.geometry().loc.to_f64();
    let (surface, origin) = window
        .surface_under(Point::from(at) + geometry, WindowSurfaceType::ALL)
        .or_else(|| Some((window.toplevel()?.wl_surface().clone(), Point::default())))?;
    Some((surface, origin.to_f64() - geometry))
}

/// Drop a menu's input grab once it no longer applies: either the menu has closed
/// (Smithay would otherwise swallow the next pointer motion), or input is meant for
/// another window, whose keystrokes must not land in the menu's application.
fn release_stale_popup_grab(state: &mut WayAgentState, target: &WlSurface) {
    let stale = matches!(&state.popup_grab, Some((root, grab)) if root != target || grab.has_ended());
    if !stale {
        return;
    }
    let Some((_, mut grab)) = state.popup_grab.take() else {
        return;
    };
    if !grab.has_ended() {
        grab.ungrab(PopupUngrabStrategy::All);
    }
    if let Some(kbd) = state.seat.get_keyboard() {
        kbd.unset_grab(state);
    }
    if let Some(pointer) = state.seat.get_pointer() {
        let serial = state.next_serial();
        let time = state.start_time.elapsed().as_millis() as u32;
        pointer.unset_grab(state, serial, time);
    }
}

fn inject_click(
    state: &mut WayAgentState,
    window: &Window,
    x: f64,
    y: f64,
    button: MouseButton,
) {
    let Some(pointer) = state.seat.get_pointer() else {
        return;
    };
    let time = state.start_time.elapsed().as_millis() as u32;
    let serial_move = state.next_serial();
    let loc = Point::from((x, y));

    pointer.motion(
        state,
        pointer_focus(window, (x, y)),
        &MotionEvent {
            location: loc,
            serial: serial_move,
            time,
        },
    );
    pointer.frame(state);

    let code = match button {
        MouseButton::Left => BTN_LEFT,
        MouseButton::Right => BTN_RIGHT,
        MouseButton::Middle => BTN_MIDDLE,
    };

    let serial_down = state.next_serial();
    pointer.button(
        state,
        &ButtonEvent {
            serial: serial_down,
            time: time + 1,
            button: code,
            state: ButtonState::Pressed,
        },
    );
    pointer.frame(state);

    let serial_up = state.next_serial();
    pointer.button(
        state,
        &ButtonEvent {
            serial: serial_up,
            time: time + 5,
            button: code,
            state: ButtonState::Released,
        },
    );
    pointer.frame(state);
}

/// Press, move and release over a while: applications start a drag-and-drop only after they
/// have seen the pointer move, and accept the drop only after seeing where it is. A timer
/// does it, so that the button is released whatever becomes of the batch.
fn start_drag(
    state: &mut WayAgentState,
    window: Window,
    window_id: String,
    from: (f64, f64),
    to: (f64, f64),
    button: MouseButton,
) {
    let code = match button {
        MouseButton::Left => BTN_LEFT,
        MouseButton::Right => BTN_RIGHT,
        MouseButton::Middle => BTN_MIDDLE,
    };
    move_pointer(state, &window, from);
    pointer_button(state, code, ButtonState::Pressed);

    let mut step = 0;
    let timer = calloop::timer::Timer::from_duration(DRAG_STEP);
    let started = state.loop_handle.insert_source(timer, move |_, _, st| {
        step += 1;
        // A person who takes over must not find the button held down.
        let interrupted = st.is_window_privacy_locked(&window_id);
        if !interrupted && step < DRAG_STEPS {
            let t = f64::from(step.min(DRAG_MOVES)) / f64::from(DRAG_MOVES);
            let at = (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
            move_pointer(st, &window, at);
        } else {
            pointer_button(st, code, ButtonState::Released);
        }
        let _ = st.display_handle.flush_clients();
        st.arm_frame_pacer();
        st.schedule_settle_check();
        if !interrupted && step < DRAG_STEPS {
            calloop::timer::TimeoutAction::ToDuration(DRAG_STEP)
        } else {
            calloop::timer::TimeoutAction::Drop
        }
    });
    if started.is_err() {
        pointer_button(state, code, ButtonState::Released);
    }
}

/// While a button is held, Smithay keeps sending motion to the surface it was pressed on;
/// during drag-and-drop the surface under the pointer gets it.
fn move_pointer(state: &mut WayAgentState, window: &Window, at: (f64, f64)) {
    let Some(pointer) = state.seat.get_pointer() else {
        return;
    };
    let event = MotionEvent {
        location: Point::from(at),
        serial: state.next_serial(),
        time: state.start_time.elapsed().as_millis() as u32,
    };
    pointer.motion(state, pointer_focus(window, at), &event);
    pointer.frame(state);
}

fn pointer_button(state: &mut WayAgentState, button: u32, pressed: ButtonState) {
    let Some(pointer) = state.seat.get_pointer() else {
        return;
    };
    let event = ButtonEvent {
        serial: state.next_serial(),
        time: state.start_time.elapsed().as_millis() as u32,
        button,
        state: pressed,
    };
    pointer.button(state, &event);
    pointer.frame(state);
}

fn inject_scroll(
    state: &mut WayAgentState,
    window: &Window,
    x: f64,
    y: f64,
    dx: f64,
    dy: f64,
) {
    let Some(pointer) = state.seat.get_pointer() else {
        return;
    };
    move_pointer(state, window, (x, y));
    let time = state.start_time.elapsed().as_millis() as u32;
    // One frame per notch, like a real wheel: Firefox ignores a single large step. They share
    // a time stamp, or Firefox takes each for two.
    let (across, down) = (wheel_notches(dx), wheel_notches(dy));
    for notch in 0..across.abs().max(down.abs()) {
        let mut frame = AxisFrame::new(time + 1).source(AxisSource::Wheel);
        for (axis, notches) in [(Axis::Horizontal, across), (Axis::Vertical, down)] {
            if notch < notches.abs() {
                frame = frame
                    .value(axis, WHEEL_NOTCH_VALUE * f64::from(notches.signum()))
                    .v120(axis, 120 * notches.signum());
            }
        }
        pointer.axis(state, frame);
        pointer.frame(state);
    }
}

/// Applications scroll by 75 to 120 pixels per notch.
fn wheel_notches(pixels: f64) -> i32 {
    if pixels.abs() <= f64::EPSILON {
        return 0;
    }
    let notches = (pixels.abs() / PIXELS_PER_NOTCH).round().clamp(1.0, MAX_NOTCHES);
    (notches * pixels.signum()) as i32
}

pub fn types_via_clipboard(text: &str) -> bool {
    text.len() > MAX_KEYED_CHARS || text.contains('\n') || !text.is_ascii()
}

fn inject_text(state: &mut WayAgentState, app_id: &str, text: &str) {
    if types_via_clipboard(text) {
        inject_via_clipboard(state, app_id, text);
        return;
    }

    for ch in text.chars() {
        let sym = xkb::Keysym::from_char(ch);
        if let Some((evdev, shift)) = find_evdev_for_keysym(sym) {
            let mods = if shift { vec![Modifier::Shift] } else { vec![] };
            send_evdev_key_tap(state, evdev, &mods);
        } else {
            inject_via_clipboard(state, app_id, &ch.to_string());
        }
    }
}

/// Terminals paste with Ctrl+Shift+V. One that is missing here still works: text it does
/// not accept as a paste is typed key by key.
fn is_terminal(app_id: &str) -> bool {
    let id = app_id.to_ascii_lowercase();
    id.contains("term")
        || ["foot", "alacritty", "kitty", "konsole", "ghostty", "ptyxis", "tilix", "org.gnome.console"]
            .iter()
            .any(|name| id.contains(name))
}

/// Whether every character is on the keyboard, so the text can do without a paste.
pub fn can_type_by_key(text: &str) -> bool {
    text.chars().all(|ch| find_evdev_for_keysym(xkb::Keysym::from_char(ch)).is_some())
}

fn inject_via_clipboard(state: &mut WayAgentState, app_id: &str, text: &str) {
    // Serve the pasted payload from a dedicated transient buffer so we don't clobber
    // `clipboard_text` or race with the client's asynchronous `send_selection` request.
    state.pending_paste_text = Some(text.to_string());
    state.paste_delivered = false;
    if let Some(old_tok) = state.paste_clear_timer_token.take() {
        state.loop_handle.remove(old_tok);
    }
    let timer = calloop::timer::Timer::from_duration(std::time::Duration::from_millis(PASTE_TIMEOUT_MS));
    if let Ok(tok) = state.loop_handle.insert_source(timer, |_, _, st| {
        st.pending_paste_text = None;
        st.paste_clear_timer_token = None;
        calloop::timer::TimeoutAction::Drop
    }) {
        state.paste_clear_timer_token = Some(tok);
    }

    set_data_device_selection(
        &state.display_handle,
        &state.seat,
        vec![
            "text/plain;charset=utf-8".to_string(),
            "UTF8_STRING".to_string(),
            "text/plain".to_string(),
        ],
        (),
    );

    let mods = if is_terminal(app_id) {
        vec![Modifier::Ctrl, Modifier::Shift]
    } else {
        vec![Modifier::Ctrl]
    };
    send_evdev_key_tap(state, KEY_V, &mods);
    let _ = state.display_handle.flush_clients();
}

fn send_evdev_key_tap(state: &mut WayAgentState, evdev_code: u32, modifiers: &[Modifier]) {
    let Some(kbd) = state.seat.get_keyboard() else {
        return;
    };
    let time = state.start_time.elapsed().as_millis() as u32;

    for m in modifiers {
        let code = modifier_to_evdev(*m);
        let serial = state.next_serial();
        kbd.input::<(), _>(
            state,
            (code + 8).into(),
            KeyState::Pressed,
            serial,
            time,
            |_, _, _| FilterResult::Forward,
        );
    }

    let serial_down = state.next_serial();
    kbd.input::<(), _>(
        state,
        (evdev_code + 8).into(),
        KeyState::Pressed,
        serial_down,
        time + 1,
        |_, _, _| FilterResult::Forward,
    );

    let serial_up = state.next_serial();
    kbd.input::<(), _>(
        state,
        (evdev_code + 8).into(),
        KeyState::Released,
        serial_up,
        time + 2,
        |_, _, _| FilterResult::Forward,
    );

    for m in modifiers.iter().rev() {
        let code = modifier_to_evdev(*m);
        let serial = state.next_serial();
        kbd.input::<(), _>(
            state,
            (code + 8).into(),
            KeyState::Released,
            serial,
            time + 3,
            |_, _, _| FilterResult::Forward,
        );
    }
}

fn modifier_to_evdev(m: Modifier) -> u32 {
    match m {
        Modifier::Ctrl => KEY_LEFTCTRL,
        Modifier::Alt => KEY_LEFTALT,
        Modifier::Shift => KEY_LEFTSHIFT,
        Modifier::Super => KEY_LEFTMETA,
    }
}

/// Reverse-lookup a keysym in the standard XKB keymap to obtain `(evdev_code, needs_shift)`.
fn find_evdev_for_keysym(target: xkb::Keysym) -> Option<(u32, bool)> {
    thread_local! {
        static KEYMAP: Option<xkb::Keymap> = {
            let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
            xkb::Keymap::new_from_names(
                &ctx,
                "",
                "",
                "us",
                "",
                None,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            )
        };
    }

    KEYMAP.with(|km_opt| {
        let km = km_opt.as_ref()?;
        let min_kc = km.min_keycode().raw();
        let max_kc = km.max_keycode().raw().min(255);
        for level in [0u32, 1u32] {
            for kc in min_kc..=max_kc {
                let syms = km.key_get_syms_by_level(xkb::Keycode::new(kc), 0, level);
                if syms.contains(&target) && kc >= 8 {
                    return Some((kc - 8, level == 1));
                }
            }
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_distances_become_whole_notches() {
        let cases = [(0.0, 0), (5.0, 1), (-5.0, -1), (120.0, 1), (-600.0, -5), (1e9, 200)];
        for (pixels, notches) in cases {
            assert_eq!(wheel_notches(pixels), notches, "{pixels}");
        }
    }
}
