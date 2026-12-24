# Hyprland desktop image

Runs a real Hyprland compositor in a container so lumen's existing-desktop
mirroring mode (`lumen --output <OUTPUT>`) can be exercised end to end:
screencopy capture, virtual-keyboard/pointer input injection, and workspace
switching over Hyprland's IPC socket.

This is one of three desktop variants built from the same shared builder stage
(see `docker/base.Dockerfile`); the others are labwc and KDE Plasma.

## Build

Two steps — first the shared builder (compiled once, reused by every variant),
then this variant layers its Arch runtime on top:

```sh
podman build -f docker/base.Dockerfile --target builder -t lumen-builder .
podman build -f docker/Dockerfile.hyprland -t lumen:hyprland .
```

(Build from the repo root — the COPY paths are relative to the context.)

This variant is **Arch-based** because Ubuntu 25.10 only ships Hyprland 0.41,
while lumen's workspace picker needs the Lua-era IPC (≥ 0.55).

## Run

The container runs as a **non-root** `user` by default. There are two ways to
get a GPU for aquamarine (Hyprland's rendering layer). **Nesting is the easy
one and works on a machine that already has a desktop.**

### Option A — nested under the host session (works anywhere)

Hyprland's default backend is *Wayland*, not DRM: it nests inside any compositor
that exposes `wl_seat`, `xdg_wm_base`, `wl_compositor`, `wl_shm` and
`zwp_linux_dmabuf_v1` with feedback. GNOME Shell, KDE's KWin and weston ≥ 14 all
qualify.

Because the container needs to write into the host session's `$XDG_RUNTIME_DIR`
(owned by the host user), run it with `--userns=keep-id` so the container's
`user` maps to your host user:

```sh
podman run -d --name hypr \
  -e XDG_RUNTIME_DIR=/run/user/1000 \
  -e WAYLAND_DISPLAY=wayland-0 \
  -v /run/user/1000:/run/user/1000:z \
  -v /dev/dri:/dev/dri:z \
  --userns=keep-id \
  lumen:hyprland
```

The entrypoint starts Hyprland, waits for the instance signature, and writes it
to `/tmp/hyprland.env` inside the container. Attach lumen from the host (or a
sibling container) with `lumen --output <OUTPUT>`.

Notes learned the hard way:

- **Run `hyprland` directly, not `start-hyprland`.** The wrapper's watchdog
  kills the session after a few seconds; the raw binary stays up. (The entrypoint
  already does this.)
- **Disable XWayland** in the Lua config — the nested session otherwise
  deadlocks on the host's XWayland. (`docker/hyprland/hyprland.lua` already does.)
- Hyprland 0.57 reads `~/.config/hypr/hyprland.lua`, **not** `.conf`.
- Real aquamarine logs land in `$XDG_RUNTIME_DIR/hypr/<instance>/hyprland.log`
  (stdout logging is disabled once the config reloads).

### Option B — dedicated GPU (DRM backend)

Pass a GPU that no other compositor holds. The DRM backend goes through
libseat, which needs a real seat (VT/master); on a busy desktop every attempt
fails with `Cannot open backend: no allocator available`. Use an idle/dedicated
GPU, a VM, or a CI runner:

```sh
podman run -d --name hypr --device /dev/dri lumen:hyprland
```

### Why there is no software-rendering / headless option

Hyprland **cannot** run without either a GPU or a host Wayland session to nest
into — this is a hard constraint in aquamarine (Hyprland's rendering layer), not
a configuration gap:

- Every rendering path funnels into a **GBM allocator built on a DRM file
descriptor** (`CGBMAllocator::create` in aquamarine's `src/allocator/GBM.cpp`).
  That fd must be a real DRM render node with PRIME export capability.
- The **DRM backend** needs a physical GPU + a seat (libseat).
- The **Wayland (nested) backend** still needs a DRM render node: it reads the
  node name the host compositor advertises via `zwp_linux_dmabuf_v1` and opens
  it. A headless weston advertises no render node, so nesting into one fails
  with `CBackend::create() failed!`.
- The **headless backend** returns fd `-1` and cannot supply the GBM fd either.
- Mesa's llvmpipe/swrast can do software GL but does not create a `/dev/dri`
  node; the only way to get a software DRM fd is the `vkms` (Virtual KMS) kernel
  module, which requires host root or a VM — not available on typical CI runners.

Consequence for CI: `docker/smoke-test.sh` does a **full nested start** when a
host Wayland session is present, and falls back to a **static image check**
(builds + binary/entrypoint present) on headless runners. Real Hyprland rendering
in CI would need a self-hosted GPU runner.

## Verifying the IPC socket (what the Spaces picker uses)

Hyprland 0.57's socket parser **does not trim trailing newlines** — send
requests with `printf`, never `echo`/heredoc, or you get `unknown request`:

```sh
S=/run/user/1000/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock
printf "j/workspaces"                                | socat - UNIX-CONNECT:$S   # list workspaces (JSON)
printf "/dispatch hl.dsp.workspace.toggle_special(\"scratch\")" | socat - UNIX-CONNECT:$S  # -> ok
```

Both were verified working against Hyprland 0.57.2 in this image. lumen's client
writes requests without a trailing newline, so it is compatible as-is.

## If you only want to try the feature on your own desktop

Skip the container — mirroring mode attaches to whatever session is running:

```sh
lumen --output <OUTPUT> --browser-origin https://...
```

Workspace switching auto-enables when `HYPRLAND_INSTANCE_SIGNATURE` is set.

## Layout

| File             | Purpose                                                    |
| ---------------- | ---------------------------------------------------------- |
| `../Dockerfile.hyprland` | Arch runtime + Hyprland 0.57, weston/mesa for nesting |
| `hyprland.lua`   | Lua config: XWayland off, no blur/rounding, VFR off       |
| `entrypoint.sh`  | Starts Hyprland, records the instance signature           |

## Notes

- Firefox is commented out of the package list to keep the image small; enable
  it if you want an in-container client for manual smoke tests.