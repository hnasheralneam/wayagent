# Dogfood Session Notes — 2026-12-17

Hands-on testing of the full stack (`wayagentd` + fixtures + Inkscape 1.4.4 + GTK3/GTK4 apps + CLI + MCP stdio) on a **Fedora 45** host (GTK 4.24.2, at-spi2-core 2.x, systemd user session in `degraded` state). Test artifacts under `/tmp/wa-out/`.

## What worked well

- **Build**: `cargo build --workspace` clean; fixture builds fine.
- **Semantic-first loop**: `launch` → `state --bboxes` → `act` with `click_ref`/`type_text` → `wait(portal_request)` → `portal-respond` — end-to-end save round-trips were byte-exact, including 13-char ASCII (`aZ9!@#$%^&*()`) and 28-char Unicode (`héllo ünïcode — 🎉 round-trip`) via the clipboard path.
- **`replace: true`**: correct (no append); short strings resolve via AT-SPI SetText so they're keyboard-layout-independent.
- **`ERR_STALE_STATE`**: aborts *before* injection, and mid-batch staleness (modal closing during a batch) aborts the remainder correctly.
- **`ERR_REF_NOT_FOUND` / `ERR_WINDOW_NOT_FOUND`**: clean errors.
- **Portal**: `SaveFile` intercept, `OpenURI`, suggested filename, and already-pending `wait(portal_request)` all behaved as documented.
- **Takeover/privacy curtain**: one-time token URL serves the HTML5 viewer (3.6 KB), `GetState`/`snapshot` → `ERR_PRIVACY_CURTAIN`, `act` → `ERR_HUMAN_CONTROL_ACTIVE`, locked window hidden from window list, cancel releases and bumps `state_rev`.
- **Snapshots**: `full` renders pixel-exactly vs. what GTK drew; `grid` overlay is legible (cells, A1–T12 labels, correct 64 px geometry).
- **Idle cost**: `wayagentd` measured **0.0% CPU over 5 s idle** — the on-demand pacer claim holds.
- **MCP adapter (stdio)**: `initialize` / `tools/list` (7 tools) / `tools/call` all conform.
- **Rendering**: Inkscape's full editor UI, splash artwork, gradients, and CSD all composited correctly through Pixman.

## Bugs found

### B1 — AT-SPI registry never starts → all a11y trees empty (CRITICAL) — **FIXED**
`wayagent-launcher` spawns `dbus-daemon` + `at-spi-bus-launcher` but relies on D-Bus *systemd activation* for `org.a11y.atspi.Registry`. Where the user's systemd session isn't functional (containers, minimal installs, `degraded` state) every app logs:

```text
Gtk-CRITICAL **: Unable to register the application:
GDBus.Error:org.freedesktop.DBus.Error.NameHasNoOwner:
Could not activate remote peer 'org.a11y.atspi.Registry': unit failed
```

and the compositor reports `a11y_node_count: 0` forever — the flagship semantic-first path silently degrades to vision-only. This is exactly what fails the repo's own `phase3_a11y_and_portal` and `phase5_mcp_e2e` tests on this machine.

**Fix**: spawn `/usr/libexec/at-spi2-registryd` (and distro path variants) ourselves on the private session bus right after `org.a11y.Bus.GetAddress` succeeds, kill it via PDEATHSIG/`shutdown()` (`crates/wayagent-launcher/src/session.rs`). After the patch the whole workspace test suite is green and a fresh daemon populates the tree with no manual steps.

### B2 — `portal-respond --cancel` SIGSEGVs GTK 4.24 apps (CRITICAL) — **FIXED**
Cancel emitted `Response(1, {})`. GTK's portal code does:

```c
g_variant_lookup (response_data, "uris", "^a&s", &uris);   // uris stays NULL
for (i = 0; uris[i]; i++) ...                              // NULL deref → SIGSEGV
```

Verified with two coredumps (`response_cb` in `libgtk-4`) and a `dbus-monitor` capture showing the empty dict on the wire. Real `xdg-desktop-portal` always includes `uris` (empty) in results; xdp also tolerates it in the accept path.

**Fix**: include `"uris": []` in the cancel response (`crates/wayagent-portal/src/lib.rs`). Cancel now surfaces as `Cancelled: Dismissed by user` in the fixture and the app stays alive.
Related nit: `portal-respond` doesn't create parent dirs for the chosen path, so writes to a non-existent directory fail inside the *app* ("WriteError: No such file or directory") with no hint from wayagent.

### B3 — Keyboard shortcuts land on the wrong accelerator (HIGH, unfixed)
`wayagentd` adds the seat keyboard with an **empty xkb config**, so smithay's fallback keymap — *Programmer Dvorak* — is what clients receive ("Loaded Keymap name=English (programmer Dvorak)" in the log). But `find_evdev_for_keysym` (crates/wayagent-compositor/src/input.rs) resolves keysyms→keycodes against a parallel **hardcoded US-QWERTY** keymap. Result: `press_key` of any letter is decoded by clients under Dvorak and arrives as a *different accelerator*:

- Inkscape `Ctrl+S`/`Ctrl+N`/`Ctrl+Shift+S`: silently no-ops (tested repeatedly; plain `Shift+`'` works because that key is position-stable across both layouts).
- Only letters are affected: `Return`/`Tab`/`Escape`/function keys behave, and `type_text` hides the issue because ref-targeted text goes through AT-SPI SetText and >16-char/non-ASCII through clipboard.

**Suggested fix**: give the seat an explicit `us` layout (and a CLI option), and/or resolve keysyms against the *seat's* keymap (`keymap_get_keycode`) instead of a second compiled map. Until then, GUI tasks must avoid `press_key` with letter modifiers — which breaks most real-world app workflows (menus are the fallback only if B4/B5 are also worked around).

### B4 — GTK3 apps: menu popups vanish; menu bar pruned from tree (HIGH, unfixed)
- Clicking Inkscape's File menu bumped `state_rev` (grab) but the `xdg_popup` surface was **never composited anywhere** — screenshot shows no menu. Consequence: menus are unreachable in GTK3 apps, and the menu-bar accessible (`menu` children with labels) is absent from the crawled tree (404 nodes, zero `menu "File"` entries; only toolbar widgets). If popups aren't meant to get their own canvas, they at least need to render into the parent's.
- `impl_GetActions: assertion 'ATK_IS_ACTION (user_data)' failed` CRITICAL spam from atk-bridge on every GTK3 crawl (harmless but floods `wayagentd.log`, hundreds of lines per second during some act batches).
- 377/404 Inkscape nodes reported `bbox=-2147483648,...` (INT32_MIN sentinel from failed ATK component extents). Pruning logic appears to drop these — likely *why* the menu bar disappears.

### B5 — Trees are per-app, not per-window; refs shared across windows (MEDIUM, unfixed)
Every window's `compact_text` contains **all** the app's top-level frames (fixture with 2 windows: both report the same merged 25-node tree; w3's modal tree re-listed all of w2). Consequences observed:
- `desktop_act(window_id=w2, click_ref=r5)` can operate a *different window's* widget when the app has several (refs are assigned per crawl across the merged tree).
- Modal popup `w3`'s `app_id` reported as `gtk4-fixture` while the main window reports `org.wayagent.Fixture` — `window_opened{app_id}` filters can miss popups.
- This likely caused a self-inflicted "window vanishes" scare: a stale ref landed as a click on the other window's `Close` button, and GApplication quit when the last window died — i.e., wrong-window actions are possible with no warning.

### B6 — `state_rev` blind to non-structural changes (MEDIUM, by design but under-documented)
Tab/page switches (GtkNotebook `selected` moved, labels, `value_len`), and even closing a modal window via semantic click returned the *same* `new_rev` as before the change, while a subsequent poll shows updated text. An agent that caches trees by `state_rev` can keep operating on a stale page. ARCHITECTURE says "structural hashing" — worth stating explicitly that selection/value/visibility attributes are excluded, and/or including the visible-child page id in the hash.

### B7 — Misc small ones
- Grid overlay: row 1's `A1` cell label is missing (rows 2+ have `A2…A12`).
- `ctl launch app --flag` is eaten by clap — need `ctl launch app -- --flag`; `desktop_launch(["app","--flag"])` via MCP is fine.
- `ctl launch /bin/false` reports `app_launched` with a pid; nothing distinguishes "spawned" from "still running" until a window timeout.
- `wait {condition:"settled"}` on a quiescent window returns `matched:false` (surprising — an already-settled window arguably should match immediately).
- A global `desktop_act`'s seat detachment during takeover applies compositor-wide: locking w1 for the human also blocks `act` on unrelated w2 (docs describe it as a per-surface curtain).
- README says "Ubuntu/Debian"; this Fedora box worked — deps list could note the Fedora equivalents.

## Repro highlights

```bash
cargo build --workspace && (cd tests/fixtures/gtk4-fixture && cargo build)
wayagentd --runtime-dir /tmp/rt --wayland-display wayagent-0 &
WAYAGENT_SOCKET=/tmp/rt/wayagent.sock wayagent ctl launch $PWD/tests/fixtures/gtk4-fixture/target/debug/gtk4-fixture
WAYAGENT_SOCKET=/tmp/rt/wayagent.sock wayagent ctl state --bboxes     # B1: node_count 0 pre-patch
# save + cancel:
wayagent ctl act w1 <rev> '[{"op":"click_ref","ref_id":"r5"}]'
wayagent ctl wait '{"condition":"portal_request"}'
wayagent ctl portal-respond <id> --cancel                              # B2: app SIGSEGVs pre-patch
# keyboard:
wayagent ctl act <inkscape-win> <rev> '[{"op":"press_key","keysym":"s","modifiers":["ctrl"]}]'  # B3: no-op
```

## MCP session re-run — 2026-12-19

Started a clean daemon (`/tmp/opencode/wayagent-rt`, registryd now auto-spawned) and drove a basic task **entirely through MCP stdio** (`initialize` → `tools/list` → `desktop_launch` → `desktop_state` → `desktop_act` → `desktop_wait(portal_request)` → `desktop_portal_respond` → verify). Result: file written with exact content `basic-mcp-task-2026-12-19`, status label `Saved: /tmp/opencode/mcp-out/basic.txt`. Script: `/tmp/opencode/mcp_task.py`.

New finding while there:
- **B8 — `desktop_wait(window_opened)` misses already-open windows.** Only `PortalRequest` replays a pending event (`first_pending_event()`); the other conditions subscribe to fresh broadcasts (`crates/wayagent-compositor/src/ipc.rs` around line 855–917). A `window_opened` wait issued after the app mapped its window burns the full timeout (`matched:false` after exactly 4000 ms) even though `desktop_state` shows the window. The handbook's golden workflow uses `window_opened` right after launch, so fast apps reliably incur one wasted timeout. Fix idea: replay a short event ring buffer (as done for portals) or match against the current window list.
- Note: `settled` matched instantly on the idle fixture but never matched on the Inkscape window (possible continuous damage from its animated splash); worth a follow-up.

## B8/B9 fix — 2026-12-19/20

`desktop_wait` missed events that fired before the wait started, and the
`window_opened` event itself carried empty `app_id`/`title` (so app_id-filtered
waits could never match, even for live events).

Fixes in `crates/wayagent-compositor`:
- New `events.rs`: `EventBus` = broadcast sender + bounded (512) replay history.
  `ipc.rs` wait handler subscribes first, then scans history newest-first
  (`event_matches` shared by replay and live paths). `PortalRequest` keeps its
  pending-queue semantics and is excluded from generic replay.
- `state.rs`/`handlers.rs`: toplevel `WindowOpened` is deferred to the first
  commit (when `set_app_id`/`set_title` have arrived) and re-announced if a
  later metadata update fills in a previously empty app_id.
- New regression test `tests/wait_replay.rs`: replays an already-open window
  instantly with populated app_id/title, and verifies portal waits still block
  with no pending request. Plus `events.rs` unit tests.

Verification:
- `cargo test -p wayagent-compositor --test wait_replay` → ok (0.92s).
- Full workspace suite → 27 targets ok, 0 failures (one `phase5` blip under
  parallel load was flaky; 10/11 isolated reruns + clean full rerun passed).
- Live MCP: basic task still DONE; `window_opened` waits now return in ~0.00s
  (were full timeouts), `tree_changed{since_rev}` replays instantly too.

## Patches in the working tree (uncommitted)

1. `crates/wayagent-launcher/src/session.rs` — spawn `at-spi2-registryd` on the private bus (+ lifecycle wiring). Fixes B1; makes `cargo test --workspace` fully green on this host.
2. `crates/wayagent-portal/src/lib.rs` — include empty `uris` in cancel responses. Fixes B2.

## Review findings — 2026-12-21

Fixed, each with a regression test in `crates/wayagent-compositor/tests/review_regressions.rs` unless noted:

- Batches rechecked `state_rev` only before synthetic input, so accessibility actions ran behind a modal.
- Popups were drawn twice and never received pointer input; the first click after one closed was swallowed.
- Clipboard typing never worked: focused clients were not given data-device focus.
- `click_ref` ran the first listed action whatever it was (`clipboard.copy` on GTK4 labels).
- `desktop_state` hung on LibreOffice Calc (2^31 cells). Checked by hand, plus a unit test for the node cap.
- `tree_changed` never fired without another poller; `window_opened` matched closed windows.
- The "flaky" `phase5` test read the saved file before its content was written.
