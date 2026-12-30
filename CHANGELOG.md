# Changelog

## 0.1.1 (2026-12-30)

- Starting `wayagentd` no longer kills the sessions of other running daemons. It happened while the private D-Bus of such a session was starting a service.
- Text of more than 40 characters is pasted into web pages. Typed quickly, single characters could get lost in pages built with React.

## 0.1.0 (2026-12-25)

The first tagged release. `wayagent` is a headless Wayland desktop for AI agents: a compositor (`wayagentd`), an MCP server with seven tools (`wayagent-mcp`, stdio and Streamable HTTP) and a command line client (`wayagent ctl`).

### What it does

- Shows windows as compact accessibility trees with refs to click, type into and drag. Pictures are only needed where an application offers no tree.
- Answers every action with what it changed, and refuses actions planned for a state that no longer exists (`ERR_STALE_STATE`).
- Works with GTK3, GTK4, Chromium, Firefox, WebKitGTK and LibreOffice.
- Answers file dialogs through its own desktop portal.
- Hands a window over to a human for passwords and CAPTCHAs, and hides it from the agent meanwhile.
- Runs without a GPU or a host display, also in the rootless Debian and Alpine images.

### For users of earlier builds from `main`

- `wayagent ctl` prints server errors to stderr and exits with 1. It used to print them to stdout and exit with 0.
- `wayagent ctl portal-respond` needs a path or `--cancel`.
- A command that cannot be started is reported as `ERR_INVALID_ACTION` instead of `ERR_INTERNAL`.
- `desktop_state` lists a window that a human has taken over, with `privacy_locked: true` and without its title or tree. It used to leave it out.
- Submitting text overwrites a one-line field unless `replace` is `false`.
- Options of GTK4 drop-down lists are chosen with the keyboard. GTK 4.14 (Ubuntu 24.04) reports their positions wrongly, so clicks chose the option above.

### Known limits

- The published benchmark figures describe commit `7c2f0f3`, not this release, and contain a small timing error. See [docs/BENCHMARKS.md](docs/BENCHMARKS.md).
- X11 applications are not supported. `--enable-xwayland` is accepted but does nothing yet.
