# Hyprland test container

Runs a real Hyprland compositor in a container so lumen's existing-desktop
mirroring mode (`lumen --hyprland-output <OUTPUT>`) can be exercised end to
end: screencopy capture, virtual-keyboard/pointer input injection, and
workspace switching over Hyprland's IPC socket.

## Build

```sh
podman build -t lumen-hyprland -f docker/hyprland/Dockerfile .
```

(Build from the repo root — the COPY paths are relative to the context.)

## Run

```sh
mkdir -p /tmp/hypr-runtime && chmod 1777 /tmp/hypr-runtime
podman run -d --name hypr \
  --device /dev/dri \
  -v /tmp/hypr-runtime:/tmp/lumen-hypr-runtime:z \
  localhost/lumen-hyprland
```

The runtime dir must be world-writable (1777) and SELinux-shared (`:z`) when a
host process needs to reach Hyprland's IPC socket. The entrypoint writes
`/tmp/hyprland.env` with `HYPRLAND_INSTANCE_SIGNATURE` and `XDG_RUNTIME_DIR`;
source it before running lumen inside the container so the spaces picker can
find the session.

## ⚠️ Requires a GPU the container may actually use

Hyprland 0.57 renders through **aquamarine**, whose DRM backend acquires the
GPU via **libseat**. libseat needs a *seat* — VT/master access to the device —
which a bare container does not have:

- No logind session → `Could not get primary session for user`
- seatd creates a "VT-bound seat" it cannot activate → `Couldn't open device at /dev/dri/card0`
- Result: `Cannot open backend: no allocator available`, and Hyprland aborts.

**This means the image needs a host where the GPU is not already in use by
another compositor.** On a machine running a desktop (KDE, Hyprland, labwc…),
the DRM master is taken and no container can claim it — every configuration was
tried on such a host (root, `--privileged`, `AQ_DRM_DEVICES`, seatd, host udev)
and all failed at the same point.

### Where this works

- A machine with an **idle or dedicated GPU** passed through to the container.
- A VM or CI runner with its own virtualised GPU.
- A host where you can stop the desktop session first.

### If you only have a busy desktop

Run lumen's mirroring mode against the *host* Hyprland session instead of a
container — that is what the feature is for:

```sh
lumen --hyprland-output <OUTPUT> --browser-origin https://...
```

## Layout

| File             | Purpose                                                    |
| ---------------- | ---------------------------------------------------------- |
| `Dockerfile`     | Arch + Hyprland 0.57, seatd, fonts, browser (commented out) |
| `hyprland.conf`  | Minimal config: no blur/rounding, VFR off                  |
| `entrypoint.sh`  | Starts seatd + Hyprland, records the instance signature     |

## Notes

- The container runs as **root** because libseat session management needs it;
  Hyprland is passed `--i-am-really-stupid` to skip its superuser check. Note
  that `start-hyprland` only forwards arguments after `--` to Hyprland itself.
- Firefox is commented out of the package list to keep the image small; enable
  it if you want an in-container client for manual smoke tests.