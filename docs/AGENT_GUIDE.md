# WayAgent Handbook for AI Agents

This page is written **specifically for LLM agents** interacting with Linux desktop applications via the **`wayagent` MCP server** (`wayagent-mcp`).

`wayagent` is **not** a screenshot-and-click VNC desktop. Every window lives on its own non-overlapping virtual canvas (`1280x720`), exposes a pruned AT-SPI2 semantic tree, enforces optimistic concurrency via `state_rev`, and intercepts OS file dialogs over D-Bus.

---

## 1. The 7 MCP Tools at a Glance

| Tool | Purpose | Vision Tokens |
| --- | --- | :---: |
| `desktop_launch(cmd, env?)` | Start an application, wait for its window (up to 15 s) and return its element tree. | 0 |
| `desktop_act(actions[], window_id?, expected_rev?, wait_settle_ms?, return_dirty_crop?)` | Do one or more things in a window and return what changed. | 0 (unless the tree has nothing to show, or `return_dirty_crop: true`: then a picture of the window) |
| `desktop_state(window_id?, include_bboxes?)` | All windows and full trees. Needed only when you lost track, or for positions. | 0 |
| `desktop_wait(condition, timeout_ms)` | Block cleanly until `portal_request`, `settled`, `window_opened`, `tree_changed`, or `human_takeover_completed`. | 0 |
| `desktop_portal_respond(request_id, paths[] \| cancel)` | Satisfy an intercepted File Open/Save or OpenURI dialog directly without any file-picker UI. | 0 |
| `desktop_snapshot(window_id, mode)` | Visual fallback (`"full"`, `"dirty"`, or `"grid"` with 64 px `A1`–`T11` labels for models that cannot tell pixel positions). Use **only** when the semantic tree is insufficient. | High |
| `desktop_request_human(window_id, reason, timeout_s)` | Activate the credential-blind privacy curtain and return a one-time takeover URL for MFA/login/CAPTCHA. | 0 |

---

## 2. The Golden Workflow

Follow this exact loop for 95% of desktop tasks:

```text
1. desktop_launch({ cmd: ["/path/to/app", ...] })     -> window "w1" with its tree: refs "r2", "r5", ...
2. desktop_act({ actions: [...] })                    -> changes: new or changed lines, new windows
3. Did the answer contain a portal_request (after Save/Open/Export)?
     desktop_portal_respond({ request_id: "...", paths: ["/tmp/output.txt"] })
4. The last answer already shows the outcome. Return DONE.
```

### Reading `changes`
```text
w1 "Settings" (new or changed lines)
    [r4] entry "Name" focused editable value="Ada Li"
gone: r9 r10
w2 "Save changes?" (whole tree)
[r1] frame "Save changes?"
  [r2] button "Save"
```
Lines that are not mentioned are as you last saw them. `clicked [r4] button "Next"; nothing visible in the trees` means the action ran but changed nothing that is listed: after a click or drag by position a picture is attached, for a slow page use `desktop_wait` with `tree_changed`. New windows with nothing to operate in their tree, such as canvases, also come with a picture.

wayagent remembers what it has shown only on a stdio connection. Over HTTP the trees come back whole and `expected_rev` is required.

**A window with a `file_chooser` instead?** The application draws its own dialog (Mousepad, LibreOffice): set its name field to the absolute path with `replace: true` and click its Save/Open button.

---

## 3. Exact `desktop_act` Action Schemas

Every element in `actions[]` uses `"op"` as its discriminator:

### Click a Semantic Element (Preferred)
```json
{ "op": "click_ref", "ref_id": "r5", "button": "left" }
```
Executes AT-SPI2 `DoAction` (`click`/`activate`/`press`) directly. Elements without such an action (list items, text fields) are clicked at their current on-screen center, after scrolling them into view if they are on a longer page. `"button": "right"` opens context menus.

`ref_id` may also be the exact name of an element, or a part that only one element has: `"ref_id": "Save changes"`. If several match, the error lists their refs.

The entries of a menu bar are listed behind their menu (`[r17] menu "File" items: [r8] "Save" [r9] "Save As..."`) and can be clicked without opening it.

An option of a closed dropdown opens the list first. If that changes the window you get `ERR_STALE_STATE` or `ERR_INVALID_ACTION`: read the state again and click the option in the open list.

### Double Click
```json
{ "op": "double_click", "ref_id": "r5" }
```
Opens files and folders, edits cells. `x` and `y` instead of `ref_id` for canvases.

### Type or Replace Text
```json
{ "op": "type_text", "ref_id": "r2", "text": "WayAgent-Bench-42", "replace": true, "submit": false }
```
- **Always set `"replace": true`** when replacing pre-filled input text. With `"replace": false`, text is appended to the existing value. Without `replace`, text is appended too, except in a one-line field with `"submit": true`: there it overwrites, as in an address bar or a name box.
- Without `ref_id`, tabs press Tab and line breaks Return: `"15\t27\n8\t9\n"` fills two spreadsheet rows, starting at the selected cell.
- Without `ref_id`, text goes to whatever has the focus, as key presses. Multi-line, non-ASCII or very long text (over 256 characters, or over 40 in a web page) is pasted instead. `ERR_TIMEOUT` means nothing accepted the paste: focus a text field first.

### Click Coordinates (Canvas / Fallback)
```json
{ "op": "click_pos", "x": 864, "y": 400, "button": "left" }
{ "op": "click_pos", "cell": "N7" }
```
`x` and `y` are the pixels of a snapshot; `cell` is a cell of a `grid` snapshot.

### Drag an Element onto Another
```json
{ "op": "drag_ref", "from_ref": "r8", "to_ref": "r12" }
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

Answers come when the application has reacted, so a `wait_ms` is rarely needed. At the end of a batch it means "up to": the answer comes as soon as something changed and settled.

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

The JSON block above is the `desktop_wait` tool argument shape (`condition` + `timeout_ms` parameters). The CLI accepts either the flat condition object or the MCP nested envelope, with the timeout as a flag or a `timeout_ms` sibling:
```text
wayagent ctl wait '{"condition":"portal_request"}' --timeout-ms 5000
wayagent ctl wait '{"condition":{"condition":"settled","window_id":"w1"},"timeout_ms":3000}'
wayagent ctl wait '{"condition":"settled","window_id":"w1","timeout_ms":3000}'
```
`desktop_wait` uses the nested envelope as its `condition` argument. An explicit `--timeout-ms` flag wins over a JSON `timeout_ms`; with neither, the default is 5000 ms.

> **Good to know**: `desktop_wait(portal_request)` immediately returns any already-pending portal request even if the app triggered the file dialog *before* you called `desktop_wait`. You will not miss a portal request due to turn latency.

`tree_changed` watches the window itself, so there is no need to poll `desktop_state` meanwhile. Pass `since_rev` to also match a change that already happened. `window_opened` matches windows that are still open; `app_id` may be part of the app id or title, or the name of the program.

---

## 5. Handling Errors & Edge Cases

### Batch results
- Errors carry `executed_actions`: how many actions of the batch already ran. Do not repeat those blindly.
- `state_rev` belongs to the state shown in the same answer.
- The revision is rechecked before each accessibility action, but an application can still open a window in the instant between the check and the action.

### `ERR_STALE_STATE`
- **What happened**: the desktop changed between the last state you were shown and your `desktop_act` (for example, a popup opened by itself). Changes that leave your targets as they were and open no window or dialog do not stop a batch. `wayagent` **aborted your batch before the next action**; `executed_actions` says how many had already run (0 if it was stale from the start).
- **What to do**: the answer already contains the new state in `changes`. If a dialog (`dialog_of`) appeared, deal with it first, then repeat the actions that did not run.

### Tabs & Multi-View UIs
- When switching tabs (e.g., `GtkNotebook`), click the tab first; its controls are in the answer.

### Web browsers
- To open an address, send one batch: `press_key ctrl+l`, `type_text` with the URL, `press_key Return`. If the answer still shows the old page, `desktop_wait` for `tree_changed`.
- Chromium inline-autocomplete trap: when the typed URL prefix-matches history, chromium appends a *selected* suggestion and `Return` accepts it — you land on the suggestion, not the typed URL, and the omnibox `value` reads as the suggestion (so post-act state can look like the typed text never landed). Press `Delete` after typing, before `Return`, to drop the suggested suffix — or navigate to a URL you have not visited before.
- `[long page: only what is on screen is listed ...]` means there is more: `scroll` by `dy: 600` over the page; the answer lists what came into view.
- Date fields: click the month and type the digits (`12252026`), or pick the day if a calendar opens.
- Drag-and-drop works with one `drag_ref`.
- Prompts such as "Save password?" take the keyboard; `press_key Escape` closes them.

### File managers
Some icon views list no files. Switch to the list view (`press_key ctrl+2` in Thunar) or use `desktop_snapshot`.

### Field contents
- Text fields show up to 200 characters as `value="..."`. A longer field also has `value_len`. Password fields show only `value_len`; their contents are never read.

### Windows blocked by a dialog
- `desktop_state` lists every open window, even when you ask for one `window_id`. A window with `parent_window_id` is usually a dialog that blocks its parent: deal with it first, or input to the parent is ignored.

### `children_not_listed=N`
- The element has too many children to list, or is a submenu of a closed menu (open the menu to list it). A spreadsheet shows the filled cells that are on screen as `value="A1=15 B1=27 C1=42"`. `active=A2` is the cell that typing goes to, also with the ref of the sheet; tabs and line breaks in the text go to the next cell. To go to another cell, type its address into the name box with `submit: true`, or use the keyboard or a snapshot with `click_pos`.

### Tables
- A table of plain cells has one line per row, and each cell has its own ref: `[r41] row "1" | [r42] "Region" | [r43] "Units"`.

### Canvases
- A canvas is listed with its place: `[r93] drawing_area bbox=54,130,773,570` (x, y, width, height). `drag` and `click_pos` take the same pixels as a picture from `desktop_snapshot`.
- A window with nothing to operate in its tree (OpenGL, games, raw drawing areas) comes with a picture when it opens, and again when a click or drag by position changed nothing in the tree.
- For models that cannot tell pixel positions there is `"mode": "grid"`: the picture carries 64 px cells (`A`–`T`, `1`–`11`), and `{ "op": "click_pos", "cell": "N7" }` clicks one.

### `ERR_PRIVACY_CURTAIN` / `ERR_HUMAN_CONTROL_ACTIVE`
- **What happened**: A human takeover session is active on that surface. The agent cannot read pixels, read AT-SPI2 trees, read clipboard, or inject input until the human releases control.
- **What to do**: Wait on `desktop_wait({ condition: { condition: "human_takeover_completed", session_id } })`. Once released, you receive the new `state_rev` and fresh post-login tree.
- An *untargeted* `desktop_state` during a takeover still lists the curtained window, marked `privacy_locked: true` with a blank title and no tree. Do not read that as "all windows closed", and do not act on it: targeted reads, acts and snapshots on it fail with `ERR_PRIVACY_CURTAIN` / `ERR_HUMAN_CONTROL_ACTIVE`.

---

## 6. Anti-Patterns to Avoid

| Anti-Pattern | Why It Hurts | Do This Instead |
| --- | --- | --- |
| Calling `desktop_snapshot(mode="full")` on every turn | Wastes thousands of vision tokens and slows inference 2–5×. | Read the tree in the answers. Only snapshot when semantic nodes are missing. |
| Calling `desktop_state` after every action | Costs a turn and repeats what you have. | The answer to each action already shows the changes. |
| Typing into a pre-filled field without `replace: true` or `submit: true` | Appends text to existing value (`initial-contentNewText`). | Pass `"replace": true` in `type_text`. |
| Trying to click through a visual GTK Save dialog | Apps that use the file portal open no dialog window; `wayagent-portal` intercepts it on D-Bus. | Answer the `portal_request` with `desktop_portal_respond`. |
| Driving Inkscape/GIMP GUI to generate a simple SVG/poster | Small/medium models burn 3–7× more tokens and often fail. | Generate the SVG/HTML directly unless the user specifically requires GUI editing. |
