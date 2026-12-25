# `wayagent`

**A headless, AI-native Wayland compositor written in Rust on Smithay.**

`wayagent` replaces brittle, token-heavy screenshot-and-click loops with an isolated, zero-GPU Linux desktop stack purpose-built for LLM agents:

- **0% Idle CPU**: On-demand 30 Hz → 0 Hz frame pacer with `PixmanRenderer` offscreen virtual outputs (`1280x720`, non-overlapping `4096px` logical stride). Rendering is CPU-only.
- **Semantic-First Perception**: Private `dbus-daemon` + `at-spi-bus-launcher` bridged by `wayagent-a11y` into a token-compact accessibility tree with Blake3 structural hashing and per-revision refs (`r1`, `r2`, ...).
- **Optimistic Concurrency (`state_rev`)**: Monotonic revision locking aborts stale action batches (`ERR_STALE_STATE`) when unexpected modals or popups appear. The revision is rechecked before every accessibility action and every group of synthetic input.
- **Headless D-Bus Portal**: Claims `org.freedesktop.portal.Desktop` directly on the private session bus to intercept `FileChooser` (`OpenFile`/`SaveFile`) and `OpenURI` without a host `xdg-desktop-portal`. Apps that draw their own file dialogs (Mousepad, LibreOffice) show them as ordinary windows.
- **Credential-Blind Human Takeover**: On-demand `axum` HTTP/WebSocket tile viewer authenticated with a 256-bit one-time bearer token. While active, the privacy curtain detaches the agent seat (`ERR_HUMAN_CONTROL_ACTIVE`), blocks `GetState`/`Snapshot` (`ERR_PRIVACY_CURTAIN`), drops AT-SPI2 events for the locked PID, and wipes the transient clipboard on release.
- **3-Tier Visual Fallback**: Zero-vision-token semantic tree (Tier 1) → padded dirty-rect PNG/WebP crops over `SCM_RIGHTS` sealed `memfd` (Tier 2) → `tiny-skia` 64 px Set-of-Mark `A1`–`T11` coordinate grid overlay (Tier 3).
- **Thin 7-Tool MCP Adapter & CLI**: `wayagent-mcp` (`stdio` and Streamable HTTP `/mcp`) and `wayagent ctl` over `$XDG_RUNTIME_DIR/wayagent.sock` (`0600`).

---

## Documentation

- **[Agent Handbook (`docs/AGENT_GUIDE.md`)](docs/AGENT_GUIDE.md)** — **Start here if you are an AI agent** operating a desktop through `wayagent-mcp`. Also summarized in [AGENTS.md](AGENTS.md).
- **[Architecture & Protocol (`docs/ARCHITECTURE.md`)](docs/ARCHITECTURE.md)** — Threading boundaries (`calloop` vs `tokio`), wire framing, `memfd` `SCM_RIGHTS`, damage tracking, and privacy curtain state machine.
- **[Benchmarks & Empirical Results (`docs/BENCHMARKS.md`)](docs/BENCHMARKS.md)** — Paired comparison with a regular Xvfb desktop, runs with extra time, everyday tasks, and a 3-way Inkscape poster experiment.

---

## Workspace Layout

```text
wayagent/
├── Cargo.toml                      # Pinned workspace dependencies (Smithay 0.7.0, zbus 5, atspi 0.30, axum 0.8)
├── Containerfile                   # Rootless Debian Trixie container (glibc)
├── Containerfile.alpine            # Minimal rootless Alpine container (musl)
├── CHANGELOG.md                    # What changed in each release
├── AGENTS.md                       # Quick-reference operational rules for AI agents
├── docs/
│   ├── AGENT_GUIDE.md              # Dedicated agent playbook & exact tool/action recipes
│   ├── ARCHITECTURE.md             # Deep technical architecture & protocol reference
│   └── BENCHMARKS.md               # A/B benchmark & Inkscape 3-way study results
├── crates/
│   ├── wayagent-proto/             # Length-prefixed JSON wire protocol, SCM_RIGHTS memfd, Action/Event enums
│   ├── wayagent-launcher/          # Isolated session bootstrapper (XDG_RUNTIME_DIR, dbus, at-spi, PDEATHSIG)
│   ├── wayagent-compositor/        # Smithay 0.7.0 headless compositor (`wayagentd`), damage tracking, seat lock
│   ├── wayagent-a11y/              # AT-SPI2 crawler, layout pruner, Blake3 differ, semantic actions
│   ├── wayagent-vision/            # Dirty-rect cropper, PNG/WebP encoder, tiny-skia 64px Set-of-Mark grid
│   ├── wayagent-portal/            # Private D-Bus org.freedesktop.portal.Desktop (FileChooser, OpenURI)
│   ├── wayagent-takeover/          # On-demand axum WS tile streamer + embedded HTML5 canvas viewer
│   └── wayagent-mcp/               # Thin 7-tool MCP server (`wayagent-mcp`) + `wayagent ctl` CLI
├── tests/
│   ├── browser/                    # Chromium, Firefox and WebKitGTK suite (containers, see its README)
│   ├── spreadsheet/                # LibreOffice Calc typing suite (container)
│   └── fixtures/gtk4-fixture/      # Minimal Rust/GTK4 test app (Entry, Save portal, SIGUSR1 modal, canvas)
└── benchmarks/                     # 32-task desktop suite, regular Xvfb baseline MCP, runners & raw JSON results
```

---

## Quickstart (Linux)

### 1. Install System Dependencies (Ubuntu/Debian)

```bash
sudo apt-get install -y \
  build-essential pkg-config \
  libpixman-1-dev libxkbcommon-dev libwayland-dev libinput-dev \
  libudev-dev libseat-dev libgbm-dev libdrm-dev libegl-dev \
  libgtk-4-dev dbus at-spi2-core fonts-dejavu-core
```

### 2. Build & Run Verification Gates

```bash
cargo build --workspace
(cd tests/fixtures/gtk4-fixture && cargo build)

# Run all unit & headless integration tests with zero host display sockets
env -u DISPLAY -u WAYLAND_DISPLAY cargo test --workspace -- --test-threads=1
```

### 3. Run the Daemon & CLI

```bash
# Start headless compositor (bootstraps private dbus-daemon & at-spi-bus-launcher automatically)
wayagentd --runtime-dir /tmp/wayagent-rt --wayland-display wayagent-0

# Drive via CLI in another shell
export WAYAGENT_SOCKET=/tmp/wayagent-rt/wayagent.sock
wayagent ctl launch /path/to/app
wayagent ctl state --bboxes
wayagent ctl snapshot w1 --mode grid --out /tmp/w1.png
```

### 4. Connect an MCP Client (`stdio` or Streamable HTTP)

```json
{
  "mcp": {
    "wayagent": {
      "type": "local",
      "command": ["wayagent-mcp", "--transport", "stdio", "--socket", "/tmp/wayagent-rt/wayagent.sock"],
      "enabled": true
    }
  }
}
```

Or expose Streamable HTTP on `POST /mcp`:

```bash
wayagent-mcp --transport http --bind 127.0.0.1:8787 --socket /tmp/wayagent-rt/wayagent.sock
```

### 5. Rootless Container

Both images run as uid 1000 and include the Pixman compositor, CLI, MCP server, private D-Bus and AT-SPI2 session. No host display sockets are required.

| Image (GHCR) | Base | Use |
| --- | --- | --- |
| `ghcr.io/hnasheralneam/wayagent:alpine` | Alpine 3.24 (musl) | Minimal base for applications installed via `apk` |
| `ghcr.io/hnasheralneam/wayagent:debian` or `:latest` | Debian 13 (glibc) | General Linux application compatibility (prebuilt glibc apps) |

These two follow `main`. Releases are tagged `:vX.Y.Z` (Debian) and `:vX.Y.Z-alpine`; see [CHANGELOG.md](CHANGELOG.md).

Neither release image ships GUI toolkits, test fixtures, or desktop applications. Add the desired applications and their dependencies in a derived image (`apk` on Alpine, `apt` on Debian). Both variants use CPU rendering.

```bash
docker build -f Containerfile -t wayagent:debian .
docker build -f Containerfile.alpine -t wayagent:alpine .

# Run the minimal headless image
docker run --rm -it wayagent:alpine --runtime-dir /tmp/rt
```

#### Human takeover from outside the container

Takeover links point at a random loopback port by default, which is unreachable from outside a container. Publish a fixed port on the host's loopback instead:

```bash
docker run --rm -it -p 127.0.0.1:8788:8788 wayagent:debian --runtime-dir /tmp/rt \
  --takeover-bind 0.0.0.0:8788 --allow-remote-takeover \
  --takeover-public-url http://localhost:8788
```

The viewer shows the live window and speaks plain HTTP. For a remote machine, keep the port on loopback and use `ssh -L 8788:localhost:8788 host`, or put a TLS proxy in front and pass its `https://` URL. Do not expose the port directly.

---

## Benchmark Results

The same model (`qwen4-35b-a3b`), task and repetition on `wayagent` and on a vision-only `Xvfb + openbox + scrot + xdotool` desktop: 32 tasks, three repetitions, 96 pairs, December 2026.

| | `wayagent` | Regular desktop |
| --- | :---: | :---: |
| Passed within the limit | **92 / 96 (96%)** | 84 / 96 (88%) |
| Median attempt | **23.7 standard s** | 38.2 standard s |
| Screenshots taken | **83** | 592 |
| Everyday tasks in browsers and common apps, 12 × 3 | 35 / 36 | **36 / 36** |
| Eight hard tasks with ten times the limit, × 3 | 24 / 24 | 23 / 24 |

On these tasks the advantage of `wayagent` is mostly speed and fewer screenshots: with enough time, the model completes nearly everything on either desktop.

Attempts are limited in *standard seconds*: the time the desktop tools really took, plus generated tokens at a fixed 100 per second. The speed of the server that runs the model therefore does not affect the result. Three other models ran on `wayagent` only, with the 24 tasks that need no vision: `deepseek-flash` 72 / 72, `nemochonk-nano` 70 / 72 and `nanbeige-3b` 6 / 72.

See [docs/BENCHMARKS.md](docs/BENCHMARKS.md) for all of the data, the method and its limits, and [tests/browser](tests/browser/README.md) for the scripted browser suite.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
