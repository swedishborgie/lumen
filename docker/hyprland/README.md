# Hyprland test container

Runs a real Hyprland compositor in a container so lumen's existing-desktop
mirroring mode (`lumen --output <OUTPUT>`) can be exercised end to end:
screencopy capture, virtual-keyboard/pointer input injection, and workspace
switching over Hyprland's IPC socket.

## Build

```sh
podman build -t lumen-hyprland -f docker/hyprland/Dockerfile .
```

(Build from the repo root — the COPY paths are relative to the context.)

## Run

There are two ways to get a GPU for aquamarine (Hyprland's rendering layer).
**Nesting is the easy one and works on a machine that already has a desktop.**

### Option A — nested under the host session (works anywhere)

Hyprland's default backend is *Wayland*, not DRM: it nests inside any compositor
that exposes `wl_seat`, `xdg_wm_base`, `wl_compositor`, `wl_shm` and
`zwp_linux_dmabuf_v1` with feedback. GNOME Shell, KDE's KWin and weston ≥ 14 all
qualify. Point the container at the host session's runtime dir and render node:

```sh
podman run -d --name hypr \
  -e XDG_RUNTIME_DIR=/run/user/1000 \
  -e WAYLAND_DISPLAY=wayland-0 \
  -v /run/user/1000:/run/user/1000:z \
  -v /dev/dri:/dev/dri:z \
  --entrypoint sh localhost/lumen-hyprland \
  -c 'hyprland --i-am-really-stupid'
```

Notes learned the hard way:

- **Run `hyprland` directly, not `start-hyprland`.** The wrapper's watchdog
  kills the session after a few seconds; the raw binary stays up.
- **Disable XWayland** in the Lua config (`hl.config({ xwayland = { enabled =
  false } })`) — the nested session otherwise deadlocks on the host's XWayland.
- Hyprland 0.57 reads `~/.config/hypr/hyprland.lua`, **not** `.conf`.
- Real aquamarine logs land in `$XDG_RUNTIME_DIR/hypr/<instance>/hyprland.log`
  (stdout logging is disabled once the config reloads).

### Option B — dedicated GPU (DRM backend)

Pass a GPU that no other compositor holds. The DRM backend goes through
libseat, which needs a real seat (VT/master); on a busy desktop every attempt
(root, `--privileged`, `AQ_DRM_DEVICES`, seatd) fails with
`Cannot open backend: no allocator available`. Use an idle/dedicated GPU, a VM,
or a CI runner.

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
| `Dockerfile`     | Arch + Hyprland 0.57, weston/mesa for nesting, fonts       |
| `hyprland.conf`  | Minimal config: no blur/rounding, VFR off (legacy; 0.57 uses Lua) |
| `entrypoint.sh`  | Starts seatd + Hyprland, records the instance signature    |

## Notes

- The container runs as **root**; Hyprland is passed `--i-am-really-stupid` to
  skip its superuser check.
- Firefox is commented out of the package list to keep the image small; enable
  it if you want an in-container client for manual smoke tests.