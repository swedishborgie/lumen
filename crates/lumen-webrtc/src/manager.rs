use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::Result;
use tokio::sync::Mutex;

use crate::session::WebRtcSession;
use crate::types::{SessionConfig, SessionId};
/// Manages multiple concurrent WebRTC peer sessions.
pub struct SessionManager {
    config: SessionConfig,
    sessions: Arc<Mutex<HashMap<SessionId, Arc<Mutex<WebRtcSession>>>>>,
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

    /// Accept a browser SDP offer, create a new session, and return the
    /// answer SDP alongside a session ID for subsequent signaling messages.
    pub async fn create_session(&self, offer_sdp: &str) -> Result<(SessionId, String)> {
        let (session, answer_sdp) = WebRtcSession::new(self.config.clone(), offer_sdp).await?;
        let id = SessionId::new();
        let session = Arc::new(Mutex::new(session));
        self.sessions.lock().await.insert(id.clone(), session);
        self.peer_count.fetch_add(1, Ordering::Relaxed);
        Ok((id, answer_sdp))
    }

    pub async fn get_session(&self, id: &SessionId) -> Option<Arc<Mutex<WebRtcSession>>> {
        self.sessions.lock().await.get(id).cloned()
    }

    pub async fn remove_session(&self, id: &SessionId) {
        let removed = self.sessions.lock().await.remove(id).is_some();
        if removed {
            let new_count = self.peer_count.fetch_sub(1, Ordering::Relaxed) - 1;
            tracing::info!(peer_count = new_count, "Session removed");
        }
    }

    /// Return all active sessions (for media fan-out).
    pub async fn all_sessions(&self) -> Vec<Arc<Mutex<WebRtcSession>>> {
        self.sessions.lock().await.values().cloned().collect()
    }

    /// Send a data channel message to every connected session.
    pub async fn broadcast_dc_message(&self, data: Vec<u8>) {
        let sessions = self.sessions.lock().await;
        for session in sessions.values() {
            session.lock().await.push_dc_message(data.clone());
        }
    }
}

#[cfg(test)]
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
}
