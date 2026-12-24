# syntax=docker/dockerfile:1
# =============================================================================
# Shared lumen builder image — planner + cargo-chef dependency cook + app build.
#
# All three desktop variants (labwc, kde, hyprland) compile the exact same Rust
# workspace; this file is the single source of truth for that compile. Each
# variant Dockerfile builds against it with:
#
#   docker build --target builder -f docker/Dockerfile.builder -t lumen-builder .
#
# The runtime stages in each variant then copy the finished binaries out with
#   COPY --from=lumen-builder /build/target/release/...
#
# Build (from the repo root):
#   podman build --target builder -f docker/Dockerfile.builder -t lumen-builder .
# =============================================================================
# ── Stage 1: Planner ──────────────────────────────────────────────────────────
# Computes a cargo-chef recipe from the workspace manifests. Intentionally
# minimal — only Rust + cargo-chef, not the full C/C++ library stack.
FROM docker.io/ubuntu:26.04 AS planner

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
    curl \
    ca-certificates \
    build-essential \
    && rm -rf /var/lib/apt/lists/*

RUN curl https://sh.rustup.rs -sSf | sh -s -- -y --default-toolchain stable --profile minimal
ENV PATH="/root/.cargo/bin:${PATH}"

# Pin with --locked for reproducibility; bump the version to pick up new releases.
RUN cargo install cargo-chef --locked --version 0.1.77

WORKDIR /build

# Copy the entire workspace so cargo-chef can resolve the full dependency graph.
COPY Cargo.toml Cargo.lock ./
COPY crates/lumen-compositor/Cargo.toml crates/lumen-compositor/
COPY crates/lumen-audio/Cargo.toml      crates/lumen-audio/
COPY crates/lumen-encode/Cargo.toml     crates/lumen-encode/
COPY crates/lumen-webrtc/Cargo.toml     crates/lumen-webrtc/
COPY crates/lumen-web/Cargo.toml        crates/lumen-web/
COPY crates/lumen-turn/Cargo.toml       crates/lumen-turn/
COPY crates/lumen-gamepad/Cargo.toml    crates/lumen-gamepad/
COPY src/ src/
COPY crates/ crates/

RUN cargo chef prepare --recipe-path recipe.json

# ── Stage 2: Builder ──────────────────────────────────────────────────────────
# 1. Verifies rustfmt-cleanliness of the workspace source.
# 2. Compiles all third-party dependencies from the recipe (cached layer;
#    invalidated only when Cargo.toml / Cargo.lock changes).
# 3. Compiles the application code on top (fast; re-runs on source changes).
FROM docker.io/ubuntu:26.04 AS builder

ENV DEBIAN_FRONTEND=noninteractive

# ── System build dependencies (one layer) ────────────────────────────────────
RUN apt-get update && apt-get install -y --no-install-recommends \
    # Rust toolchain bootstrap
    curl \
    ca-certificates \
    # Build essentials
    build-essential \
    pkg-config \
    cmake \
    nasm \
    # Bindgen / LLVM
    clang \
    libclang-dev \
    llvm \
    # Wayland / Smithay
    libwayland-dev \
    libxkbcommon-dev \
    libpixman-1-dev \
    # EGL / GLES / GBM / DRM (GPU backend)
    libegl-dev \
    libgles2-mesa-dev \
    libgbm-dev \
    libdrm-dev \
    # libinput (input handling)
    libinput-dev \
    libevdev-dev \
    libudev-dev \
    # PipeWire (lumen-audio)
    libpipewire-0.3-dev \
    libspa-0.2-dev \
    # Opus codec
    libopus-dev \
    # Software H.264 encoder
    libx264-dev \
    # VA-API hardware encoder
    libva-dev \
    # FFmpeg (ffmpeg-next / ffmpeg-sys-next crates)
    libavcodec-dev \
    libavformat-dev \
    libavutil-dev \
    libavfilter-dev \
    libavdevice-dev \
    libswscale-dev \
    libswresample-dev \
    # PAM (lumen-web authentication)
    libpam0g-dev \
    # OpenSSL (reqwest / openidconnect)
    libssl-dev \
    # Git (Cargo fetches Smithay from git)
    git \
    && rm -rf /var/lib/apt/lists/*

# ── Rust toolchain ─────────────────────────────────────────────────────────────
# Pinned (not `stable`) so the fmt gate matches .github/workflows/ci.yml;
# floating toolchains can reformat differently across rustc releases.
RUN curl https://sh.rustup.rs -sSf | sh -s -- -y --default-toolchain 1.98.0 --profile minimal
ENV PATH="/root/.cargo/bin:${PATH}"

# rustfmt: the build doubles as the formatting gate for release builds too,
# mirroring the `Rustfmt` step in ci.yml.
RUN rustup component add rustfmt

RUN cargo install cargo-chef --locked --version 0.1.77

WORKDIR /build

# ── Cache layer: compile all dependencies ─────────────────────────────────────
# This RUN step is the only one that changes when Cargo.toml / Cargo.lock
# changes. On source-only rebuilds the layer is reused and this step is
# skipped entirely, saving the bulk of compile time.
COPY --from=planner /build/recipe.json recipe.json

RUN cargo chef cook --release --recipe-path recipe.json

# ── Full build ─────────────────────────────────────────────────────────────────
# All dependencies are already compiled above. Only application crates are
# recompiled here, which is fast.
COPY Cargo.toml Cargo.lock ./
COPY src/         src/
COPY crates/      crates/
COPY web/         web/

# Inject the release version so CARGO_PKG_VERSION is not the only source.
# In CI this is set to the stripped git tag (e.g. "0.2.0"); locally it is unset
# and build.rs falls back to the version in Cargo.toml.
ARG LUMEN_VERSION=
ENV LUMEN_VERSION=$LUMEN_VERSION

# Formatting gate: run before compiling so unformatted sources fail the build
# (and the release) instead of silently shipping. Mirrors ci.yml's Rustfmt step.
RUN cargo fmt --all --check

RUN cargo build --release -p lumen --bin lumen && cargo build --release -p lumen-e2e-fixture --bin lumen-e2e-fixture

# ── Stage: flat binary export ───────────────────────────────────────────────
# A from-scratch stage that holds ONLY the two release binaries, so a buildx
# `type=local` export of THIS target writes them flat (./lumen,
# ./lumen-e2e-fixture) instead of mirroring the whole /build tree. The Arch
# -based hyprland variant copies from there; the Ubuntu variants keep using
# COPY --from=lumen-builder against the loaded image.
FROM scratch AS binaries
COPY --from=builder /build/target/release/lumen /lumen
COPY --from=builder /build/target/release/lumen-e2e-fixture /lumen-e2e-fixture
