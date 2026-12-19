# Rootless container for wayagent (Mesa llvmpipe default, optional /dev/dri/renderD128)
ARG FEATURES=""

FROM docker.io/library/rust:1-trixie AS builder
ARG FEATURES

RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    pkg-config build-essential \
    libpixman-1-dev libxkbcommon-dev libwayland-dev libinput-dev \
    libudev-dev libseat-dev libgbm-dev libdrm-dev libegl-dev \
    libgtk-4-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY Cargo.toml ./
COPY crates ./crates
COPY tests ./tests

RUN if [ -n "$FEATURES" ]; then \
      cargo build --release --workspace --features "$FEATURES"; \
    else \
      cargo build --release --workspace; \
    fi
RUN cd tests/fixtures/gtk4-fixture && cargo build --release

FROM docker.io/library/debian:trixie-slim AS runtime

RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    dbus at-spi2-core \
    libpixman-1-0 libxkbcommon0 libwayland-server0 libwayland-client0 \
    libinput10 libudev1 libseat1 libgbm1 libdrm2 libegl1 \
    libgl1-mesa-dri mesa-vulkan-drivers \
    libgtk-4-1 fonts-dejavu-core ca-certificates \
    && rm -rf /var/lib/apt/lists/*

RUN useradd -m -u 1000 -s /bin/bash wayagent

COPY --from=builder /src/target/release/wayagentd /usr/local/bin/wayagentd
COPY --from=builder /src/target/release/wayagent-launcher /usr/local/bin/wayagent-launcher
COPY --from=builder /src/target/release/wayagent-mcp /usr/local/bin/wayagent-mcp
COPY --from=builder /src/target/release/wayagent /usr/local/bin/wayagent
COPY --from=builder /src/tests/fixtures/gtk4-fixture/target/release/gtk4-fixture /usr/local/bin/gtk4-fixture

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
