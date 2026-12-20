# Rootless Debian container for wayagent (glibc) with optional Mesa graphics.
ARG FEATURES=""

FROM docker.io/library/rust:1-trixie AS builder
ARG FEATURES

RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    pkg-config build-essential libpixman-1-dev libxkbcommon-dev libwayland-dev \
    && case "$FEATURES" in *drm-gbm*) \
        DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
            libgbm-dev libdrm-dev libegl-dev ;; \
    esac \
    && rm -rf /var/lib/apt/lists/*

ENV CARGO_PROFILE_RELEASE_STRIP=symbols
WORKDIR /src
COPY Cargo.toml ./
COPY crates ./crates

RUN if [ -n "$FEATURES" ]; then \
      cargo build --release --workspace --features "$FEATURES"; \
    else \
      cargo build --release --workspace; \
    fi

FROM docker.io/library/debian:trixie-slim AS runtime
ARG FEATURES

# dbus-x11 provides the session bus dependency without pulling in systemd.
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    dbus-x11 at-spi2-core libpixman-1-0 libxkbcommon0 xkb-data \
    ca-certificates \
    && case "$FEATURES" in *drm-gbm*) \
        DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
            libgbm1 libdrm2 libegl1 libgl1-mesa-dri mesa-vulkan-drivers ;; \
    esac \
    && rm -rf /var/lib/apt/lists/*

RUN useradd -m -u 1000 -s /bin/bash wayagent

COPY --from=builder /src/target/release/wayagentd /usr/local/bin/wayagentd
COPY --from=builder /src/target/release/wayagent-launcher /usr/local/bin/wayagent-launcher
COPY --from=builder /src/target/release/wayagent-mcp /usr/local/bin/wayagent-mcp
COPY --from=builder /src/target/release/wayagent /usr/local/bin/wayagent

USER wayagent
WORKDIR /home/wayagent

ENV LIBGL_ALWAYS_SOFTWARE=1 \
    GSK_RENDERER=cairo \
    GDK_BACKEND=wayland \
    GDK_DEBUG=portals \
    GTK_A11Y=atspi \
    GTK_USE_PORTAL=1 \
    GTK_MODULES=gail:atk-bridge \
    QT_ACCESSIBILITY=1 \
    ACCESSIBILITY_ENABLED=1 \
    NO_AT_BRIDGE=0

ENTRYPOINT ["/usr/local/bin/wayagentd"]
