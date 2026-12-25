//! Wire types for the workspace (Spaces) picker.
//!
//! These structures are part of the browser protocol: `Workspace` and
//! `WorkspaceList` are serialised to clients, and a viewer's request arrives
//! as a message that the signaling layer turns into a [`WorkspaceRequest`].
//! They are backend-neutral on purpose — the attached desktop decides what a
//! workspace means. Today only Hyprland implements them (see `src/hyprland/`);
//! a future backend can populate the same shapes without protocol changes.

/// One workspace of the desktop being mirrored — not a virtual desktop that
/// lumen creates.
#[derive(Debug, serde::Serialize)]
pub struct Workspace {
    pub id: i32,
    pub name: String,
    pub monitor: String,
    pub windows: usize,
}

/// The available workspaces and the one currently visible in the stream.
#[derive(Debug, serde::Serialize)]
pub struct WorkspaceList {
    pub active: Option<i32>,
    /// Serialised as `"spaces"` for protocol compatibility with the browser.
    #[serde(rename = "spaces")]
    pub workspaces: Vec<Workspace>,
}

/// Command sent from an authenticated viewer to the attached desktop, asking
/// it to list or switch to a workspace. The signaling layer forwards one of
/// these over an mpsc channel; the desktop backend answers through `reply`.
pub struct WorkspaceRequest {
    /// `None` lists the workspaces; `Some(id)` switches to that workspace.
    pub select: Option<i32>,
    /// Carries the list on success, or a user-facing error message. The error
    /// string is shown verbatim in the browser, so it must not name a backend
    /// unless the backend really produced it.
    pub reply: tokio::sync::oneshot::Sender<Result<WorkspaceList, String>>,
}

#[cfg(test)]
// Test code may use unwrap/expect freely — a failed assertion should panic.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn workspace_list_serializes_with_spaces_key() {
        let list = WorkspaceList {
            active: Some(1),
            workspaces: vec![Workspace {
                id: 1,
                name: "web".into(),
                monitor: "DP-1".into(),
                windows: 3,
            }],
        };
        let json = serde_json::to_string(&list).unwrap();
        // The browser protocol expects "spaces", not "workspaces".
        assert!(json.contains(r#""spaces":["#));
        assert!(!json.contains(r#""workspaces":"#));
        assert!(json.contains(r#""name":"web""#));
    }

    #[test]
    fn workspace_list_active_none_serializes() {
        let list = WorkspaceList {
            active: None,
            workspaces: vec![],
        };
        let json = serde_json::to_string(&list).unwrap();
        assert!(json.contains(r#""active":null"#));
    }
}
