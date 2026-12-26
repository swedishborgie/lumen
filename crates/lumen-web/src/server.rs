use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context, Result};
use axum::{
    middleware,
    routing::{get, post},
    Router,
};
use tower_http::{cors::CorsLayer, trace::TraceLayer};

use crate::assets::{index_handler, static_file_handler};
use crate::auth::{basic, bearer, oauth2};
use crate::signaling::{
    config_handler, manifest_handler, profile_stats_handler, ws_handler, ws_stream_handler,
    DesktopViewer, SignalingState,
};
use crate::types::{AuthConfig, WebServerConfig};

pub struct WebServer {
    config: WebServerConfig,
}

impl WebServer {
    pub fn new(config: WebServerConfig) -> Self {
        Self { config }
    }

    pub async fn run(self) -> Result<()> {
        anyhow::ensure!(
            self.config.desktop_access.is_none() || !matches!(self.config.auth, AuthConfig::None),
            "live desktop access requires authentication"
        );
        let state = SignalingState {
            sessions: self.config.session_manager.clone(),
            stream_tokens: crate::signaling::StreamTokens::new(),
            input_tx: self.config.input_tx.clone(),
            keyframe_flag: self.config.keyframe_flag.clone(),
            last_cursor_json: self.config.last_cursor_json.clone(),
            last_clipboard_json: self.config.last_clipboard_json.clone(),
            resize_tx: self.config.resize_tx.clone(),
            ice_servers: self.config.ice_servers.clone(),
            ice_relay_only: self.config.ice_relay_only,
            ws_default: self.config.ws_default,
            desktop_viewer: self
                .config
                .desktop_access
                .clone()
                .map(|access| DesktopViewer {
                    access,
                    permit: Arc::new(tokio::sync::Semaphore::new(1)),
                }),
            spaces: self.config.spaces.clone(),
            https: self.config.tls_cert.is_some(),
            hostname: self.config.hostname.clone(),
            encoder_metrics_rx: self.config.encoder_metrics_rx.clone(),
            system_metrics_rx: self.config.system_metrics_rx.clone(),
            capabilities_rx: self.config.capabilities_rx.clone(),
            codec_tx: self.config.codec_tx.clone(),
            fps_tx: self.config.fps_tx.clone(),
        };

        let signaling_router = Router::new()
            .route("/ws/signal", get(ws_handler))
            .route("/ws/stream/{id}", get(ws_stream_handler))
            .route("/api/config", get(config_handler))
            .route("/api/profile/stats", post(profile_stats_handler))
            .with_state(state.clone());

        // Reap WS sessions that were negotiated but never claimed by a media
        // socket. Without this, a browser that sends `ws_transport` and then
        // vanishes would keep its pending session (and the drive task that
        // replays cursor/clipboard into it) alive forever.
        let reaper_sessions = state.sessions.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(30));
            loop {
                ticker.tick().await;
                let expired = reaper_sessions
                    .expire_pending(crate::signaling::WS_PENDING_SESSION_TTL)
                    .await;
                for id in &expired {
                    tracing::info!(%id, "Reaped unclaimed WebSocket fallback session");
                }
            }
        });

        // Public routes that must remain accessible without authentication
        // (service worker and browser PWA installs do not carry auth headers).
        let public_router = Router::new()
            .route("/manifest.json", get(manifest_handler))
            .with_state(state);

        let app = self.build_app(signaling_router, public_router).await?;

        match (self.config.tls_cert, self.config.tls_key) {
            (Some(cert), Some(key)) => {
                let tls_config = axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert, &key)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to load TLS certificate ({}) and key ({})",
                            cert.display(),
                            key.display()
                        )
                    })?;

                tokio::spawn(watch_tls_cert(
                    tls_config.clone(),
                    cert.clone(),
                    key.clone(),
                ));

                tracing::info!(
                    addr = %self.config.bind_addr,
                    auth = %auth_mode_name(&self.config.auth),
                    "Web server listening (HTTPS)"
                );

                let handle = axum_server::Handle::new();
                if let Some(shutdown_rx) = self.config.shutdown_signal {
                    let h = handle.clone();
                    tokio::spawn(async move {
                        shutdown_rx.await.ok();
                        h.graceful_shutdown(None);
                    });
                }

                axum_server::bind_rustls(self.config.bind_addr, tls_config)
                    .handle(handle)
                    .serve(app.into_make_service())
                    .await?;
            }
            (None, None) => {
                let listener = tokio::net::TcpListener::bind(self.config.bind_addr).await?;
                tracing::info!(
                    addr = %self.config.bind_addr,
                    auth = %auth_mode_name(&self.config.auth),
                    "Web server listening (HTTP)"
                );
                let serve = axum::serve(listener, app);
                if let Some(shutdown_rx) = self.config.shutdown_signal {
                    serve
                        .with_graceful_shutdown(async move {
                            shutdown_rx.await.ok();
                        })
                        .await?;
                } else {
                    serve.await?;
                }
            }
            _ => {
                anyhow::bail!(
                    "--tls-cert and --tls-key must be provided together; supply both or neither"
                );
            }
        }

        Ok(())
    }

    async fn build_app(&self, signaling_router: Router, public_router: Router) -> Result<Router> {
        // Explicit routes that require authentication. The index page is routed
        // explicitly so that auth protects it while leaving other static assets
        // (service worker, manifest, CSS, JS, images) accessible without
        // credentials — service worker fetches do not carry auth headers.
        let protected = signaling_router
            .route("/", get(index_handler))
            .route("/index.html", get(index_handler));
        let cors = if self.config.desktop_access.is_some() {
            CorsLayer::new()
        } else {
            CorsLayer::permissive()
        };

        // Build the router protected by the *primary* auth method. The optional
        // API bearer token is layered on top afterwards (see below) so that it
        // is accepted in addition to — not instead of — the primary method.
        let protected_app = match &self.config.auth {
            AuthConfig::None => protected,

            AuthConfig::Basic => protected.route_layer(middleware::from_fn(basic::auth_middleware)),

            AuthConfig::Bearer { token } => {
                let token_arc: std::sync::Arc<str> = token.clone().into();
                protected
                    .route_layer(middleware::from_fn(bearer::auth_middleware))
                    .route_layer(axum::Extension(token_arc))
            }

            AuthConfig::OAuth2 {
                issuer_url,
                client_id,
                client_secret,
                redirect_uri,
                expected_subject,
            } => {
                tracing::info!("Discovering OIDC configuration from {issuer_url}");
                let oidc = oauth2::OidcState::discover(
                    issuer_url.clone(),
                    client_id.clone(),
                    client_secret.clone(),
                    redirect_uri.clone(),
                    expected_subject.clone(),
                )
                .await?;
                let oidc_arc = Arc::new(oidc);

                Router::new()
                    .route("/auth/callback", get(oauth2::callback_handler))
                    .merge(protected)
                    .route_layer(middleware::from_fn(oauth2::auth_middleware))
                    .route_layer(axum::Extension(oidc_arc))
            }
        };

        // Optional API bearer token: layered as the outermost route middleware so
        // a valid `Authorization: Bearer <api_token>` short-circuits before the
        // primary auth runs. When no token is configured this is a no-op.
        let protected_app = match self.config.api_token.as_deref() {
            Some(token) => {
                let token_arc: std::sync::Arc<str> = token.into();
                protected_app
                    .route_layer(middleware::from_fn(bearer::api_middleware))
                    .route_layer(axum::Extension(Some(token_arc)))
            }
            None => protected_app,
        };

        Ok(protected_app
            .fallback(static_file_handler)
            .merge(public_router)
            .layer(cors)
            .layer(TraceLayer::new_for_http()))
    }
}

fn auth_mode_name(auth: &AuthConfig) -> &'static str {
    match auth {
        AuthConfig::None => "none",
        AuthConfig::Basic => "basic",
        AuthConfig::Bearer { .. } => "bearer",
        AuthConfig::OAuth2 { .. } => "oauth2",
    }
}

/// Polls the TLS certificate and key files every 30 seconds and reloads them
/// when either file changes. On a reload error (e.g. a cert/key mismatch
/// during a mid-rotation write), the stored fingerprints are left unchanged so
/// the next tick automatically retries.
async fn watch_tls_cert(
    config: axum_server::tls_rustls::RustlsConfig,
    cert: PathBuf,
    key: PathBuf,
) {
    /// Returns `(mtime, size)` for a file, or `None` if metadata cannot be read.
    fn fingerprint(path: &PathBuf) -> Option<(SystemTime, u64)> {
        std::fs::metadata(path)
            .ok()
            .map(|m| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()))
    }

    let mut last = (fingerprint(&cert), fingerprint(&key));

    let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
    interval.tick().await; // consume the immediate first tick

    loop {
        interval.tick().await;

        let current = (fingerprint(&cert), fingerprint(&key));
        if current == last {
            continue;
        }

        match config.reload_from_pem_file(&cert, &key).await {
            Ok(()) => {
                tracing::info!(
                    cert = %cert.display(),
                    key  = %key.display(),
                    "TLS certificate reloaded"
                );
                last = current;
            }
            Err(err) => {
                // Don't update `last` — we'll retry on the next tick.  This
                // handles mid-rotation races where the cert and key files are
                // not written atomically.
                tracing::warn!(
                    cert = %cert.display(),
                    key  = %key.display(),
                    %err,
                    "TLS certificate reload failed; will retry"
                );
            }
        }
    }
}

#[cfg(test)]
// Test code may use unwrap/expect freely — a failed assertion should panic.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn auth_mode_name_maps_each_variant() {
        assert_eq!(auth_mode_name(&AuthConfig::None), "none");
        assert_eq!(auth_mode_name(&AuthConfig::Basic), "basic");
        assert_eq!(
            auth_mode_name(&AuthConfig::Bearer {
                token: "secret".into()
            }),
            "bearer"
        );
        // OAuth2 has several fields; construct a minimal one.
        let oauth = AuthConfig::OAuth2 {
            issuer_url: "https://id.example.com".into(),
            client_id: "cid".into(),
            client_secret: "csec".into(),
            redirect_uri: "https://lumen.example.com/auth/callback".into(),
            expected_subject: "user-1".into(),
        };
        assert_eq!(auth_mode_name(&oauth), "oauth2");
    }

    /// Build a minimal WebServerConfig for router-construction tests.
    fn test_web_config(auth: AuthConfig) -> WebServerConfig {
        let (input_tx, _input_rx) = tokio::sync::mpsc::channel(8);
        let (resize_tx, _resize_rx) = tokio::sync::mpsc::channel(8);
        let (_cap_tx, cap_rx) =
            tokio::sync::watch::channel(crate::types::ServerCapabilities::default());
        let (codec_tx_inner, _codec_rx) = tokio::sync::watch::channel("h264".to_string());
        let (fps_tx_inner, _fps_rx) = tokio::sync::watch::channel(30.0);
        WebServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            session_manager: lumen_webrtc::SessionManager::new(
                lumen_webrtc::SessionConfig::default(),
            ),
            input_tx,
            keyframe_flag: Arc::new(AtomicBool::new(false)),
            last_cursor_json: Arc::new(tokio::sync::Mutex::new(None)),
            last_clipboard_json: Arc::new(tokio::sync::Mutex::new(None)),
            resize_tx,
            auth,
            api_token: None,
            ice_servers: vec![],
            ice_relay_only: false,
            ws_default: false,
            desktop_access: None,
            spaces: None,
            hostname: "testhost".into(),
            shutdown_signal: None,
            encoder_metrics_rx: None,
            system_metrics_rx: None,
            tls_cert: None,
            tls_key: None,
            capabilities_rx: cap_rx,
            codec_tx: Arc::new(codec_tx_inner),
            fps_tx: Arc::new(fps_tx_inner),
        }
    }

    #[tokio::test]
    async fn build_app_none_auth_serves_index() {
        let server = WebServer::new(test_web_config(AuthConfig::None));
        let signaling_router = Router::new().route("/api/config", get(|| async { "ok" }));
        let public_router = Router::new();
        let app = server
            .build_app(signaling_router, public_router)
            .await
            .unwrap();

        use tower::ServiceExt;
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
    }

    #[tokio::test]
    async fn build_app_bearer_auth_rejects_missing_token() {
        let server = WebServer::new(test_web_config(AuthConfig::Bearer {
            token: "secret".into(),
        }));
        let signaling_router = Router::new();
        let public_router = Router::new();
        let app = server
            .build_app(signaling_router, public_router)
            .await
            .unwrap();

        use tower::ServiceExt;
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // No Authorization header -> 401.
        assert_eq!(resp.status(), axum::http::StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn build_app_basic_auth_challenges_unauthenticated_request() {
        // PAM backs credential verification, so we can't assert a *valid*
        // login here; but the Basic branch of build_app must still install the
        // middleware and answer an unauthenticated request with a 401 + realm
        // challenge (matching the bearer/no-auth routing tests).
        let server = WebServer::new(test_web_config(AuthConfig::Basic));
        let signaling_router = Router::new();
        let public_router = Router::new();
        let app = server
            .build_app(signaling_router, public_router)
            .await
            .unwrap();

        use tower::ServiceExt;
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::UNAUTHORIZED);
        assert!(
            resp.headers()
                .contains_key(axum::http::header::WWW_AUTHENTICATE),
            "Basic auth must send a WWW-Authenticate challenge"
        );
    }

    #[tokio::test]
    async fn build_app_bearer_auth_accepts_valid_token() {
        let server = WebServer::new(test_web_config(AuthConfig::Bearer {
            token: "secret".into(),
        }));
        let signaling_router = Router::new();
        let public_router = Router::new();
        let app = server
            .build_app(signaling_router, public_router)
            .await
            .unwrap();

        use tower::ServiceExt;
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .header(axum::http::header::AUTHORIZATION, "Bearer secret")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
    }

    /// Build a config with an API token set on top of the given primary auth.
    fn test_web_config_with_api_token(auth: AuthConfig, api_token: &str) -> WebServerConfig {
        let mut cfg = test_web_config(auth);
        cfg.api_token = Some(api_token.to_string());
        cfg
    }

    #[tokio::test]
    async fn api_token_admits_request_without_primary_credentials() {
        // Primary auth is Bearer (would reject a request lacking its token), but
        // the API token should admit the request on its own.
        let server = WebServer::new(test_web_config_with_api_token(
            AuthConfig::Bearer {
                token: "primary".into(),
            },
            "apitoken",
        ));
        let app = server
            .build_app(Router::new(), Router::new())
            .await
            .unwrap();
        use tower::ServiceExt;
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .header(axum::http::header::AUTHORIZATION, "Bearer apitoken")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
    }

    #[tokio::test]
    async fn wrong_api_token_is_rejected_without_primary_fallthrough() {
        // A bearer header that matches neither the API token nor the primary
        // token must be rejected by the API layer, not handed to primary auth.
        let server = WebServer::new(test_web_config_with_api_token(
            AuthConfig::Bearer {
                token: "primary".into(),
            },
            "apitoken",
        ));
        let app = server
            .build_app(Router::new(), Router::new())
            .await
            .unwrap();
        use tower::ServiceExt;
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .header(axum::http::header::AUTHORIZATION, "Bearer nope")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::UNAUTHORIZED);
    }

    /// Integration test for the WS media-stream bridge: frames queued on a
    /// pending session *before* the browser opens its media socket (e.g. the
    /// drive task's cursor/clipboard replay) must be delivered as soon as the
    /// socket connects, not held back until some later push wakes the loop.
    #[tokio::test]
    async fn ws_stream_delivers_frames_queued_before_connect() {
        // Real router + real TCP listener so axum's WS upgrade runs end to end.
        let config = test_web_config(AuthConfig::None);
        let sessions = config.session_manager.clone();
        let tokens = crate::signaling::StreamTokens::new();

        // Build the state by hand (the signaling helper's session manager is
        // its own) so the router and this test share one SessionManager.
        let base = crate::signaling::test_signaling_state();
        let mut state = base;
        state.sessions = sessions.clone();
        state.stream_tokens = tokens.clone();

        let server = WebServer::new(config);
        let signaling_router = Router::new()
            .route("/ws/stream/{id}", get(ws_stream_handler))
            .with_state(state);
        let app = server
            .build_app(signaling_router, Router::new())
            .await
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        // Create a pending WS session and queue one video frame + one control
        // message BEFORE any client connects — this is the state the drive task
        // leaves behind when it replays cursor/clipboard for a not-yet-open
        // socket.
        let (id, session) = sessions.create_ws_session().await;
        let queued_video =
            lumen_webrtc::encode_message(lumen_webrtc::FrameKind::VideoKey, 42, &[0xAA; 8]);
        // Stage BOTH messages silently (no notify). This is the exact gap the
        // initial drain closes: queued messages with no pending wake. The real
        // drive task's replay pushes cursor/clipboard with a wake, but any
        // silent enqueue (or direct queue manipulation) leaves the stream loop
        // asleep with work already queued. Without the initial drain, neither
        // message is delivered until some later push wakes wait_for_work().
        let control = b"{\"type\":\"cursor_update\",\"x\":1,\"y\":2}".to_vec();
        {
            let mut queue = session.queue_for_test().lock().unwrap();
            queue.push_back(lumen_webrtc::OutMessage::Media(queued_video.clone()));
            queue.push_back(lumen_webrtc::OutMessage::Control(bytes::Bytes::from(
                control,
            )));
        }

        let tok = tokens.issue_for_test(id.clone()).await;

        // Connect the media socket.
        // Concatenated rather than a single format!: a literal `{token}` in a
        // format! string is parsed as a named-argument reference.
        let url = format!(
            "ws://{addr}/ws/stream/{sid}?token=",
            addr = addr,
            sid = id.0
        ) + &tok;
        use futures_util::StreamExt;

        let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();

        // The first two messages must be the pre-queued ones, in FIFO order:
        // video frame first (staged silently), then control message.
        use tokio_tungstenite::tungstenite::Message;
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .expect("timed out waiting for pre-queued video frame")
            .unwrap()
            .unwrap();
        match first {
            Message::Binary(b) => assert_eq!(&*b, &*queued_video),
            other => panic!("expected binary video frame first, got {other:?}"),
        }
        let second = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .expect("timed out waiting for pre-queued control message")
            .unwrap()
            .unwrap();
        match second {
            Message::Text(t) => assert!(t.contains("cursor_update"), "unexpected: {t}"),
            other => panic!("expected text control message, got {other:?}"),
        }

        // Closing the socket must drop the session so peer_count falls.
        ws.close(None).await.ok();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while sessions.has_session().await {}
        })
        .await
        .expect("session not removed after media socket closed");
    }

    #[tokio::test]
    async fn no_bearer_header_still_uses_primary_auth() {
        // With an API token configured but no Authorization header, the request
        // must fall through to the primary auth (Bearer), which rejects it.
        let server = WebServer::new(test_web_config_with_api_token(
            AuthConfig::Bearer {
                token: "primary".into(),
            },
            "apitoken",
        ));
        let app = server
            .build_app(Router::new(), Router::new())
            .await
            .unwrap();
        use tower::ServiceExt;
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::UNAUTHORIZED);
    }
}
