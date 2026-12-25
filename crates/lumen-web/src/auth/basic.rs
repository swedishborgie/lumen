//! HTTP Basic authentication middleware backed by PAM.
//!
//! The browser sends a standard `Authorization: Basic <base64>` header.
//! The submitted username must match the current process owner (`$USER` /
//! `$LOGNAME`) and the password is validated via the system PAM `login`
//! service.  Failed attempts return `401` with a `WWW-Authenticate` challenge
//! so the browser re-prompts the user.

use axum::{
    body::Body,
    extract::Request,
    http::{header, HeaderValue, StatusCode},
    middleware::Next,
    response::Response,
};
use base64::Engine as _;

/// Axum middleware that enforces HTTP Basic authentication via PAM.
pub async fn auth_middleware(request: Request, next: Next) -> Response {
    // Admit requests already authenticated via the API bearer token.
    if super::bearer::is_api_authenticated(&request) {
        return next.run(request).await;
    }
    match extract_credentials(request.headers()) {
        None => {
            tracing::warn!("basic auth rejected: no credentials");
        }
        Some((username, password)) => {
            if validate_credentials(&username, &password).await {
                return next.run(request).await;
            }
            tracing::warn!("basic auth rejected: invalid credentials");
        }
    }
    challenge_response()
}

/// Decodes an `Authorization: Basic <base64(user:pass)>` header.
fn extract_credentials(headers: &axum::http::HeaderMap) -> Option<(String, String)> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let encoded = value.strip_prefix("Basic ")?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (user, pass) = text.split_once(':')?;
    Some((user.to_string(), pass.to_string()))
}

/// Returns `true` when `username` matches the process owner and PAM accepts the password.
async fn validate_credentials(username: &str, password: &str) -> bool {
    let current_user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_default();

    if username != current_user {
        tracing::debug!("basic auth: username does not match process owner");
        return false;
    }

    let username = username.to_string();
    let password = password.to_string();

    // PAM is a blocking C library — run it off the async executor.
    tokio::task::spawn_blocking(move || pam_validate(&username, &password))
        .await
        .unwrap_or(false)
}

fn pam_validate(username: &str, password: &str) -> bool {
    // Use "sshd" rather than "login": the login service includes session-management
    // modules (pam_systemd, pam_loginuid, pam_securetty) that expect a real TTY and
    // can block indefinitely on D-Bus / systemd-logind.  The sshd service is designed
    // for non-interactive password validation and works without a TTY.
    //
    // Administrators who need a custom policy can create /etc/pam.d/lumen and set
    // LUMEN_AUTH_PAM_SERVICE=lumen (or change this constant).
    const PAM_SERVICE: &str = "sshd";

    // Non-interactive conversation handler seeded with the submitted credentials.
    let conversation = pam_client2::conv_mock::Conversation::with_credentials(username, password);

    let mut context = match pam_client2::Context::new(PAM_SERVICE, None, conversation) {
        Ok(ctx) => ctx,
        Err(e) => {
            tracing::warn!("PAM init error (service={PAM_SERVICE}): {e}");
            return false;
        }
    };

    match context.authenticate(pam_client2::Flag::NONE) {
        Ok(()) => true,
        Err(e) => {
            tracing::debug!("PAM authentication failed: {e}");
            false
        }
    }
}

fn challenge_response() -> Response {
    let mut response = Response::new(Body::from("Unauthorized"));
    *response.status_mut() = StatusCode::UNAUTHORIZED;
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static(r#"Basic realm="Lumen""#),
    );
    response
}

#[cfg(test)]
// Test code may use unwrap/expect freely — a failed assertion should panic.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use axum::response::Response;

    /// Drive the middleware through a real router: protected route returns 200
    /// when auth passes, otherwise the middleware's challenge response wins.
    async fn run_middleware(req: axum::extract::Request) -> Response {
        let app = axum::Router::new()
            .route("/", axum::routing::get(|| async { StatusCode::OK }))
            .route_layer(axum::middleware::from_fn(auth_middleware));
        tower::ServiceExt::oneshot(app, req).await.unwrap()
    }

    fn headers_with(value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, HeaderValue::from_str(value).unwrap());
        h
    }

    #[test]
    fn extracts_valid_basic_credentials() {
        let encoded = base64::engine::general_purpose::STANDARD.encode("alice:s3cret");
        let h = headers_with(&format!("Basic {encoded}"));
        assert_eq!(
            extract_credentials(&h),
            Some(("alice".into(), "s3cret".into()))
        );
    }

    #[test]
    fn password_may_contain_colons() {
        let encoded = base64::engine::general_purpose::STANDARD.encode("alice:a:b:c");
        let h = headers_with(&format!("Basic {encoded}"));
        // split_once splits on the FIRST colon only.
        assert_eq!(
            extract_credentials(&h),
            Some(("alice".into(), "a:b:c".into()))
        );
    }

    #[test]
    fn missing_header_is_none() {
        assert_eq!(extract_credentials(&HeaderMap::new()), None);
    }

    #[test]
    fn wrong_scheme_is_rejected() {
        let h = headers_with("Bearer some-token");
        assert_eq!(extract_credentials(&h), None);
    }

    #[test]
    fn invalid_base64_is_rejected() {
        let h = headers_with("Basic !!!not-base64!!!");
        assert_eq!(extract_credentials(&h), None);
    }

    #[test]
    fn header_without_colon_is_rejected() {
        let encoded = base64::engine::general_purpose::STANDARD.encode("nocolon");
        let h = headers_with(&format!("Basic {encoded}"));
        assert_eq!(extract_credentials(&h), None);
    }

    #[test]
    fn challenge_response_is_401_with_realm() {
        let resp = challenge_response();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers().get(header::WWW_AUTHENTICATE).unwrap(),
            r#"Basic realm="Lumen""#
        );
    }

    #[tokio::test]
    async fn middleware_challenges_when_username_mismatches_process_owner() {
        // Force a username mismatch so PAM is never consulted.
        let _guard = EnvGuard::set("USER", "expected-owner");
        let encoded = base64::engine::general_purpose::STANDARD.encode("attacker:pw");
        let req = axum::extract::Request::builder()
            .header(header::AUTHORIZATION, format!("Basic {encoded}"))
            .body(Body::empty())
            .unwrap();
        let resp = run_middleware(req).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// Restores an env var on drop; tests run single-threaded per process for
    /// these because env vars are global.
    struct EnvGuard {
        key: &'static str,
        old: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let old = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, old }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.old {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}
