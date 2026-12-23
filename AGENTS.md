# AGENTS.md — Operational Rules for AI Agents Using `wayagent`

> Full playbook with JSON examples and error recovery recipes: **[docs/AGENT_GUIDE.md](docs/AGENT_GUIDE.md)**

When controlling desktop applications through the `wayagent` MCP server, follow these strict rules to minimize tokens, avoid race conditions, and succeed reliably:

1. **Work from the element tree, not from pictures**: `desktop_launch` waits for the window and returns its AT-SPI2 tree (`[r1]`, `[r2]`, ...). Use `click_ref` / `type_text` / `drag_ref` with those refs (or an element's unique name) instead of pixel coordinates.
2. **Read the answer instead of looking again**: `desktop_act`, `desktop_wait` and `desktop_portal_respond` return `changes`: the new or changed lines of the trees, new windows, and refs that are gone. It is current. Do not call `desktop_state` or `desktop_snapshot` just to check.
3. **File dialogs**: when an answer contains `portal_request`, call `desktop_portal_respond(request_id, paths=[...])`. If a window with a `file_chooser` opens instead (Mousepad, LibreOffice), set its name field to the absolute path with `replace: true` and click its Save/Open button.
4. **Use `replace: true` to overwrite pre-filled text fields**, or the text is appended.
5. **Batch everything you can foresee in one `desktop_act` call**. `window_id` may be left out while only one window is open, and `expected_rev` defaults to the last state you were shown. If a window opened or your targets changed in between, you get `ERR_STALE_STATE` together with the new state: adapt and go on from there.
6. **Only use `desktop_snapshot` when semantic refs are absent**: The pixels of the picture are the `x`/`y` of `click_pos` and `drag`. Canvases are listed with their place (`bbox=x,y,width,height`), and windows with nothing to operate in their tree come with a picture anyway. Use `mode: "dirty"` for small visual verification crops.
7. **Respect the Human Takeover Privacy Curtain**: For MFA, CAPTCHAs, or credential entry, call `desktop_request_human(window_id, reason, timeout_s)`, present the one-time URL to the human, and call `desktop_wait({ "condition": { "condition": "human_takeover_completed", "session_id": "..." } })`. Do not poll `desktop_state` or `desktop_snapshot` while the curtain is active (`ERR_PRIVACY_CURTAIN`).
8. **Prefer direct file/code generation over GUI drawing**: When asked to create an SVG, HTML page, or chart from scratch, generate the file directly instead of driving a vector editor GUI unless explicitly instructed to use the GUI.
