# WayAgent Handbook for AI Agents

This page is written **specifically for LLM agents** interacting with Linux desktop applications via the **`wayagent` MCP server** (`wayagent-mcp`).

`wayagent` is **not** a screenshot-and-click VNC desktop. Every window lives on its own non-overlapping virtual canvas (`1280x720`), exposes a pruned AT-SPI2 semantic tree, enforces optimistic concurrency via `state_rev`, and intercepts OS file dialogs over D-Bus.

---

## 1. The 7 MCP Tools at a Glance

| Tool | Purpose | Vision Tokens |
| --- | --- | :---: |
| `desktop_launch(cmd, env?)` | Spawn an application inside the isolated Wayland + D-Bus + AT-SPI2 session. | 0 |
| `desktop_state(window_id?, include_bboxes?)` | Get current `state_rev`, open windows (`w1`, `w2`, ...), and token-compact AT-SPI2 trees with ref handles (`r1`, `r2`, ...). | 0 |
| `desktop_act(window_id, expected_rev, actions[], wait_settle_ms?, return_dirty_crop?)` | Execute a multi-step action macro atomically against `expected_rev`. | 0 (unless `return_dirty_crop: true`) |
| `desktop_wait(condition, timeout_ms)` | Block cleanly until `portal_request`, `settled`, `window_opened`, `tree_changed`, or `human_takeover_completed`. | 0 |
| `desktop_portal_respond(request_id, paths[] \| cancel)` | Satisfy an intercepted File Open/Save or OpenURI dialog directly without any file-picker UI. | 0 |
| `desktop_snapshot(window_id, mode)` | Visual fallback (`"dirty"`, `"full"`, or `"grid"` with 64 px `A1`–`T11` Set-of-Mark overlay). Use **only** when the semantic tree is insufficient. | High |
| `desktop_request_human(window_id, reason, timeout_s)` | Activate the credential-blind privacy curtain and return a one-time takeover URL for MFA/login/CAPTCHA. | 0 |

---

## 2. The Golden Workflow

Follow this exact loop for 95% of desktop tasks:

```text
1. desktop_launch(["/path/to/app", ...])
2. desktop_state({ include_bboxes: true })        -> read state_rev, window_id ("w1"), and ref_ids ("r2", "r5")
3. desktop_act({ window_id: "w1", expected_rev: 2, actions: [...], wait_settle_ms: 200 })
4. If you clicked Save/Open/Export:
     desktop_wait({ condition: { condition: "portal_request" }, timeout_ms: 5000 })
     desktop_portal_respond({ request_id: "...", paths: ["/tmp/output.txt"] })
5. Verify outcome via desktop_state (or return DONE).
```

**No portal request in step 4?** If it returns `matched: false` (it returns early, with the dialog as a `window_opened` event, when the app shows its own), the app draws its own dialog (Mousepad, LibreOffice): call `desktop_state`, find the new window (often containing a `file_chooser`), set its name field to the absolute path with `replace: true` and click its Save/Open button.

---

## 3. Exact `desktop_act` Action Schemas

Every element in `actions[]` uses `"op"` as its discriminator:

### Click a Semantic Element (Preferred)
```json
{ "op": "click_ref", "ref_id": "r5", "button": "left" }
```
Executes AT-SPI2 `DoAction` (`click`/`activate`/`press`) directly. Elements without such an action (list items, text fields) are clicked at their current on-screen center, after scrolling them into view if they are on a longer page. `"button": "right"` opens context menus.

An option of a closed dropdown opens the list first. If that changes the window you get `ERR_STALE_STATE` or `ERR_INVALID_ACTION`: read the state again and click the option in the open list.

### Type or Replace Text
```json
{ "op": "type_text", "ref_id": "r2", "text": "WayAgent-Bench-42", "replace": true, "submit": false }
```
- **Always set `"replace": true`** when replacing pre-filled input text. With `"replace": false`, text is appended to the existing value.
- Without `ref_id`, text goes to whatever has the focus, as key presses. Multi-line, non-ASCII or very long text (over 256 characters) is pasted instead. `ERR_TIMEOUT` means nothing accepted the paste: focus a text field first.

### Click Coordinates (Canvas / Fallback)
```json
{ "op": "click_pos", "x": 864, "y": 400, "button": "left" }
```

### Drag Pointer (Drawing / Sliders / Selection)
```json
{ "op": "drag", "x1": 200, "y1": 200, "x2": 600, "y2": 450, "button": "left" }
```

### Press Key or Shortcut
```json
{ "op": "press_key", "keysym": "s", "modifiers": ["ctrl"] }
```
The short form `{ "op": "press_key", "keysym": "ctrl+s" }` works too. Modifiers: `"ctrl"`, `"alt"`, `"shift"`, `"super"`. Common keysyms: `"Return"`, `"Tab"`, `"Escape"`, `"BackSpace"`, `"space"`.

### Scroll / Short Wait
```json
{ "op": "scroll", "x": 400, "y": 300, "dx": 0.0, "dy": 120.0 }
{ "op": "wait_ms", "ms": 250 }
```
`dx`/`dy` are roughly pixels: `600` is most of a screen, `120` one notch of a mouse wheel.

*(Note: `wait_ms` is capped at `10000` ms. For longer waits, use `desktop_wait`.)*

---

## 4. Exact `desktop_wait` Conditions

```json
{ "condition": { "condition": "portal_request" }, "timeout_ms": 5000 }
{ "condition": { "condition": "settled", "window_id": "w1" }, "timeout_ms": 3000 }
{ "condition": { "condition": "window_opened", "app_id": "org.wayagent.Fixture" }, "timeout_ms": 5000 }
{ "condition": { "condition": "tree_changed", "window_id": "w1", "since_rev": 2 }, "timeout_ms": 5000 }
{ "condition": { "condition": "human_takeover_completed", "session_id": "tk-..." }, "timeout_ms": 300000 }
```

The CLI accepts either the flat condition object or the MCP nested envelope:
```text
wayagent ctl wait '{"condition":"portal_request"}'
wayagent ctl wait '{"condition":{"condition":"portal_request"}}'
```
`desktop_wait` uses the nested envelope as its `condition` argument.

> **Good to know**: `desktop_wait(portal_request)` immediately returns any already-pending portal request even if the app triggered the file dialog *before* you called `desktop_wait`. You will not miss a portal request due to turn latency.

`tree_changed` watches the window itself, so there is no need to poll `desktop_state` meanwhile. Pass `since_rev` to also match a change that already happened. `window_opened` matches windows that are still open; `app_id` may be part of the app id or title, or the name of the program.

---

## 5. Handling Errors & Edge Cases

### Batch results
- Errors carry `executed_actions`: how many actions of the batch already ran. Do not repeat those blindly.
- On success, `current_rev` appears only if the desktop already moved past `new_rev`. Call `desktop_state` before acting again; do not just pass `current_rev` along.
- The revision is rechecked before each accessibility action, but an application can still open a window in the instant between the check and the action.

### `ERR_STALE_STATE`
- **What happened**: `state_rev` incremented between your last `desktop_state` and `desktop_act` (for example, an unexpected modal popup opened or a window resized). `wayagent` **aborted your batch before the next action**; `executed_actions` says how many had already run (0 if it was stale from the start).
- **What to do**:
  1. Call `desktop_state({ include_bboxes: true })`.
  2. Check `windows[]` — if a modal popup (`w2`, `is_popup: true`) appeared, interact with `window_id: "w2"` using the new `state_rev`.
  3. After dismissing the modal, call `desktop_state` again to get the updated `state_rev` for `w1`.

### Tabs & Multi-View UIs
- When switching tabs (e.g., `GtkNotebook`), click the tab ref first, then call `desktop_state` again — newly revealed controls get fresh `ref_id`s and updated `bbox` coordinates.

### Web browsers
- To open an address, send one batch: `press_key ctrl+l`, `type_text` with the URL, `press_key Return`. Pages need a moment to load: `desktop_wait` for `tree_changed` or `settled`, then `desktop_state`.
- `[long page: only what is on screen is listed ...]` means there is more: `scroll` by `dy: 600` over the page and read the state again.
- Date fields: click the month and type the digits (`12252026`), or pick the day if a calendar opens.
- Drag-and-drop works with one `drag` between the centers of the two elements (`include_bboxes: true` gives positions).
- Prompts such as "Save password?" take the keyboard; `press_key Escape` closes them.

### File managers
Some icon views list no files. Switch to the list view (`press_key ctrl+2` in Thunar) or use `desktop_snapshot`.

### Field contents
- Text fields show up to 200 characters as `value="..."`. A longer field also has `value_len`. Password fields show only `value_len`; their contents are never read.

### Windows blocked by a dialog
- `desktop_state` lists every open window, even when you ask for one `window_id`. A window with `parent_window_id` is usually a dialog that blocks its parent: deal with it first, or input to the parent is ignored.

### `children_not_listed=N`
- The element has too many children to list, such as the cells of a spreadsheet, or is a submenu of a closed menu (open the menu to list it). Use the keyboard (type, `Tab`, `Return`, arrows) or a snapshot with `click_pos`.

### Pure Canvas / Zero-Accessibility Apps (`a11y_node_count < 3`)
- If `desktop_state` returns `< 3` nodes (OpenGL, Vulkan, games, raw `GtkDrawingArea`), call:
  ```json
  desktop_snapshot({ "window_id": "w1", "mode": "grid" })
  ```
- The returned PNG has a high-contrast **64 px coordinate grid** (`A`–`T` columns, `1`–`11` rows on `1280x720`).
- Cell center formula for `(col, row)`:
  - `x = (col_index * 64) + 32` (`A=0, B=1, ..., M=12, ...`)
  - `y = ((row - 1) * 64) + 32`
  - Example: cell `N7` → `x = 13 * 64 + 32 = 864`, `y = 6 * 64 + 32 = 416`.

### `ERR_PRIVACY_CURTAIN` / `ERR_HUMAN_CONTROL_ACTIVE`
- **What happened**: A human takeover session is active on that surface. The agent cannot read pixels, read AT-SPI2 trees, read clipboard, or inject input until the human releases control.
- **What to do**: Wait on `desktop_wait({ condition: { condition: "human_takeover_completed", session_id } })`. Once released, you receive the new `state_rev` and fresh post-login tree.

---

## 6. Anti-Patterns to Avoid

| Anti-Pattern | Why It Hurts | Do This Instead |
| --- | --- | --- |
| Calling `desktop_snapshot(mode="full")` on every turn | Wastes thousands of vision tokens and slows inference 2–5×. | Use `desktop_state` (100–300 text tokens). Only snapshot when semantic nodes are missing. |
| Calling `desktop_act` with old `expected_rev` after a modal opens | Guaranteed `ERR_STALE_STATE`. | Re-read `desktop_state` whenever windows open/close. |
| Typing into a pre-filled field without `replace: true` | Appends text to existing value (`initial-contentNewText`). | Pass `"replace": true` in `type_text`. |
| Trying to click through a visual GTK Save dialog | Apps that use the file portal open no dialog window; `wayagent-portal` intercepts it on D-Bus. | Call `desktop_wait(portal_request)` → `desktop_portal_respond`. |
| Driving Inkscape/GIMP GUI to generate a simple SVG/poster | Small/medium models burn 3–7× more tokens and often fail. | Generate the SVG/HTML directly unless the user specifically requires GUI editing. |
