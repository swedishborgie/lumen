use std::net::{IpAddr, SocketAddr};

/// ICE server configuration (STUN or TURN).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct IceServer {
    /// URL of the form `stun:<host>:<port>` or `turn:<host>:<port>`.
    pub url: String,
    /// Username and credential for TURN servers.
    pub credential: Option<(String, String)>,
}

/// Configuration for the embedded TURN client used by each WebRTC session.
///
/// When present, the session allocates a relay address on the TURN server and
/// adds it as an ICE relay candidate so browsers behind NAT can connect.
#[derive(Debug, Clone)]
pub struct TurnClientConfig {
    /// Address of the TURN server (typically `127.0.0.1:3478` when the server
    /// is embedded in the same process).
    pub server_addr: SocketAddr,
    pub username: String,
    pub password: String,
    /// The external IP advertised by the TURN server for relay addresses.
    /// Used to pre-create a TURN permission so the browser can send to us.
    pub relay_ip: IpAddr,
}

/// Top-level configuration for a WebRTC session.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// Local socket address for ICE candidate gathering.
    pub bind_addr: SocketAddr,
    /// Optional TURN client configuration.  When `Some`, each session
    /// allocates a TURN relay candidate in addition to host candidates.
    pub turn: Option<TurnClientConfig>,
    /// Extra local IPs to advertise as additional ICE host candidates on
    /// the session's UDP port (e.g. a tailnet address when the auto-detected
    /// outbound IP only covers the local LAN).
    pub extra_candidate_ips: Vec<IpAddr>,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            // Static literal — parsing can never fail.
            #[allow(clippy::expect_used)]
            bind_addr: "0.0.0.0:0".parse().expect("static address"),
            turn: None,
            extra_candidate_ips: Vec::new(),
        }
    }
}

/// Opaque session identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionId(pub String);

impl SessionId {
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_id_new_is_unique() {
        let a = SessionId::new();
        let b = SessionId::new();
        assert_ne!(a, b);
    }

    #[test]
    fn session_id_default_matches_new() {
        // Default delegates to new(); both produce a UUID string.
        let d = SessionId::default();
        assert!(!d.0.is_empty());
        // Should parse as a valid UUID v4.
        assert!(uuid::Uuid::parse_str(&d.0).is_ok());
    }

    #[test]
    fn session_id_is_hashable_for_map_keys() {
        use std::collections::HashSet;
        let mut set = HashSet::new();
        set.insert(SessionId::new());
        set.insert(SessionId::new());
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn session_config_default_binds_ephemeral() {
        let cfg = SessionConfig::default();
        assert_eq!(cfg.bind_addr.port(), 0);
        assert!(cfg.turn.is_none());
        assert!(cfg.extra_candidate_ips.is_empty());
    }
}
