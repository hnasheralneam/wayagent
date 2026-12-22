# AGENTS.md — Operational Rules for AI Agents Using `wayagent`

> Full playbook with JSON examples and error recovery recipes: **[docs/AGENT_GUIDE.md](docs/AGENT_GUIDE.md)**

When controlling desktop applications through the `wayagent` MCP server, follow these strict rules to minimize tokens, avoid race conditions, and succeed reliably:

1. **Always start semantic-first (0 vision tokens)**: Call `desktop_state` before taking any screenshot. Read the compact AT-SPI2 tree (`[r1]`, `[r2]`, ...) and use `click_ref` / `type_text(ref_id=...)` instead of pixel coordinates whenever refs exist.
2. **Try the file portal first**: Most File Open/Save dialogs are intercepted on D-Bus (`org.freedesktop.portal.FileChooser`). After clicking a "Save"/"Open"/"Export" button, immediately call `desktop_wait({ "condition": { "condition": "portal_request" }, "timeout_ms": 5000 })`, then call `desktop_portal_respond(request_id, paths=[...])`. If it returns `matched: false`, the app draws its own dialog (Mousepad, LibreOffice): call `desktop_state`, find the new window (often containing a `file_chooser`), set its name field to the absolute path with `replace: true` and click its Save/Open button.
3. **Use `replace: true` to overwrite pre-filled text fields**: Always pass `"replace": true` on `type_text` when replacing existing text so you don't append to default values.
4. **Batch sequential actions in one `desktop_act` call**: Combine multi-step edits/clicks into one `actions[]` array with `wait_settle_ms: 200` to save LLM turns.
5. **Respect `state_rev` optimistic locking**: Every `desktop_act` requires the latest `expected_rev` from `desktop_state`. If `desktop_act` returns `ERR_STALE_STATE`, a modal/popup or structural change occurred — call `desktop_state` immediately, inspect the new window (`w2`, etc.) and updated `state_rev`, and adapt before acting again.
6. **Only use `desktop_snapshot` when semantic refs are absent**: Use `mode: "grid"` (64 px Set-of-Mark `A1`–`T11` overlay) for canvas/OpenGL/drawing apps with `< 3` accessible nodes, and `mode: "dirty"` for small visual verification crops.
7. **Respect the Human Takeover Privacy Curtain**: For MFA, CAPTCHAs, or credential entry, call `desktop_request_human(window_id, reason, timeout_s)`, present the one-time URL to the human, and call `desktop_wait({ "condition": { "condition": "human_takeover_completed", "session_id": "..." } })`. Do not poll `desktop_state` or `desktop_snapshot` while the curtain is active (`ERR_PRIVACY_CURTAIN`).
8. **Prefer direct file/code generation over GUI drawing**: When asked to create an SVG, HTML page, or chart from scratch, generate the file directly instead of driving a vector editor GUI unless explicitly instructed to use the GUI.
