# `wayagent` Architecture & Technical Reference

## 1. Process & Threading Model

`wayagentd` strictly separates Wayland compositor state from async I/O, D-Bus, image encoding, and HTTP/WebSocket serving:

- **Main Thread (`calloop` `EventLoop`)**: Owns Smithay's `Display<WayAgentState>`, `Space<Window>`, `Seat`, `PixmanRenderer`, virtual `Output`s, and `OutputDamageTracker`s. **Zero blocking I/O, D-Bus calls, or PNG/WebP encoding ever run on this thread.**
- **Worker Pool (`tokio`, 2 worker threads)**: Serves the Unix domain IPC socket (`$XDG_RUNTIME_DIR/wayagent.sock`, mode `0600`), runs `wayagent-a11y` (`zbus` + `atspi`), runs `wayagent-portal` (`org.freedesktop.portal.Desktop`), runs `wayagent-vision` encoding, and spawns `wayagent-takeover` (`axum` HTTP/WS) on demand.
- **Bridge**: Bounded `calloop::channel::Sender<CompositorCommand>` with `tokio::sync::oneshot::Sender` replies.

```mermaid
flowchart LR
    MCP["wayagent-mcp / wayagent ctl"] <-->|"u32-BE JSON + SCM_RIGHTS memfd"| IPC["tokio IPC Server"]
    IPC <-->|"CompositorCommand + oneshot"| SM["calloop: Smithay 0.7.0 + PixmanRenderer"]
    IPC <--> A11Y["wayagent-a11y (AT-SPI2)"]
    IPC <--> PORTAL["wayagent-portal (D-Bus)"]
    IPC <--> TK["wayagent-takeover (ephemeral axum WS)"]
    IPC --> VIS["wayagent-vision (PNG/WebP + tiny-skia grid)"]
    SM <-->|"WAYLAND_DISPLAY=wayagent-0"| APP["Target Linux Apps"]
    A11Y <-->|"AT_SPI_BUS_ADDRESS"| APP
    PORTAL <-->|"DBUS_SESSION_BUS_ADDRESS"| APP
```

---

## 2. Chrome-Free Virtual Canvas & 0% Idle CPU

- Every mapped `xdg_toplevel` gets a deterministic ID (`w1`, `w2`, ...) and its own `1280x720` (scale `1`, 96 DPI) virtual `Output` placed at `(index * 4096, 0)` — zero window overlap, zero titlebar/WM occlusion.
- **On-Demand Frame Pacer**: A `calloop::timer::Timer` runs at **30 Hz** (`33 ms`) *only* while `pending_frame_callbacks > 0`. Once drained, the timer drops (`0 Hz`).
- **Lazy Software Rasterization**: `PixmanRenderer` renders into each window's `pixman::Image<'static, 'static>` offscreen buffer on demand during `Snapshot`, `return_dirty_crop`, or active `HumanTakeover` streaming — keeping idle CPU at **`0.000%`** (verified over a 3-second idle window with a live GTK4 app).

---

## 3. Damage Tracking, Settle Detection & Optimistic Concurrency

- Per-surface rolling ring buffer of the last 10 `wl_surface.damage_buffer` bounding boxes suppresses cursor-blink and small spinner loops (`<= 20x28 px` repeating at identical coordinates within `1200 ms`).
- Meaningful commits update `last_meaningful_commit_at` and arm a one-shot settle check (`quiet_ms = 100 ms` default) emitting `ServerEvent::SurfaceSettled`.
- Global monotonic `state_rev: u64` increments on toplevel map/unmap, popup open/close, structural tree changes, and takeover transitions. Any `ExecuteBatch` with `expected_rev != state_rev` aborts and returns `ERR_STALE_STATE` with `current_rev`. The check runs on the compositor thread for synthetic input. AT-SPI2 actions go straight to the application, so it is repeated immediately before each one; a window opening between that check and the D-Bus call is not caught.

- **Bounded crawls**: accessibility nodes are fetched breadth-first, 16 at a time, with a 2 s limit per node, 8 s overall, and caps on depth, nodes and children per node. While a `tree_changed` wait is active the window is re-crawled after commits, at most about half the time; without waiters nothing is crawled.
- **Coordinates**: toplevels are configured as maximized, so they draw no shadow and AT-SPI2 boxes, snapshot pixels and clicks share one coordinate space.

---

## 4. Wire Protocol & `SCM_RIGHTS` `memfd` Image Transfer

- **Framing**: `[u32 big-endian length][UTF-8 JSON payload]` (max 16 MiB) over `$XDG_RUNTIME_DIR/wayagent.sock` (`0600`).
- **Binary Images**: Encoded PNG/WebP frames are written into a sealed Linux `memfd` (`MFD_CLOEXEC | MFD_ALLOW_SEALING`, sealed with `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL`) and passed via `sendmsg` `SCM_RIGHTS` ancillary data alongside the 4-byte frame header, avoiding JSON base64 overhead on local IPC.

---

## 5. Session Isolation & Privacy Curtain Security

- **`wayagent-launcher`** creates a `0700` `XDG_RUNTIME_DIR`, spawns a private `dbus-daemon` and `at-spi-bus-launcher`, sets `org.a11y.Status.IsEnabled = true`, injects `GTK_A11Y=atspi`, `GTK_USE_PORTAL=1`, `GDK_DEBUG=portals`, `GSK_RENDERER=cairo`, `QT_ACCESSIBILITY=1`, `GSETTINGS_BACKEND=memory`, disables GTK animations/cursor blink in `settings.ini`, and enforces zero-orphan teardown via `setpgid` + `PR_SET_PDEATHSIG(SIGTERM)`.
- **PID-Bound Privacy Curtain**: Wayland client peer credentials (`get_credentials().pid`) are correlated with AT-SPI2 bus senders via `org.freedesktop.DBus.GetConnectionUnixProcessID`. During `HumanTakeover`:
  1. Agent `ExecuteBatch` → `ERR_HUMAN_CONTROL_ACTIVE`.
  2. Agent `GetState` / `Snapshot` on the locked window → `ERR_PRIVACY_CURTAIN`.
  3. AT-SPI2 crawls and events for the locked PID are dropped immediately (never buffered).
  4. An ephemeral `axum` WS server binds to `127.0.0.1:0` (or `--takeover-bind`; non-loopback needs `--allow-remote-takeover`) with a 256-bit constant-time-verified one-time token and single-client lock.
  5. Only the taken-over application is offered the clipboard.
  6. On release/cancel/timeout: the WS server shuts down immediately, transient clipboard contents are cleared (`clear_data_device_selection`), `state_rev` increments, and `HumanTakeoverCompleted` is broadcast.
