use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Instant;

use axum::{
    extract::{
        ws::{Message, WebSocket},
        State, WebSocketUpgrade,
    },
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use lumen_compositor::InputEvent;
use lumen_webrtc::{SessionId, SessionManager};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, Semaphore};
use tokio::time::MissedTickBehavior;

use crate::metrics::{EncoderMetrics, ServerMetrics, SystemMetrics};

#[derive(Clone)]
pub struct DesktopViewer {
    pub access: crate::DesktopAccess,
    pub permit: Arc<Semaphore>,
}

/// Shared state passed to every signaling handler.
#[derive(Clone)]
pub struct SignalingState {
    pub sessions: Arc<SessionManager>,
    /// Forwards browser input events to the compositor seat.
    pub input_tx: mpsc::Sender<InputEvent>,
    /// Notifies the encoder task that a keyframe is needed.
    pub keyframe_flag: Arc<AtomicBool>,
    /// The most recent cursor state JSON, replayed to new sessions on DC open.
    pub last_cursor_json: Arc<tokio::sync::Mutex<Option<Vec<u8>>>>,
    /// The most recent clipboard JSON, replayed to new sessions on DC open.
    pub last_clipboard_json: Arc<tokio::sync::Mutex<Option<Vec<u8>>>>,
    /// Forwards resize requests to the resize coordinator task.
    pub resize_tx: mpsc::Sender<(u32, u32)>,
    /// ICE server configuration served to the browser via `/api/config`.
    pub ice_servers: Vec<crate::types::IceServerConfig>,
    /// Restrict the browser to TURN relay candidates, used for SSH forwarding.
    pub ice_relay_only: bool,
    pub desktop_viewer: Option<DesktopViewer>,
    /// Sender for workspace list/switch requests, when the attached desktop
    /// backend supports them. Named `spaces` because that is the wire-protocol
    /// term the browser uses.
    pub spaces: Option<mpsc::Sender<crate::WorkspaceRequest>>,
    pub https: bool,
    /// Hostname served to the browser via `/api/config` and the PWA manifest.
    pub hostname: String,
    /// Latest encoder metrics. `None` if the encoder has not started yet or
    /// metrics collection is disabled.
    pub encoder_metrics_rx: Option<tokio::sync::watch::Receiver<EncoderMetrics>>,
    /// Latest system metrics (CPU, RAM).
    pub system_metrics_rx: Option<tokio::sync::watch::Receiver<SystemMetrics>>,
    /// Current server capabilities (supported codecs, active codec, fps).
    pub capabilities_rx: tokio::sync::watch::Receiver<crate::types::ServerCapabilities>,
    /// Sender for codec change requests from the browser (codec name string).
    pub codec_tx: Arc<tokio::sync::watch::Sender<String>>,
    /// Sender for FPS change requests from the browser.
    pub fps_tx: Arc<tokio::sync::watch::Sender<f64>>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMessage {
    Offer {
        sdp: String,
    },
    #[allow(dead_code)] // fields populated by serde from browser ICE candidates
    Candidate {
        candidate: String,
        sdp_mid: Option<String>,
        sdp_m_line_index: Option<u32>,
    },
    Resize {
        width: u32,
        height: u32,
    },
    GetSpaces,
    SelectSpace {
        id: i32,
    },
    /// Subscribe or unsubscribe from server-side metrics streaming.
    MetricsSubscription {
        enabled: bool,
    },
    /// Request a server-wide codec or FPS change.
    ///
    /// The server validates the request against supported capabilities and
    /// applies the change if valid.  All existing sessions will need to
    /// reconnect to receive the new codec.
    RequestSettings {
        #[serde(default)]
        codec: Option<String>,
        #[serde(default)]
        fps: Option<f64>,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerMessage {
    Answer {
        sdp: String,
        session_id: String,
    },
    Error {
        message: String,
    },
    /// Server-side metrics snapshot, pushed ~1 Hz to subscribed clients.
    Metrics(ServerMetrics),
    /// Confirmation that the requested settings were applied.
    SettingsApplied {
        codec: String,
        fps: f64,
    },
    Spaces {
        state: crate::WorkspaceList,
        selected: bool,
    },
    SpacesError {
        message: String,
    },
}

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<SignalingState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let permit = if let Some(viewer) = state.desktop_viewer.as_ref() {
        if !viewer.access.allows(&headers, state.https) {
            tracing::warn!("Desktop WebSocket refused: unexpected browser origin");
            return StatusCode::FORBIDDEN.into_response();
        }
        match viewer.permit.clone().try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(_) => return StatusCode::CONFLICT.into_response(),
        }
    } else {
        None
    };
    ws.on_upgrade(move |socket| async move {
        let _permit = permit;
        handle_socket(socket, state).await;
    })
}

/// Returns the ICE server list and server capabilities as a JSON object.
pub async fn config_handler(
    State(state): State<SignalingState>,
) -> axum::response::Json<serde_json::Value> {
    let ice = serde_json::to_value(&state.ice_servers).unwrap_or(serde_json::json!([]));
    let caps = state.capabilities_rx.borrow().clone();
    axum::response::Json(serde_json::json!({
        "iceServers": ice,
        "iceTransportPolicy": if state.ice_relay_only { "relay" } else { "all" },
        "hostname": state.hostname,
        "spaces": state.spaces.is_some(),
        "capabilities": {
            "codecs": caps.supported_codecs,
            "currentCodec": caps.current_codec,
            "fps": caps.fps,
        }
    }))
}

/// Accepts a browser performance sample (a `getStats()` snapshot serialized
/// as JSON) and appends it to the profile JSONL when `LUMEN_PROFILE=1`.
///
/// Always answers 204 so a profiling client never sees errors even when the
/// server-side collector is disabled; samples are simply dropped then.
pub async fn profile_stats_handler(body: String) -> impl IntoResponse {
    crate::profile::collector().record(&body);
    StatusCode::NO_CONTENT
}

/// Returns a dynamically generated PWA manifest with the hostname injected
/// into the app `name` and `short_name` fields.
pub async fn manifest_handler(
    State(state): State<SignalingState>,
) -> axum::response::Response<axum::body::Body> {
    let manifest = serde_json::json!({
        "name": format!("{} - Lumen", state.hostname),
        "short_name": state.hostname,
        "description": "Remote desktop streaming via WebRTC",
        "start_url": "/",
        "display": "standalone",
        "background_color": "#000000",
        "theme_color": "#000000",
        "icons": [
            {
                "src": "images/lumen.svg",
                "sizes": "any",
                "type": "image/svg+xml",
                "purpose": "any maskable"
            },
            {
                "src": "images/logo.png",
                "sizes": "512x512",
                "type": "image/png",
                "purpose": "any maskable"
            }
        ]
    });
    // The builder only fails on an invalid header name/value; both are static
    // here, so this cannot fail at runtime.
    #[allow(clippy::expect_used)]
    let response = axum::response::Response::builder()
        .header("content-type", "application/manifest+json")
        .body(axum::body::Body::from(manifest.to_string()))
        .expect("static header name/value");
    response
}

async fn handle_socket(mut socket: WebSocket, state: SignalingState) {
    tracing::info!("New signaling connection");
    let mut session_id: Option<SessionId> = None;
    let mut metrics_subscribed = false;

    // Metrics ticker fires at ~1 Hz when the browser has the overlay open.
    // MissedTickBehavior::Skip prevents burst catch-up if the handler is busy.
    let mut metrics_ticker = tokio::time::interval(std::time::Duration::from_secs(1));
    metrics_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // Consume the immediate first tick so we don't push metrics before any
    // subscription request arrives.
    metrics_ticker.tick().await;

    loop {
        tokio::select! {
            msg = socket.recv() => {
                let text = match msg {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Close(_))) | None => break,
                    _ => continue,
                };

                let client_msg: ClientMessage = match serde_json::from_str(&text) {
                    Ok(m) => m,
                    Err(e) => {
                        send_error(&mut socket, &e.to_string()).await;
                        continue;
                    }
                };

                match client_msg {
                    ClientMessage::Offer { sdp } => {
                        if state.desktop_viewer.is_some() && session_id.is_some() {
                            send_error(&mut socket, "Reconnect before starting another desktop session").await;
                            continue;
                        }
                        tracing::debug!("SDP offer:\n{}", sdp);
                        match state.sessions.create_session(&sdp).await {
                            Ok((id, answer_sdp)) => {
                                session_id = Some(id.clone());
                                tracing::debug!("Answer SDP:\n{}", answer_sdp);
                                spawn_drive_task(
                                    state.sessions.clone(),
                                    id.clone(),
                                    state.input_tx.clone(),
                                    state.keyframe_flag.clone(),
                                    state.last_cursor_json.clone(),
                                    state.last_clipboard_json.clone(),
                                );
                                let resp = ServerMessage::Answer { sdp: answer_sdp, session_id: id.0 };
                                match serde_json::to_string(&resp) {
                                    Ok(json) => {
                                        let _ = socket.send(Message::Text(json.into())).await;
                                    }
                                    Err(e) => {
                                        tracing::error!(%e, "Failed to serialize SDP answer");
                                    }
                                }
                            }
                            Err(e) => send_error(&mut socket, &e.to_string()).await,
                        }
                    }
                    ClientMessage::Candidate { candidate, .. } => {
                        if let Some(ref id) = session_id {
                            if let Some(session) = state.sessions.get_session(id).await {
                                let mut s = session.lock().await;
                                if let Err(e) = s.add_remote_candidate(&candidate) {
                                    tracing::debug!("Candidate error: {e:#}");
                                }
                            }
                        }
                    }
                    ClientMessage::Resize { width, height } => {
                        if !is_valid_resize(width, height) {
                            tracing::warn!("Rejected invalid resize {}x{}", width, height);
                        } else {
                            let _ = state.resize_tx.try_send((width, height));
                        }
                    }
                    msg @ (ClientMessage::GetSpaces | ClientMessage::SelectSpace { .. }) => {
                        let (Some(spaces), Some(_)) = (&state.spaces, &session_id) else { continue; };
                        let select = match msg {
                            ClientMessage::SelectSpace { id } => Some(id),
                            _ => None,
                        };
                        let (reply, result) = tokio::sync::oneshot::channel();
                        // Error messages are backend-neutral: the attached
                        // desktop may not be Hyprland.
                        let response = if spaces.try_send(crate::WorkspaceRequest { select, reply }).is_ok() {
                            match tokio::time::timeout(std::time::Duration::from_secs(8), result).await {
                                Ok(Ok(Ok(state))) => ServerMessage::Spaces { state, selected: select.is_some() },
                                Ok(Ok(Err(message))) => ServerMessage::SpacesError { message },
                                _ => ServerMessage::SpacesError { message: "The desktop did not respond. Try again.".into() },
                            }
                        } else {
                            ServerMessage::SpacesError { message: "Workspace switching is busy. Try again.".into() }
                        };
                        if let Ok(json) = serde_json::to_string(&response) {
                            let _ = socket.send(Message::Text(json.into())).await;
                        }
                    }
                    ClientMessage::MetricsSubscription { enabled } => {
                        metrics_subscribed = enabled
                            && (state.encoder_metrics_rx.is_some()
                                || state.system_metrics_rx.is_some());
                        tracing::debug!(metrics_subscribed, "Metrics subscription changed");
                    }
                    ClientMessage::RequestSettings { codec, fps } => {
                        let caps = state.capabilities_rx.borrow().clone();
                        match resolve_settings_request(
                            codec.as_deref(),
                            fps,
                            &caps,
                            state.desktop_viewer.is_some(),
                        ) {
                            SettingsOutcome::Applied {
                                codec,
                                fps,
                                codec_requested,
                            } => {
                                if let Some(ref c) = codec_requested {
                                    let _ = state.codec_tx.send(c.clone());
                                }
                                let _ = state.fps_tx.send(fps);
                                let resp = ServerMessage::SettingsApplied { codec, fps };
                                match serde_json::to_string(&resp) {
                                    Ok(json) => {
                                        let _ = socket.send(Message::Text(json.into())).await;
                                    }
                                    Err(e) => {
                                        tracing::error!(%e, "Failed to serialize settings reply");
                                    }
                                }
                            }
                            SettingsOutcome::Rejected(message) => {
                                send_error(&mut socket, &message).await;
                            }
                        }
                    }
                }
            }

            // Push metrics to the browser at ~1 Hz, but only when subscribed.
            _ = metrics_ticker.tick(), if metrics_subscribed => {
                let mut encoder = state.encoder_metrics_rx
                    .as_ref()
                    .map(|rx| rx.borrow().clone())
                    .unwrap_or_default();
                // Drain the latency histograms accumulated since the last push.
                // Only one consumer (this task) drains, so window boundaries are
                // well defined; a second subscriber would simply see an empty
                // window until the next tick.
                if let Some(h) = encoder.encode_hist.as_ref() {
                    encoder.encode_p50_us = h.snapshot().p50_us;
                }
                if let Some(h) = encoder.capture_hist.as_ref() {
                    encoder.capture_p50_us = h.snapshot().p50_us;
                    encoder.capture_p95_us = h.snapshot().p95_us;
                }
                let system = state.system_metrics_rx
                    .as_ref()
                    .map(|rx| rx.borrow().clone())
                    .unwrap_or_default();
                let snapshot = ServerMetrics { encoder, system };
                if let Ok(json) = serde_json::to_string(&ServerMessage::Metrics(snapshot)) {
                    let _ = socket.send(Message::Text(json.into())).await;
                }
            }
        }
    }

    tracing::info!("Signaling connection closed");
    // Remove the session immediately so peer_count drops to zero without waiting
    // for ICE to time out (~20-30s). The drive task will exit on its next iteration
    // when get_session returns None.
    if let Some(ref id) = session_id {
        state.sessions.remove_session(id).await;
    }
}

fn spawn_drive_task(
    sessions: Arc<SessionManager>,
    id: SessionId,
    input_tx: mpsc::Sender<InputEvent>,
    keyframe_flag: Arc<AtomicBool>,
    last_cursor_json: Arc<tokio::sync::Mutex<Option<Vec<u8>>>>,
    last_clipboard_json: Arc<tokio::sync::Mutex<Option<Vec<u8>>>>,
) {
    tokio::spawn(async move {
        // Grab the video notifier once — push_video() fires it every time a new
        // frame is written to str0m, waking this task immediately instead of
        // waiting for the pacer-timeout sleep.  This prevents the fan-out task
        // from piling up multiple frames in str0m before we flush them.
        let video_notify = match sessions.get_session(&id).await {
            Some(s) => s.lock().await.video_notify(),
            None => return,
        };

        let mut cursor_sent = false;
        let mut clipboard_sent = false;
        loop {
            let session = match sessions.get_session(&id).await {
                Some(s) => s,
                None => break,
            };
            let (state, input_events, kf_requested, dc_open, next_wakeup) = {
                let mut s = session.lock().await;
                let (drive_state, next_wakeup) = match s.drive().await {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::debug!("Session drive error: {e:#}");
                        break;
                    }
                };
                let events = s.drain_input_events();
                let kf = s.keyframe_requested;
                if kf {
                    s.keyframe_requested = false;
                }
                let dc_open = s.is_dc_open();
                (drive_state, events, kf, dc_open, next_wakeup)
            };

            // Forward input events to compositor (best-effort, don't block).
            for ev in input_events {
                let _ = input_tx.try_send(ev);
            }

            // Signal encoder to produce a keyframe.
            if kf_requested {
                keyframe_flag.store(true, Ordering::Relaxed);
            }

            // Replay last cursor and clipboard state once when the data channel first opens.
            if dc_open && !cursor_sent {
                cursor_sent = true;
                keyframe_flag.store(true, Ordering::Relaxed);
                if let Some(cursor_json) = last_cursor_json.lock().await.clone() {
                    if let Some(session) = sessions.get_session(&id).await {
                        session.lock().await.push_dc_message(cursor_json);
                    }
                }
            }

            if dc_open && !clipboard_sent {
                clipboard_sent = true;
                if let Some(clipboard_json) = last_clipboard_json.lock().await.clone() {
                    if let Some(session) = sessions.get_session(&id).await {
                        session.lock().await.push_dc_message(clipboard_json);
                    }
                }
            }

            if state == lumen_webrtc::SessionState::Closed {
                tracing::info!("WebRTC peer disconnected");
                break;
            }

            // Sleep until str0m's next deadline OR until push_video signals that
            // new data is queued — whichever comes first.  The notify path means
            // we flush the pacer immediately on every new frame instead of waiting
            // for the timeout, which eliminates the burst that confuses Firefox.
            let sleep_dur = next_wakeup
                .saturating_duration_since(Instant::now())
                .min(std::time::Duration::from_millis(5));
            tokio::select! {
                _ = tokio::time::sleep(sleep_dur) => {}
                _ = video_notify.notified() => {}
            }
        }
        // Release any keys the peer was holding when it disconnected, so they
        // don't stay stuck at the compositor level after an abrupt disconnect.
        if let Some(session) = sessions.get_session(&id).await {
            for ev in session.lock().await.take_pressed_keys() {
                let _ = input_tx.try_send(ev);
            }
        }
        // Always clean up — whether the peer disconnected cleanly, the drive
        // task errored, or the session was already removed externally.
        sessions.remove_session(&id).await;
    });
}

async fn send_error(socket: &mut WebSocket, message: &str) {
    let msg = ServerMessage::Error {
        message: message.to_string(),
    };
    // Serializing this fixed-shape error struct is infallible; if it ever
    // isn't, there is nothing useful left to send — just log and close.
    match serde_json::to_string(&msg) {
        Ok(json) => {
            let _ = socket.send(Message::Text(json.into())).await;
        }
        Err(e) => tracing::error!(%e, "Failed to serialize error message"),
    }
}

/// Maximum supported resolution edge, in pixels.
const MAX_RESOLUTION_EDGE: u32 = 4096;

/// Whether a requested resize is acceptable.
///
/// Both dimensions must be non-zero, even (H.264 requires even dimensions for
/// the chroma subsampling used), and no larger than [`MAX_RESOLUTION_EDGE`].
pub(crate) fn is_valid_resize(width: u32, height: u32) -> bool {
    width != 0
        && height != 0
        && width.is_multiple_of(2)
        && height.is_multiple_of(2)
        && width <= MAX_RESOLUTION_EDGE
        && height <= MAX_RESOLUTION_EDGE
}

/// Outcome of validating a browser `RequestSettings` message against the
/// server's current capabilities.
#[derive(Debug, PartialEq)]
pub(crate) enum SettingsOutcome {
    /// Both requested values were accepted. `codec`/`fps` are the effective
    /// values to report back; `codec_requested` is `Some` only when the client
    /// actually asked to switch codec (so the caller knows whether to push it
    /// to the encoder).
    Applied {
        codec: String,
        fps: f64,
        codec_requested: Option<String>,
    },
    /// At least one value was rejected; carries a browser-facing message.
    Rejected(String),
}

/// Validate a `RequestSettings { codec, fps }` against `caps`.
///
/// Pure decision logic extracted from the signaling WebSocket loop so it can be
/// unit-tested without a live connection. The caller is responsible for the
/// side effects (sending the accepted codec/fps to the encoder) when the result
/// is [`SettingsOutcome::Applied`].
///
/// `desktop_viewer` tightens the FPS ceiling: a streamed remote desktop caps at
/// 60 FPS, while a local nested compositor may run up to 240.
pub(crate) fn resolve_settings_request(
    codec: Option<&str>,
    fps: Option<f64>,
    caps: &crate::types::ServerCapabilities,
    desktop_viewer: bool,
) -> SettingsOutcome {
    let mut applied_codec = caps.current_codec.clone();
    let mut applied_fps = caps.fps;
    let mut err: Option<String> = None;

    if let Some(c) = codec {
        if caps.supported_codecs.iter().any(|s| s == c) {
            applied_codec = c.to_string();
        } else {
            err = Some(format!(
                "Unsupported codec '{c}'; supported: {}",
                caps.supported_codecs.join(", ")
            ));
        }
    }
    if let Some(f) = fps {
        let max = if desktop_viewer { 60.0 } else { 240.0 };
        if f >= 1.0 && f <= max {
            applied_fps = f;
        } else {
            err = Some(format!("FPS must be between 1 and {max}, got {f}"));
        }
    }

    match err {
        Some(message) => SettingsOutcome::Rejected(message),
        None => SettingsOutcome::Applied {
            codec: applied_codec,
            fps: applied_fps,
            codec_requested: codec.map(str::to_string),
        },
    }
}

#[cfg(test)]
// Test code may use unwrap/expect freely — a failed assertion should panic.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn accepts_common_resolutions() {
        assert!(is_valid_resize(1920, 1080));
        assert!(is_valid_resize(3840, 2160));
        assert!(is_valid_resize(1280, 720));
        assert!(is_valid_resize(2, 2));
    }

    #[test]
    fn rejects_zero_dimensions() {
        assert!(!is_valid_resize(0, 1080));
        assert!(!is_valid_resize(1920, 0));
        assert!(!is_valid_resize(0, 0));
    }

    #[test]
    fn rejects_odd_dimensions() {
        // H.264 chroma subsampling needs even dimensions.
        assert!(!is_valid_resize(1921, 1080));
        assert!(!is_valid_resize(1920, 1081));
        assert!(!is_valid_resize(3, 5));
    }

    #[test]
    fn rejects_oversized_dimensions() {
        assert!(!is_valid_resize(4097, 1080));
        assert!(!is_valid_resize(1920, 8192));
        assert!(is_valid_resize(4096, 4096)); // boundary is accepted
    }

    fn caps() -> crate::types::ServerCapabilities {
        crate::types::ServerCapabilities {
            supported_codecs: vec!["h264".into(), "vp9".into()],
            current_codec: "h264".into(),
            fps: 30.0,
        }
    }

    #[test]
    fn settings_request_accepts_supported_codec_and_fps() {
        let out = resolve_settings_request(Some("vp9"), Some(60.0), &caps(), false);
        assert_eq!(
            out,
            SettingsOutcome::Applied {
                codec: "vp9".into(),
                fps: 60.0,
                codec_requested: Some("vp9".into()),
            }
        );
    }

    #[test]
    fn settings_request_rejects_unsupported_codec() {
        let out = resolve_settings_request(Some("av1"), None, &caps(), false);
        match out {
            SettingsOutcome::Rejected(msg) => {
                assert!(msg.contains("av1"), "message names the codec: {msg}");
                assert!(
                    msg.contains("h264"),
                    "message lists supported codecs: {msg}"
                );
            }
            other => panic!("expected Rejected, got {other:?}"),
        }
    }

    #[test]
    fn settings_request_rejects_out_of_range_fps() {
        // Below minimum.
        assert!(matches!(
            resolve_settings_request(None, Some(0.5), &caps(), false),
            SettingsOutcome::Rejected(_)
        ));
        // Above the local (non-desktop) ceiling of 240.
        assert!(matches!(
            resolve_settings_request(None, Some(241.0), &caps(), false),
            SettingsOutcome::Rejected(_)
        ));
        // Boundaries are accepted.
        assert!(matches!(
            resolve_settings_request(None, Some(1.0), &caps(), false),
            SettingsOutcome::Applied { .. }
        ));
        assert!(matches!(
            resolve_settings_request(None, Some(240.0), &caps(), false),
            SettingsOutcome::Applied { .. }
        ));
    }

    #[test]
    fn settings_request_desktop_viewer_caps_fps_at_60() {
        // 120 FPS is fine locally but rejected for a streamed desktop viewer.
        assert!(matches!(
            resolve_settings_request(None, Some(120.0), &caps(), false),
            SettingsOutcome::Applied { .. }
        ));
        let out = resolve_settings_request(None, Some(120.0), &caps(), true);
        match out {
            SettingsOutcome::Rejected(msg) => assert!(msg.contains("60"), "{msg}"),
            other => panic!("expected Rejected under desktop viewer, got {other:?}"),
        }
        // 60 is the accepted ceiling for a desktop viewer.
        assert!(matches!(
            resolve_settings_request(None, Some(60.0), &caps(), true),
            SettingsOutcome::Applied { fps: 60.0, .. }
        ));
    }

    #[test]
    fn settings_request_no_fields_keeps_current_values() {
        // Neither codec nor fps requested → report current capabilities, and
        // codec_requested is None so the encoder is not poked.
        let out = resolve_settings_request(None, None, &caps(), false);
        assert_eq!(
            out,
            SettingsOutcome::Applied {
                codec: "h264".into(),
                fps: 30.0,
                codec_requested: None,
            }
        );
    }

    #[test]
    fn settings_request_reports_error_when_both_invalid() {
        // Codec error is recorded first; fps error overwrites it (last wins),
        // matching the original inline behavior. Either way it's Rejected.
        let out = resolve_settings_request(Some("av1"), Some(0.0), &caps(), false);
        assert!(matches!(out, SettingsOutcome::Rejected(_)));
    }

    #[test]
    fn client_message_deserializes_offer() {
        let json = r#"{"type":"offer","sdp":"v=0\r\n..."}"#;
        let msg: ClientMessage = serde_json::from_str(json).unwrap();
        match msg {
            ClientMessage::Offer { sdp } => assert!(sdp.starts_with("v=0")),
            other => panic!("expected Offer, got {other:?}"),
        }
    }

    #[test]
    fn client_message_resize_parses() {
        let json = r#"{"type":"resize","width":1920,"height":1080}"#;
        let msg: ClientMessage = serde_json::from_str(json).unwrap();
        match msg {
            ClientMessage::Resize { width, height } => {
                assert_eq!(width, 1920);
                assert_eq!(height, 1080);
            }
            other => panic!("expected Resize, got {other:?}"),
        }
    }

    #[test]
    fn client_message_metrics_subscription_defaults() {
        // `enabled` has no serde default in the enum; provide it explicitly.
        let json = r#"{"type":"metrics_subscription","enabled":true}"#;
        let msg: ClientMessage = serde_json::from_str(json).unwrap();
        assert!(matches!(
            msg,
            ClientMessage::MetricsSubscription { enabled: true }
        ));
    }

    #[test]
    fn server_message_error_serializes() {
        let msg = ServerMessage::Error {
            message: "boom".into(),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains(r#""type":"error""#));
        assert!(json.contains("boom"));
    }

    #[test]
    fn server_message_settings_applied_serializes() {
        let msg = ServerMessage::SettingsApplied {
            codec: "h264".into(),
            fps: 60.0,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains(r#""type":"settings_applied""#));
        assert!(json.contains("60"));
    }

    #[test]
    fn unknown_client_message_is_rejected() {
        let json = r#"{"type":"not_a_message"}"#;
        assert!(serde_json::from_str::<ClientMessage>(json).is_err());
    }
}

/// Build a minimal [`SignalingState`] for handler tests.
#[cfg(test)]
fn test_signaling_state() -> SignalingState {
    let (input_tx, _input_rx) = mpsc::channel(8);
    let (resize_tx, _resize_rx) = mpsc::channel(8);
    let (_cap_tx, cap_rx) =
        tokio::sync::watch::channel(crate::types::ServerCapabilities::default());
    let (codec_tx_inner, _codec_rx) = tokio::sync::watch::channel("h264".to_string());
    let (fps_tx_inner, _fps_rx) = tokio::sync::watch::channel(30.0);
    SignalingState {
        sessions: lumen_webrtc::SessionManager::new(lumen_webrtc::SessionConfig::default()),
        input_tx,
        keyframe_flag: Arc::new(AtomicBool::new(false)),
        last_cursor_json: Arc::new(tokio::sync::Mutex::new(None)),
        last_clipboard_json: Arc::new(tokio::sync::Mutex::new(None)),
        resize_tx,
        ice_servers: vec![crate::types::IceServerConfig {
            urls: "stun:stun.example.com:3478".into(),
            username: None,
            credential: None,
        }],
        ice_relay_only: false,
        desktop_viewer: None,
        spaces: None,
        https: false,
        hostname: "testhost".into(),
        encoder_metrics_rx: None,
        system_metrics_rx: None,
        capabilities_rx: cap_rx,
        codec_tx: Arc::new(codec_tx_inner),
        fps_tx: Arc::new(fps_tx_inner),
    }
}

#[cfg(test)]
// Test code may use unwrap/expect freely — a failed assertion should panic.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod handler_tests {
    // IntoResponse is already in scope via `use super::*` (the handlers' return
    // types pull it in); no separate import needed here.
    use super::*;

    #[tokio::test]
    async fn config_handler_reports_ice_and_capabilities() {
        let state = test_signaling_state();
        let resp = config_handler(axum::extract::State(state)).await;
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_response().into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["hostname"], "testhost");
        assert_eq!(body["iceTransportPolicy"], "all");
        assert!(body["iceServers"].is_array());
        assert_eq!(body["capabilities"]["currentCodec"], "h264");
        assert!((body["capabilities"]["fps"].as_f64().unwrap() - 30.0).abs() < f64::EPSILON);
    }

    #[tokio::test]
    async fn manifest_handler_injects_hostname() {
        let state = test_signaling_state();
        let resp = manifest_handler(axum::extract::State(state)).await;
        let body: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 4096).await.unwrap())
                .unwrap();
        assert_eq!(body["name"], "testhost - Lumen");
        assert_eq!(body["short_name"], "testhost");
    }
}
