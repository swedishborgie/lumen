use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::Result;
use bytes::Bytes;
use tokio::sync::Mutex;

use crate::session::WebRtcSession;
use crate::types::{SessionConfig, SessionId};
use crate::ws_session::WsSession;

/// One live peer session, regardless of transport.
///
/// The fan-out tasks (`src/tasks.rs`) and the signaling drive loop only ever
/// see this handle, so adding a transport never touches their code paths.
#[derive(Clone)]
pub enum SessionHandle {
    /// WebRTC session over str0m (UDP/SRTP + data channel).
    WebRtc(Arc<Mutex<WebRtcSession>>),
    /// WebSocket fallback session (TCP, framed media, JSON input).
    Ws(Arc<WsSession>),
}

impl SessionHandle {
    /// Push one encoded frame to this peer. Returns `false` when the frame
    /// was dropped due to transport backpressure (the caller should force a
    /// keyframe so the peer can resync).
    ///
    /// Async because the WebRTC variant must take the session's async mutex —
    /// blocking locks are forbidden inside tokio worker threads.
    pub async fn push_video(&self, frame: &lumen_encode::EncodedFrame) -> bool {
        match self {
            Self::WebRtc(s) => s.lock().await.push_video(frame).is_ok(),
            Self::Ws(s) => s.push_video(frame),
        }
    }

    /// Push one Opus packet to this peer.
    pub async fn push_audio(&self, packet: &lumen_audio::OpusPacket) {
        match self {
            Self::WebRtc(s) => {
                let mut s = s.lock().await;
                if let Err(e) = s.push_audio(packet) {
                    tracing::debug!("Audio push error: {e:#}");
                }
            }
            Self::Ws(s) => s.push_audio(packet),
        }
    }

    /// Queue a data-channel-style JSON message (cursor, clipboard, haptic).
    pub async fn push_control_message(&self, data: Vec<u8>) {
        match self {
            Self::WebRtc(s) => s.lock().await.push_dc_message(data),
            Self::Ws(s) => s.push_control_message(Bytes::from(data)),
        }
    }

    /// Wake the transport's drive loop (used after queuing control messages).
    pub async fn wake(&self) {
        match self {
            // WebRTC: str0m output is only polled by the drive task; notify it
            // so queued `pending_dc_out` messages flush without waiting for the
            // next tick. Async lock because this may run in a tokio worker.
            Self::WebRtc(s) => s.lock().await.video_notify().notify_one(),
            Self::Ws(s) => s.wake(),
        }
    }

    /// Drain input events received from the browser (both transports parse
    /// the same JSON schema).
    pub async fn drain_input_events(&self) -> Vec<lumen_compositor::InputEvent> {
        match self {
            Self::WebRtc(s) => s.lock().await.drain_input_events(),
            Self::Ws(s) => s.drain_input_events(),
        }
    }

    /// Synthetic key-release events for keys still held down, called when a
    /// session ends so the compositor never sees stuck keys.
    pub async fn take_pressed_keys(&self) -> Vec<lumen_compositor::InputEvent> {
        match self {
            Self::WebRtc(s) => s.lock().await.take_pressed_keys(),
            Self::Ws(s) => s.take_pressed_keys(),
        }
    }

    /// Transport discriminator, for logging and metrics.
    pub fn transport(&self) -> &'static str {
        match self {
            Self::WebRtc(_) => "webrtc",
            Self::Ws(_) => "websocket",
        }
    }
}

/// Manages multiple concurrent peer sessions across all transports.
pub struct SessionManager {
    config: SessionConfig,
    sessions: Arc<Mutex<HashMap<SessionId, SessionHandle>>>,
    /// Number of currently active sessions. Updated atomically so the encoder
    /// task can check cheaply without blocking on the async mutex.
    peer_count: Arc<AtomicUsize>,
}

impl SessionManager {
    pub fn new(config: SessionConfig) -> Arc<Self> {
        Arc::new(Self {
            config,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            peer_count: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// A cheaply-cloneable handle to the live peer count.
    /// The encoder task uses this to skip encoding when no one is watching.
    pub fn peer_count(&self) -> Arc<AtomicUsize> {
        self.peer_count.clone()
    }

    /// Accept a browser SDP offer, create a new WebRTC session, and return the
    /// answer SDP alongside a session ID for subsequent signaling messages.
    pub async fn create_session(&self, offer_sdp: &str) -> Result<(SessionId, String)> {
        let (session, answer_sdp) = WebRtcSession::new(self.config.clone(), offer_sdp).await?;
        let id = SessionId::new();
        let session = Arc::new(Mutex::new(session));
        self.sessions.lock().await.insert(id.clone(), SessionHandle::WebRtc(session));
        self.peer_count.fetch_add(1, Ordering::Relaxed);
        Ok((id, answer_sdp))
    }

    /// Register a WebSocket fallback session. The peer count increments here:
    /// the caller only invokes this once the media stream socket is actually
    /// open, so we never encode for a client that never connects.
    pub async fn create_ws_session(&self) -> (SessionId, Arc<WsSession>) {
        let id = SessionId::new();
        let session = WsSession::new();
        self.sessions
            .lock()
            .await
            .insert(id.clone(), SessionHandle::Ws(Arc::clone(&session)));
        self.peer_count.fetch_add(1, Ordering::Relaxed);
        (id, session)
    }

    /// Look up a session by ID.
    pub async fn get_session(&self, id: &SessionId) -> Option<SessionHandle> {
        self.sessions.lock().await.get(id).cloned()
    }

    /// The WebRTC session for an ID, if the session uses that transport.
    pub async fn get_webrtc_session(
        &self,
        id: &SessionId,
    ) -> Option<Arc<Mutex<WebRtcSession>>> {
        match self.sessions.lock().await.get(id)? {
            SessionHandle::WebRtc(s) => Some(Arc::clone(s)),
            SessionHandle::Ws(_) => None,
        }
    }

    pub async fn remove_session(&self, id: &SessionId) {
        let removed = self.sessions.lock().await.remove(id).is_some();
        if removed {
            let new_count = self.peer_count.fetch_sub(1, Ordering::Relaxed) - 1;
            tracing::info!(peer_count = new_count, "Session removed");
        }
    }

    /// Return all active sessions (for media fan-out).
    pub async fn all_sessions(&self) -> Vec<SessionHandle> {
        self.sessions.lock().await.values().cloned().collect()
    }

    /// Send a data-channel-style message to every connected session.
    pub async fn broadcast_control_message(&self, data: Vec<u8>) {
        // Snapshot the handles first and release the map lock before touching
        // individual sessions. Locking a session while holding the map lock
        // would invert the order used everywhere else (drive loop: session
        // lock → get_session), risking deadlock.
        let sessions = self.sessions.lock().await.values().cloned().collect::<Vec<_>>();
        for session in sessions {
            session.push_control_message(data.clone()).await;
            session.wake().await;
        }
    }
}

#[cfg(test)]
// Test code may use unwrap/expect freely — a failed assertion should panic.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn peer_count_starts_at_zero() {
        let mgr = SessionManager::new(SessionConfig::default());
        assert_eq!(mgr.peer_count().load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn peer_count_handle_is_shared_and_cloneable() {
        let mgr = SessionManager::new(SessionConfig::default());
        let handle = mgr.peer_count();
        // The encoder task uses this handle; cloning must not create a new counter.
        let handle2 = handle.clone();
        handle.fetch_add(1, Ordering::Relaxed);
        assert_eq!(handle2.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn all_sessions_empty_initially() {
        let mgr = SessionManager::new(SessionConfig::default());
        assert!(mgr.all_sessions().await.is_empty());
    }

    #[tokio::test]
    async fn get_session_returns_none_for_unknown_id() {
        let mgr = SessionManager::new(SessionConfig::default());
        assert!(mgr.get_session(&SessionId::new()).await.is_none());
    }

    #[tokio::test]
    async fn remove_session_is_idempotent() {
        let mgr = SessionManager::new(SessionConfig::default());
        let id = SessionId::new();
        // Removing a non-existent session must not panic or underflow peer_count.
        mgr.remove_session(&id).await;
        mgr.remove_session(&id).await;
        assert_eq!(mgr.peer_count().load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn ws_session_registration_updates_peer_count() {
        let mgr = SessionManager::new(SessionConfig::default());
        let (id, session) = mgr.create_ws_session().await;
        assert_eq!(mgr.peer_count().load(Ordering::Relaxed), 1);
        assert!(mgr.get_session(&id).await.is_some());
        // WS sessions are not WebRTC sessions.
        assert!(mgr.get_webrtc_session(&id).await.is_none());
        mgr.remove_session(&id).await;
        assert_eq!(mgr.peer_count().load(Ordering::Relaxed), 0);
        let _ = session;
    }

    #[tokio::test]
    async fn broadcast_reaches_ws_sessions() {
        let mgr = SessionManager::new(SessionConfig::default());
        let (id, session) = mgr.create_ws_session().await;
        mgr.broadcast_control_message(b"{\"type\":\"cursor_update\"}".to_vec())
            .await;
        // Control messages land in the same queue as media frames.
        assert!(!session.drain_frames().is_empty());
        mgr.remove_session(&id).await;
    }

    #[tokio::test]
    async fn handle_transport_discriminator() {
        let mgr = SessionManager::new(SessionConfig::default());
        let (id, _session) = mgr.create_ws_session().await;
        let handle = mgr.get_session(&id).await.unwrap();
        assert_eq!(handle.transport(), "websocket");
        mgr.remove_session(&id).await;
    }
}
