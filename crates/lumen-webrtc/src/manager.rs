use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::Result;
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
    /// WebSocket fallback session, negotiated but not yet claimed by its
    /// media socket. Not counted toward `peer_count` until [`Self::claim`].
    WsPending(Arc<WsSession>),
    /// WebSocket fallback session whose media socket is open and streaming.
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
            // Pending sessions have no stream task yet; queueing is harmless
            // (frames drain when the socket opens or the session is reaped).
            Self::WsPending(s) | Self::Ws(s) => s.push_video(frame),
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
            Self::WsPending(s) | Self::Ws(s) => s.push_audio(packet),
        }
    }

    /// Queue a data-channel-style JSON message (cursor, clipboard, haptic).
    pub async fn push_control_message(&self, data: Vec<u8>) {
        match self {
            Self::WebRtc(s) => s.lock().await.push_dc_message(data),
            Self::WsPending(s) | Self::Ws(s) => s.push_control_message(data),
        }
    }

    /// Wake the transport's drive loop (used after queuing control messages).
    pub async fn wake(&self) {
        match self {
            // WebRTC: str0m output is only polled by the drive task; notify it
            // so queued `pending_dc_out` messages flush without waiting for the
            // next tick. Async lock because this may run in a tokio worker.
            Self::WebRtc(s) => s.lock().await.video_notify().notify_one(),
            Self::WsPending(s) | Self::Ws(s) => s.wake(),
        }
    }

    /// Drain input events received from the browser (both transports parse
    /// the same JSON schema).
    pub async fn drain_input_events(&self) -> Vec<lumen_compositor::InputEvent> {
        match self {
            Self::WebRtc(s) => s.lock().await.drain_input_events(),
            Self::WsPending(s) | Self::Ws(s) => s.drain_input_events().await,
        }
    }

    /// Synthetic key-release events for keys still held down, called when a
    /// session ends so the compositor never sees stuck keys.
    pub async fn take_pressed_keys(&self) -> Vec<lumen_compositor::InputEvent> {
        match self {
            Self::WebRtc(s) => s.lock().await.take_pressed_keys(),
            Self::WsPending(s) | Self::Ws(s) => s.take_pressed_keys().await,
        }
    }

    /// Transport discriminator, for logging and metrics.
    pub fn transport(&self) -> &'static str {
        match self {
            Self::WebRtc(_) => "webrtc",
            Self::WsPending(_) | Self::Ws(_) => "websocket",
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
        self.sessions
            .lock()
            .await
            .insert(id.clone(), SessionHandle::WebRtc(session));
        self.peer_count.fetch_add(1, Ordering::Relaxed);
        Ok((id, answer_sdp))
    }

    /// Register a WebSocket fallback session in the *pending* state: it does
    /// not increment `peer_count` until its media socket opens and calls
    /// [`SessionManager::claim_ws_session`], so a client that negotiates but
    /// never connects
    /// never causes encoding. Pending sessions are reaped by [`Self::expire_pending`].
    pub async fn create_ws_session(&self) -> (SessionId, Arc<WsSession>) {
        let id = SessionId::new();
        let session = WsSession::new();
        self.sessions
            .lock()
            .await
            .insert(id.clone(), SessionHandle::WsPending(Arc::clone(&session)));
        (id, session)
    }

    /// Claim a WS session once its media socket opens: transitions it from
    /// `WsPending` to `Ws` and increments the shared peer count, so encoding
    /// only happens for clients that actually connected. Returns the session,
    /// or `None` when the ID is unknown or already claimed/streaming (a
    /// duplicate stream connection is rejected rather than double-counted).
    pub async fn claim_ws_session(&self, id: &SessionId) -> Option<Arc<WsSession>> {
        let mut map = self.sessions.lock().await;
        let claimed = match map.get_mut(id) {
            Some(SessionHandle::WsPending(s)) => {
                let session = Arc::clone(s);
                *map.get_mut(id)? = SessionHandle::Ws(Arc::clone(&session));
                Some(session)
            }
            _ => None,
        }?;
        self.peer_count.fetch_add(1, Ordering::Relaxed);
        Some(claimed)
    }

    /// Reap WS sessions that were negotiated but never claimed by a media
    /// socket within `ttl`. Returns the removed IDs so callers can log them.
    /// Pending sessions never incremented the peer count, so no decrement is
    /// needed. WebRTC and claimed WS sessions are unaffected: they are torn
    /// down by their drive task, stream task, or signaling close.
    pub async fn expire_pending(&self, ttl: std::time::Duration) -> Vec<SessionId> {
        let now = std::time::Instant::now();
        let mut map = self.sessions.lock().await;
        let expired: Vec<SessionId> = map
            .iter()
            .filter(|(_, h)| {
                matches!(h, SessionHandle::WsPending(s) if now.saturating_duration_since(s.created_at()) >= ttl)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in &expired {
            map.remove(id);
        }
        expired
    }

    /// Look up a session by ID.
    pub async fn get_session(&self, id: &SessionId) -> Option<SessionHandle> {
        self.sessions.lock().await.get(id).cloned()
    }

    /// True when at least one session (any transport) is registered. Used to
    /// gate transport-agnostic requests (e.g. workspace switching) without
    /// depending on a particular session ID being tracked.
    pub async fn has_session(&self) -> bool {
        !self.sessions.lock().await.is_empty()
    }

    /// The WebRTC session for an ID, if the session uses that transport.
    pub async fn get_webrtc_session(&self, id: &SessionId) -> Option<Arc<Mutex<WebRtcSession>>> {
        match self.sessions.lock().await.get(id)? {
            SessionHandle::WebRtc(s) => Some(Arc::clone(s)),
            _ => None,
        }
    }

    pub async fn remove_session(&self, id: &SessionId) {
        // Only claimed sessions (WebRTC or streaming WS) hold a peer-count slot.
        let counted = matches!(
            self.sessions.lock().await.get(id),
            Some(SessionHandle::WebRtc(_)) | Some(SessionHandle::Ws(_))
        );
        let removed = self.sessions.lock().await.remove(id).is_some();
        if removed && counted {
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
        let sessions = self
            .sessions
            .lock()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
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
    async fn has_session_tracks_ws_sessions_without_peer_count() {
        let mgr = SessionManager::new(SessionConfig::default());
        assert!(!mgr.has_session().await);
        // A pending WS session counts as "a session exists" for transport-
        // agnostic gates (workspace switching) even before its media socket
        // opens — but it must not increment peer_count.
        let (id, _session) = mgr.create_ws_session().await;
        assert!(mgr.has_session().await);
        assert_eq!(mgr.peer_count().load(Ordering::Relaxed), 0);
        mgr.remove_session(&id).await;
        assert!(!mgr.has_session().await);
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
    async fn ws_pending_sessions_do_not_count_until_claimed() {
        let mgr = SessionManager::new(SessionConfig::default());
        let (id, _session) = mgr.create_ws_session().await;
        // Negotiation alone must not make the encoder run.
        assert_eq!(mgr.peer_count().load(Ordering::Relaxed), 0);
        assert!(mgr.get_session(&id).await.is_some());
        // WS sessions are not WebRTC sessions.
        assert!(mgr.get_webrtc_session(&id).await.is_none());

        // Claiming (media socket opens) increments exactly once…
        let claimed = mgr.claim_ws_session(&id).await;
        assert!(claimed.is_some());
        assert_eq!(mgr.peer_count().load(Ordering::Relaxed), 1);
        // …and a second claim is rejected (no double count).
        assert!(mgr.claim_ws_session(&id).await.is_none());
        assert_eq!(mgr.peer_count().load(Ordering::Relaxed), 1);

        mgr.remove_session(&id).await;
        assert_eq!(mgr.peer_count().load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn removing_unclaimed_pending_session_never_underflows() {
        let mgr = SessionManager::new(SessionConfig::default());
        let (id, _session) = mgr.create_ws_session().await;
        // Never claimed → removal must not decrement a counter it never added.
        mgr.remove_session(&id).await;
        assert_eq!(mgr.peer_count().load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn expire_pending_removes_only_unclaimed_sessions() {
        let mgr = SessionManager::new(SessionConfig::default());
        let (old_id, _old) = mgr.create_ws_session().await;
        // Age the session past any sane TTL by manipulating its clock source:
        // WsSession stores a monotonic Instant, so instead of sleeping we
        // simply use a zero TTL for "everything pending is expired".
        let expired = mgr.expire_pending(std::time::Duration::ZERO).await;
        assert_eq!(expired, vec![old_id.clone()]);
        assert!(mgr.get_session(&old_id).await.is_none());

        // A claimed session survives expiry regardless of age.
        let (kept_id, _kept) = mgr.create_ws_session().await;
        mgr.claim_ws_session(&kept_id).await.unwrap();
        let expired = mgr.expire_pending(std::time::Duration::ZERO).await;
        assert!(expired.is_empty());
        assert!(mgr.get_session(&kept_id).await.is_some());
        mgr.remove_session(&kept_id).await;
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

    // ── Peer-count leak regression tests ─────────────────────────────────
    //
    // Bug: `remove_session` decrements peer_count for *any* registered
    // session (WebRTC or WS), but a pending WS session never incremented the
    // counter in the first place — it only gains a slot when claimed. When the
    // signaling socket closes before the media socket opens (browser reload,
    // ICE-failure path that never completes), `handle_socket` removes the
    // pending session and peer_count underflows to usize::MAX. The encoder
    // task checks `peer_count > 0`, so it would then encode forever for a
    // session that does not exist.

    #[tokio::test]
    async fn removing_pending_ws_session_does_not_underflow_peer_count() {
        let mgr = SessionManager::new(SessionConfig::default());
        let (id, _session) = mgr.create_ws_session().await;
        // Negotiation alone does not add a peer-count slot.
        assert_eq!(mgr.peer_count().load(Ordering::Relaxed), 0);
        // Signaling closes before the media socket claims the session:
        // the drive task / handle_socket removes it.
        mgr.remove_session(&id).await;
        // The counter must stay at zero — never wrap around.
        assert_eq!(
            mgr.peer_count().load(Ordering::Relaxed),
            0,
            "removing an unclaimed pending session underflowed peer_count"
        );
    }

    #[tokio::test]
    async fn pending_ws_session_removed_then_claimed_is_rejected() {
        let mgr = SessionManager::new(SessionConfig::default());
        let (id, _session) = mgr.create_ws_session().await;
        mgr.remove_session(&id).await;
        // The media socket arrives after removal (racing teardown): the claim
        // must fail rather than resurrect a session that has no drive task.
        assert!(mgr.claim_ws_session(&id).await.is_none());
        assert_eq!(mgr.peer_count().load(Ordering::Relaxed), 0);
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
