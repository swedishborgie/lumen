use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use lumen_web::{Workspace, WorkspaceList};
use serde::Deserialize;

pub(super) struct Desktop(PathBuf);

#[derive(Deserialize)]
struct HyprWorkspace {
    id: i32,
    name: String,
    monitor: String,
    windows: usize,
}

#[derive(Deserialize)]
struct WorkspaceRef {
    id: i32,
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Monitor {
    name: String,
    active_workspace: WorkspaceRef,
    special_workspace: WorkspaceRef,
}

impl Desktop {
    /// Connect to the running Hyprland session's IPC socket, if one is
    /// advertised. Returns `Err` when the environment does not identify a
    /// Hyprland session; callers treat that as "workspace switching off".
    pub(super) fn from_env() -> Result<Self> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").context("missing XDG_RUNTIME_DIR")?;
        let instance = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")?;
        ensure!(
            !instance.is_empty()
                && instance
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_'),
            "invalid Hyprland instance signature"
        );
        Ok(Self(
            PathBuf::from(runtime)
                .join("hypr")
                .join(instance)
                .join(".socket.sock"),
        ))
    }

    fn request(&self, request: &str) -> Result<String> {
        let mut socket = UnixStream::connect(&self.0).context("connect to Hyprland IPC")?;
        socket.set_read_timeout(Some(Duration::from_millis(500)))?;
        socket.set_write_timeout(Some(Duration::from_millis(500)))?;
        socket.write_all(request.as_bytes())?;
        let mut response = String::new();
        socket.take(1024 * 1024).read_to_string(&mut response)?;
        Ok(response)
    }

    fn monitors(&self) -> Result<Vec<Monitor>> {
        serde_json::from_str(&self.request("j/monitors")?).context("read Hyprland monitors")
    }

    fn workspaces(&self) -> Result<Vec<HyprWorkspace>> {
        serde_json::from_str(&self.request("j/workspaces")?).context("read Hyprland workspaces")
    }

    pub(super) fn output_for_space(&self, id: i32) -> Result<String> {
        self.workspaces()?
            .into_iter()
            .find(|w| w.id == id)
            .map(|w| w.monitor)
            .filter(|output| !output.is_empty())
            .context("That space is no longer available")
    }

    pub(super) fn snapshot(&self, output: &str) -> Result<WorkspaceList> {
        let monitors = self.monitors()?;
        let active = monitors
            .iter()
            .find(|m| m.name == output)
            .map(Monitor::visible);
        let mut spaces: Vec<_> = self
            .workspaces()?
            .into_iter()
            .filter(|w| monitors.iter().any(|m| m.name == w.monitor))
            .map(|w| Workspace {
                id: w.id,
                name: w.name,
                monitor: w.monitor,
                windows: w.windows,
            })
            .collect();
        spaces.sort_by_key(|w| (w.id <= 0, w.id));
        Ok(WorkspaceList {
            active,
            workspaces: spaces,
        })
    }

    pub(super) fn reveal(&self, id: i32, output: &str) -> Result<WorkspaceList> {
        let workspaces = self.workspaces()?;
        let workspace = workspaces
            .iter()
            .find(|w| w.id == id && w.monitor == output)
            .context("That space moved or closed. Open Spaces to refresh the list")?;
        let monitors = self.monitors()?;
        let monitor = monitors
            .iter()
            .find(|m| m.name == output)
            .context("That display is no longer available")?;

        // Use the Lua dispatchers Aira already uses for its keyboard shortcuts.
        // Focus the output before revealing a special workspace. Never move a workspace.
        self.dispatch(&format!(
            "hl.dsp.focus({{ monitor = {} }})",
            lua_string(output)
        ))?;
        let monitors = self.monitors()?;
        let monitor = monitors
            .iter()
            .find(|m| m.name == monitor.name)
            .context("That display is no longer available")?;
        if monitor.visible() != id {
            if let Some(special) = monitor.special_workspace.name.strip_prefix("special:") {
                self.toggle_special(special)?;
            } else if monitor.special_workspace.name == "special" {
                self.toggle_special("")?;
            }
            if workspace.name == "special" {
                self.toggle_special("")?;
            } else if let Some(special) = workspace.name.strip_prefix("special:") {
                self.toggle_special(special)?;
            } else if monitor.active_workspace.id != id {
                let name = if id > 0 {
                    id.to_string()
                } else {
                    format!("name:{}", workspace.name)
                };
                self.dispatch(&format!(
                    "hl.dsp.focus({{ workspace = {} }})",
                    lua_string(&name)
                ))?;
            }
        }
        let state = self.snapshot(output)?;
        ensure!(
            state.active == Some(id),
            "Hyprland did not show the selected space"
        );
        Ok(state)
    }

    fn toggle_special(&self, name: &str) -> Result<()> {
        self.dispatch(&format!(
            "hl.dsp.workspace.toggle_special({})",
            lua_string(name)
        ))
    }

    fn dispatch(&self, expression: &str) -> Result<()> {
        let reply = self.request(&format!("/dispatch {expression}"))?;
        ensure!(
            reply.trim() == "ok",
            "Hyprland could not switch to that space"
        );
        Ok(())
    }
}

impl Monitor {
    fn visible(&self) -> i32 {
        if self.special_workspace.id != 0 {
            self.special_workspace.id
        } else {
            self.active_workspace.id
        }
    }
}

// Encode data as literal bytes. Workspace names never become Lua syntax.
//
// Each byte is emitted as a `\ooo` octal escape (Lua's numeric escape form).
// Note: `{byte:03}` would emit *decimal*, which Lua misreads as octal — e.g.
// 'h' (104 decimal) would become \104 = octal 68 = 'D'. The `o` suffix is
// required for correctness.
fn lua_string(value: &str) -> String {
    use std::fmt::Write as _;
    let mut quoted = String::from("\"");
    for byte in value.bytes() {
        let _ = write!(quoted, "\\{byte:03o}");
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lua_string_encodes_plain_ascii() {
        // 'h'=150 'e'=145 'l'=154 'o'=157 in octal, wrapped in quotes.
        assert_eq!(lua_string("hello"), r#""\150\145\154\154\157""#);
    }

    #[test]
    fn lua_string_quotes_and_wraps() {
        // The result is a Lua string literal: wrapped in double quotes.
        let out = lua_string("a\"b");
        assert!(out.starts_with('"') && out.ends_with('"'));
        // The embedded quote (0x22) is escaped as octal, never emitted raw.
        // Only the two wrapping quotes remain; the inner one is \042.
        assert_eq!(out.matches('"').count(), 2);
        assert!(out.contains(r"\042"));
    }

    #[test]
    fn lua_string_escapes_non_ascii_as_octal_bytes() {
        // UTF-8 'é' is 0xC3 0xA9; each byte becomes a \ooo escape.
        let out = lua_string("é");
        assert_eq!(out, r#""\303\251""#);
    }

    #[test]
    fn lua_string_handles_empty_input() {
        assert_eq!(lua_string(""), r#""""#);
    }
}

#[cfg(test)]
mod monitor_tests {
    use super::*;

    fn monitor(active_id: i32, special_id: i32) -> Monitor {
        Monitor {
            name: "DP-1".into(),
            active_workspace: WorkspaceRef {
                id: active_id,
                name: format!("active{active_id}"),
            },
            special_workspace: WorkspaceRef {
                id: special_id,
                name: format!("special{special_id}"),
            },
        }
    }

    #[test]
    fn visible_returns_active_when_no_special() {
        let m = monitor(2, 0);
        assert_eq!(m.visible(), 2);
    }

    #[test]
    fn visible_prefers_special_workspace() {
        // Hyprland reports the special workspace id when one is open.
        let m = monitor(2, 99);
        assert_eq!(m.visible(), 99);
    }

    #[test]
    fn visible_zero_special_is_not_special() {
        // id 0 means "no special workspace open".
        let m = monitor(5, 0);
        assert_eq!(m.visible(), 5);
    }

    #[test]
    fn monitor_deserializes_from_hyprland_json() {
        let json = r#"{
            "name": "HDMI-A-1",
            "activeWorkspace": { "id": 1, "name": "web" },
            "specialWorkspace": { "id": 0, "name": "" }
        }"#;
        let m: Monitor = serde_json::from_str(json).unwrap();
        assert_eq!(m.name, "HDMI-A-1");
        assert_eq!(m.visible(), 1);
    }

    #[test]
    fn hypr_workspace_deserializes() {
        let json = r#"{ "id": 3, "name": "game", "monitor": "DP-1", "windows": 2 }"#;
        let w: HyprWorkspace = serde_json::from_str(json).unwrap();
        assert_eq!(w.id, 3);
        assert_eq!(w.name, "game");
        assert_eq!(w.windows, 2);
    }
}

/// Tests for the Hyprland IPC client against a fake Unix-socket server.
///
/// `Desktop` talks to Hyprland over a Unix socket whose path comes from the
/// environment. We point it at an in-process listener that replies with canned
/// JSON, which exercises the real request/parse/filter/sort logic in `snapshot`
/// and `output_for_space` without a live compositor.
#[cfg(test)]
mod ipc_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::mpsc;

    /// Canned Hyprland `j/monitors` response: two outputs, DP-1 active on ws 2.
    const MONITORS_JSON: &str = r#"[
        { "name": "DP-1",
          "activeWorkspace": { "id": 2, "name": "two" },
          "specialWorkspace": { "id": 0, "name": "" } },
        { "name": "HDMI-A-1",
          "activeWorkspace": { "id": 5, "name": "five" },
          "specialWorkspace": { "id": 0, "name": "" } }
    ]"#;

    /// Canned `j/workspaces` response spanning both monitors plus a stray one
    /// on an unknown output (must be filtered out by snapshot).
    const WORKSPACES_JSON: &str = r#"[
        { "id": 1, "name": "one",   "monitor": "DP-1",    "windows": 0 },
        { "id": 2, "name": "two",   "monitor": "DP-1",    "windows": 3 },
        { "id": 5, "name": "five",  "monitor": "HDMI-A-1", "windows": 1 },
        { "id": -99, "name": "special", "monitor": "DP-1", "windows": 0 },
        { "id": 7, "name": "ghost", "monitor": "NOPE-1",  "windows": 0 }
    ]"#;

    /// Spawn a fake Hyprland IPC server on a temp Unix socket. Returns the
    /// socket path and a join handle for the server thread.
    fn spawn_fake_hyprland(
        monitors: &'static str,
        workspaces: &'static str,
    ) -> (PathBuf, std::thread::JoinHandle<()>) {
        let dir = std::env::temp_dir().join(format!("lumen-fake-hypr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join(format!("socket-{}", rand_suffix()));
        let listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();

        let (shutdown_tx, shutdown_rx) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if shutdown_rx.try_recv().is_ok() {
                    break;
                }
                let mut stream = match stream {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let mut buf = [0u8; 4096];
                let n = match stream.read(&mut buf) {
                    Ok(n) if n > 0 => n,
                    _ => continue,
                };
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let reply = if request.trim() == "j/monitors" {
                    monitors.to_string()
                } else if request.trim() == "j/workspaces" {
                    workspaces.to_string()
                } else if request.starts_with("/dispatch") {
                    "ok".to_string()
                } else {
                    String::new()
                };
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        // Keep shutdown_tx alive for the server's lifetime via a guard leak; the
        // test process exits shortly after, so leaking is fine here.
        std::mem::forget(shutdown_tx);
        (sock_path, handle)
    }

    fn rand_suffix() -> u64 {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64)
            .unwrap_or(0)
    }

    #[test]
    fn snapshot_filters_unknown_monitors_and_sorts_spaces() {
        let (path, _handle) = spawn_fake_hyprland(MONITORS_JSON, WORKSPACES_JSON);
        let desktop = Desktop(path);

        let list = desktop.snapshot("DP-1").unwrap();
        // DP-1 active workspace is id 2.
        assert_eq!(list.active, Some(2));
        // Only workspaces on a known monitor survive; "ghost" on NOPE-1 is dropped.
        let ids: Vec<i32> = list.workspaces.iter().map(|w| w.id).collect();
        assert!(
            !ids.contains(&7),
            "workspace on unknown monitor must be filtered"
        );
        assert!(ids.contains(&1) && ids.contains(&2));
        // Positive ids sort first (ascending), non-positive (special, id<=0) last.
        let first_positive = ids.iter().position(|id| *id > 0).unwrap();
        assert!(
            ids[first_positive..].iter().all(|id| *id > 0) || first_positive == 0,
            "positive ids should precede non-positive: {ids:?}"
        );
        assert_eq!(*ids.last().unwrap(), -99, "special workspace sorts last");
    }

    #[test]
    fn snapshot_reports_active_for_second_monitor() {
        let (path, _handle) = spawn_fake_hyprland(MONITORS_JSON, WORKSPACES_JSON);
        let desktop = Desktop(path);
        let list = desktop.snapshot("HDMI-A-1").unwrap();
        assert_eq!(list.active, Some(5));
        assert!(list
            .workspaces
            .iter()
            .any(|w| w.id == 5 && w.monitor == "HDMI-A-1"));
    }

    #[test]
    fn output_for_space_finds_monitor_and_rejects_missing() {
        let (path, _handle) = spawn_fake_hyprland(MONITORS_JSON, WORKSPACES_JSON);
        let desktop = Desktop(path);
        assert_eq!(desktop.output_for_space(2).unwrap(), "DP-1");
        assert_eq!(desktop.output_for_space(5).unwrap(), "HDMI-A-1");
        // id 7 exists but on NOPE-1; id 999 does not exist at all.
        assert!(desktop.output_for_space(999).is_err());
    }

    #[test]
    fn snapshot_errors_when_socket_is_absent() {
        // Point at a path nothing is listening on → connection error propagates.
        let desktop = Desktop(std::env::temp_dir().join("definitely-not-a-socket"));
        assert!(desktop.snapshot("DP-1").is_err());
    }
}
