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

/// How long an application may take to fetch pasted text.
/// How much text goes out as key presses in one step.
pub const MAX_KEYED_CHARS: usize = 16;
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
            inject_drag(
                state,
                &window,
                *x1 as f64,
                *y1 as f64,
                *x2 as f64,
                *y2 as f64,
                *button,
            );
            Ok(())
        }
        Action::ClickRef { .. } => {
            // Semantic ClickRef is resolved in IPC layer via wayagent-a11y before reaching here,
            // or falls back to ClickPos when bbox is known.
            Err(WireError::new(
                ErrorCode::ErrInvalidAction,
                "ClickRef must be resolved via AT-SPI2 or mapped to ClickPos",
            ))
        }
        Action::TypeText {
            text,
            replace,
            submit,
            ..
        } => {
            if *replace {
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

fn inject_drag(
    state: &mut WayAgentState,
    window: &Window,
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
    button: MouseButton,
) {
    let Some(pointer) = state.seat.get_pointer() else {
        return;
    };
    let time = state.start_time.elapsed().as_millis() as u32;
    let code = match button {
        MouseButton::Left => BTN_LEFT,
        MouseButton::Right => BTN_RIGHT,
        MouseButton::Middle => BTN_MIDDLE,
    };

    // The surface under the button press keeps receiving motion, as with a real implicit grab.
    let focus = pointer_focus(window, (x1, y1));
    let s1 = state.next_serial();
    pointer.motion(
        state,
        focus.clone(),
        &MotionEvent {
            location: Point::from((x1, y1)),
            serial: s1,
            time,
        },
    );
    pointer.frame(state);

    let s2 = state.next_serial();
    pointer.button(
        state,
        &ButtonEvent {
            serial: s2,
            time: time + 2,
            button: code,
            state: ButtonState::Pressed,
        },
    );
    pointer.frame(state);

    // Intermediate motion steps for smooth vector drawing in Inkscape
    for step in 1..=8 {
        let t = (step as f64) / 8.0;
        let mx = x1 + (x2 - x1) * t;
        let my = y1 + (y2 - y1) * t;
        let sm = state.next_serial();
        pointer.motion(
            state,
            focus.clone(),
            &MotionEvent {
                location: Point::from((mx, my)),
                serial: sm,
                time: time + 2 + step * 4,
            },
        );
        pointer.frame(state);
    }

    let s3 = state.next_serial();
    pointer.button(
        state,
        &ButtonEvent {
            serial: s3,
            time: time + 40,
            button: code,
            state: ButtonState::Released,
        },
    );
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
    let time = state.start_time.elapsed().as_millis() as u32;
    let serial = state.next_serial();
    pointer.motion(
        state,
        pointer_focus(window, (x, y)),
        &MotionEvent {
            location: Point::from((x, y)),
            serial,
            time,
        },
    );
    let mut frame = AxisFrame::new(time + 1).source(AxisSource::Wheel);
    if dx.abs() > f64::EPSILON {
        frame = frame.value(Axis::Horizontal, dx);
    }
    if dy.abs() > f64::EPSILON {
        frame = frame.value(Axis::Vertical, dy);
    }
    pointer.axis(state, frame);
    pointer.frame(state);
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
