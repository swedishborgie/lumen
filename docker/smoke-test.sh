#!/usr/bin/env bash
# =============================================================================
# Desktop-variant smoke tests.
#
# Builds each desktop image from source and verifies that the desktop actually
# comes up — catching regressions where a package bump, config change, or base
# image update silently breaks a supported variant.
#
# Each variant has a different "DE is up" signal:
#   - labwc / kde: lumen streams the desktop; verify the compositor process is
#     running AND the signaling endpoint (:8080) answers.
#   - hyprland: the container IS the mirror target (lumen runs outside it);
#     verify Hyprland starts and records its instance signature.
#
# Usage:
#   ./docker/smoke-test.sh              # all variants
#   ./docker/smoke-test.sh labwc kde    # specific variants only
#
# Environment:
#   CONTAINER_CMD   container runtime (default: podman; CI sets docker)
#   SKIP_BUILD=1    reuse already-built images instead of rebuilding
#                    (the shared lumen-builder:latest image is built once and
# =============================================================================
set -euo pipefail

CONTAINER_CMD="${CONTAINER_CMD:-podman}"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

VARIANTS=("$@")
if [ ${#VARIANTS[@]} -eq 0 ]; then
    VARIANTS=(labwc kde hyprland)
fi

PASS=0
FAIL=0
log()  { printf '\n=== %s ===\n' "$*"; }
ok()   { printf '  PASS: %s\n' "$*"; PASS=$((PASS+1)); }
fail() { printf '  FAIL: %s\n' "$*" >&2; FAIL=$((FAIL+1)); }

# Remove a container if it exists (idempotent cleanup).
cleanup() { "$CONTAINER_CMD" rm -f "$1" >/dev/null 2>&1 || true; }

# Poll until the signaling endpoint answers, or give up.
wait_reachable() {
    local name="$1" timeout="${2:-60}" i
    for i in $(seq 1 "$timeout"); do
        if curl -sf -o /dev/null --max-time 2 http://127.0.0.1:8080/; then
            return 0
        fi
        # Fail fast if the container died (e.g. bad entrypoint).
        if ! "$CONTAINER_CMD" ps -q --filter "name=$name" | grep -q .; then
            return 1
        fi
        sleep 1
    done
    return 1
}

# Poll until `pgrep -x <proc>` succeeds inside the container.
wait_proc() {
    local name="$1" proc="$2" timeout="${3:-60}" i
    for i in $(seq 1 "$timeout"); do
        if "$CONTAINER_CMD" exec "$name" pgrep -x "$proc" >/dev/null 2>&1; then
            return 0
        fi
        sleep 1
    done
    return 1
}

# The Rust compile lives in docker/Dockerfile.builder (shared by all variants);
# build it once. The labwc/kde runtime images start FROM lumen-builder:latest
# and copy binaries out of it; the Arch-based hyprland image instead copies the
# binaries exported flat into ./target by export_binaries (no registry pull —
# everything is local). Requires BuildKit (docker buildx or podman >= 4).
ensure_builder() {
    if ! "$CONTAINER_CMD" image exists lumen-builder:latest 2>/dev/null \
        && ! "$CONTAINER_CMD" images -q lumen-builder:latest 2>/dev/null | grep -q .; then
        log "building shared builder image (lumen-builder:latest)"
        DOCKER_BUILDKIT=1 "$CONTAINER_CMD" build -q \
            --target builder \
            -f docker/Dockerfile.builder \
            -t lumen-builder:latest . \
            || { fail "shared builder image build"; return 1; }
    fi
    return 0
}

# Export the release binaries flat into ./target for the hyprland variant. Uses
# the dedicated `binaries` scratch stage, which holds only the two binaries.
export_binaries() {
    if [ ! -x target/lumen ] || [ ! -x target/lumen-e2e-fixture ]; then
        log "exporting release binaries to ./target"
        DOCKER_BUILDKIT=1 "$CONTAINER_CMD" build -q \
            --target binaries \
            --output type=local,dest=target \
            -f docker/Dockerfile.builder . \
            || { fail "binary export"; return 1; }
    fi
    return 0
}

# Build a variant runtime image on top of the shared builder. labwc/kde start
# FROM lumen-builder:latest (resolved against the local image); hyprland stays
# on an Arch base and COPYs the binaries exported by export_binaries.
build_variant() {
    local variant="$1"
    DOCKER_BUILDKIT=1 "$CONTAINER_CMD" build -q \
        -f "docker/Dockerfile.${variant}" \
        -t "lumen:${variant}" . \
        || { fail "${variant} image build"; return 1; }
}

# ── labwc ──────────────────────────────────────────────────────────────────────
smoke_labwc() {
    local name="lumen-smoke-labwc"
    log "labwc variant"
    if [ "${SKIP_BUILD:-0}" != "1" ]; then
        ensure_builder || return
        build_variant labwc || return
    fi
    cleanup "$name"
    "$CONTAINER_CMD" run -d --name "$name" --network host lumen:labwc >/dev/null
    if wait_reachable "$name" 60; then ok "signaling endpoint reachable"; else fail "signaling endpoint never became reachable"; fi
    if wait_proc "$name" labwc 30; then ok "labwc compositor running"; else fail "labwc process not found"; fi
    cleanup "$name"
}

# ── KDE Plasma ─────────────────────────────────────────────────────────────────
smoke_kde() {
    local name="lumen-smoke-kde"
    log "KDE Plasma variant"
    if [ "${SKIP_BUILD:-0}" != "1" ]; then
        ensure_builder || return
        build_variant kde || return
    fi
    cleanup "$name"
    "$CONTAINER_CMD" run -d --name "$name" --network host lumen:kde >/dev/null
    if wait_reachable "$name" 90; then ok "signaling endpoint reachable"; else fail "signaling endpoint never became reachable"; fi
    if wait_proc "$name" kwin_wayland 45; then ok "kwin_wayland running"; else fail "kwin_wayland process not found"; fi
    if wait_proc "$name" plasmashell 45; then ok "plasmashell running"; else fail "plasmashell process not found"; fi
    cleanup "$name"
}

# ── Hyprland ───────────────────────────────────────────────────────────────────
# Hyprland nests into a host Wayland session (or needs a dedicated GPU for its
# DRM backend). On a headless runner there is no host session and weston-headless
# does not expose the GBM/dmabuf capabilities aquamarine needs, so a full runtime
# start is not possible. In that case we verify the image is sound (builds,
# entrypoint present, Hyprland binary runnable) and skip the live-session checks.
smoke_hyprland() {
    local name="lumen-smoke-hyprland"
    log "Hyprland variant"
    if [ "${SKIP_BUILD:-0}" != "1" ]; then
        ensure_builder || return
        export_binaries || return
        build_variant hyprland || return
    fi

    # Headless detection: no host Wayland session means we can only do a static check.
    if [ -z "${XDG_RUNTIME_DIR:-}" ] || [ -z "${WAYLAND_DISPLAY:-}" ]; then
        ok "image built (headless runner — skipping live Hyprland start)"
        # Sanity: the image contains a runnable hyprland binary + entrypoint.
        if "$CONTAINER_CMD" run --rm --entrypoint sh lumen:hyprland \
            -c 'command -v hyprland >/dev/null && test -x /usr/local/bin/entrypoint.sh' 2>/dev/null; then
            ok "hyprland binary + entrypoint present"
        else
            fail "hyprland binary or entrypoint missing from image"
        fi
        return
    fi

    # Host session available: nest into it for a full runtime check.
    cleanup "$name"
    "$CONTAINER_CMD" run -d --name "$name" \
        -e "XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR" \
        -e "WAYLAND_DISPLAY=$WAYLAND_DISPLAY" \
        -v "/run/user/$(id -u):/run/user/$(id -u):z" \
        -v /dev/dri:/dev/dri:z \
        --userns=keep-id \
        lumen:hyprland >/dev/null
    # Wait for the entrypoint to record the instance signature.
    local i
    for i in $(seq 1 30); do
        if "$CONTAINER_CMD" exec "$name" test -f /tmp/hyprland.env 2>/dev/null; then break; fi
        sleep 1
    done
    if wait_proc "$name" hyprland 20; then ok "hyprland process running"; else fail "hyprland process not found"; fi
    if "$CONTAINER_CMD" exec "$name" test -f /tmp/hyprland.env 2>/dev/null; then
        ok "instance signature recorded"
    else
        fail "no /tmp/hyprland.env (Hyprland may have failed to start)"
    fi
    cleanup "$name"
}

# ── Run selected variants ──────────────────────────────────────────────────────
for variant in "${VARIANTS[@]}"; do
    case "$variant" in
        labwc)    smoke_labwc ;;
        kde)      smoke_kde ;;
        hyprland) smoke_hyprland ;;
        *) echo "unknown variant: $variant (expected labwc|kde|hyprland)" >&2; exit 2 ;;
    esac
done

log "Summary"
echo "  passed: $PASS   failed: $FAIL"
[ "$FAIL" -eq 0 ] || exit 1