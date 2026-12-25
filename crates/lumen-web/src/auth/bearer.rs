//! Bearer token (preshared key) authentication middleware.
//!
//! Every request must include an `Authorization: Bearer <token>` header whose
//! value matches the configured secret.  The comparison is performed in
//! constant time to prevent timing-based token guessing.
//!
//! Intended for use behind a reverse proxy: the proxy injects the header on
//! behalf of clients, preventing direct unauthenticated access to Lumen.

use axum::{
    body::Body,
    extract::Request,
    http::{header, HeaderValue, StatusCode},
    middleware::Next,
    response::Response,
};
use subtle::ConstantTimeEq as _;

/// Axum middleware that enforces bearer token authentication.
///
/// The expected token is passed via [`axum::Extension`] as an
/// `Arc<str>` so it can be shared cheaply across requests.
pub async fn auth_middleware(
    axum::Extension(expected): axum::Extension<std::sync::Arc<str>>,
    request: Request,
    next: Next,
) -> Response {
    // Admit requests already authenticated via the API bearer token.
    if is_api_authenticated(&request) {
        return next.run(request).await;
    }
    match extract_bearer(request.headers()) {
        None => {
            tracing::warn!("bearer auth rejected: no token provided");
        }
        Some(provided) => {
            if bool::from(provided.as_bytes().ct_eq(expected.as_bytes())) {
                return next.run(request).await;
            }
            tracing::warn!("bearer auth rejected: invalid token");
        }
    }
    challenge_response()
}

/// Extracts the token from `Authorization: Bearer <token>`.
fn extract_bearer(headers: &axum::http::HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    Some(value.strip_prefix("Bearer ")?.to_string())
}

fn challenge_response() -> Response {
    let mut response = Response::new(Body::from("Unauthorized"));
    *response.status_mut() = StatusCode::UNAUTHORIZED;
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static(r#"Bearer realm="Lumen""#),
    );
    response
}

// ── API token (additional accepted credential) ───────────────────────────────

/// Request extension inserted by [`api_middleware`] when a request has been
/// authenticated via the preshared API bearer token. Primary auth middlewares
/// check for this marker and admit the request immediately, which lets the API
/// token act as an *additional* accepted credential without each primary
/// middleware needing to know the token.
#[derive(Clone, Copy)]
pub struct ApiAuthenticated(pub bool);

impl<R> axum::extract::FromRequestParts<R> for ApiAuthenticated
where
    R: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &R,
    ) -> Result<Self, Self::Rejection> {
        let flagged = parts
            .extensions
            .get::<Self>()
            .map(|ApiAuthenticated(v)| *v)
            .unwrap_or(false);
        Ok(ApiAuthenticated(flagged))
    }
}

/// Axum middleware that accepts an optional preshared **API bearer token** in
/// addition to whatever primary authentication the server is configured with.
///
/// This is layered as the *outermost* `route_layer`, so it runs before the
/// primary auth middleware (OAuth2 session cookie, Basic, or Bearer). When a
/// request carries `Authorization: Bearer <api_token>` matching the configured
/// token, the middleware inserts an [`ApiAuthenticated`] marker and continues
/// down the chain; each primary auth middleware sees the marker and admits the
/// request without performing its own check. A bearer header that does *not*
/// match is rejected outright (no fall-through), so API clients get a clean 401
/// rather than an OAuth2 redirect.
///
/// The comparison is constant-time. When no API token is configured (the
/// [`axum::Extension`] holds `None`), this middleware is a pass-through and
/// costs only one header lookup.
pub async fn api_middleware(
    axum::Extension(api_token): axum::Extension<Option<std::sync::Arc<str>>>,
    mut request: Request,
    next: Next,
) -> Response {
    // No API token configured — pure pass-through, no allocation.
    let Some(expected) = api_token else {
        return next.run(request).await;
    };
    if let Some(provided) = extract_bearer(request.headers()) {
        if bool::from(provided.as_bytes().ct_eq(expected.as_bytes())) {
            request.extensions_mut().insert(ApiAuthenticated(true));
            return next.run(request).await;
        }
        // A bearer header was present but did not match the API token. Do not
        // fall through: the primary auth (e.g. OAuth2) would otherwise issue a
        // redirect or a different challenge, which is confusing for an API
        // client that believes it is authenticating with a token. Reject here.
        tracing::warn!("API bearer token rejected: invalid token");
        return challenge_response();
    }
    // No bearer header at all — defer to the primary auth method.
    next.run(request).await
}

/// Returns `true` when the request was already authenticated via the API
/// bearer token (see [`api_middleware`]). Primary auth middlewares call this
/// first and skip their own check when it returns `true`.
pub fn is_api_authenticated<R>(request: &Request<R>) -> bool {
    request
        .extensions()
        .get::<ApiAuthenticated>()
        .map(|ApiAuthenticated(v)| *v)
        .unwrap_or(false)
}

#[cfg(test)]
// Test code may use unwrap/expect freely — a failed assertion should panic.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, HeaderValue};

    /// Drive the middleware through a real router with the expected token
    /// attached as an Extension: protected route returns 200 when auth passes,
    /// otherwise the middleware's challenge response wins.
    async fn run_middleware(
        expected: std::sync::Arc<str>,
        req: axum::extract::Request,
    ) -> Response {
        let app = axum::Router::new()
            .route("/", axum::routing::get(|| async { StatusCode::OK }))
            .route_layer(axum::middleware::from_fn(auth_middleware))
            .route_layer(axum::Extension(expected));
        tower::ServiceExt::oneshot(app, req).await.unwrap()
    }

    fn headers_with(value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, HeaderValue::from_str(value).unwrap());
        h
    }

    #[test]
    fn extracts_bearer_token() {
        let h = headers_with("Bearer abc123");
        assert_eq!(extract_bearer(&h), Some("abc123".to_string()));
    }

    #[test]
    fn missing_header_is_none() {
        assert_eq!(extract_bearer(&HeaderMap::new()), None);
    }

    #[test]
    fn wrong_scheme_is_rejected() {
        let h = headers_with("Basic dXNlcjpwYXNz");
        assert_eq!(extract_bearer(&h), None);
    }

    #[test]
    fn empty_token_after_prefix_is_accepted_as_empty_string() {
        // The constant-time comparison against a non-empty expected token
        // will reject it downstream; extraction itself succeeds.
        let h = headers_with("Bearer ");
        assert_eq!(extract_bearer(&h), Some(String::new()));
    }

    #[tokio::test]
    async fn middleware_passes_matching_token() {
        let expected: std::sync::Arc<str> = "s3cret".into();
        let req = axum::extract::Request::builder()
            .header(header::AUTHORIZATION, "Bearer s3cret")
            .body(Body::empty())
            .unwrap();
        let resp = run_middleware(expected, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn middleware_rejects_wrong_token() {
        let expected: std::sync::Arc<str> = "s3cret".into();
        let req = axum::extract::Request::builder()
            .header(header::AUTHORIZATION, "Bearer wrong")
            .body(Body::empty())
            .unwrap();
        let resp = run_middleware(expected, req).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn middleware_rejects_missing_token() {
        let expected: std::sync::Arc<str> = "s3cret".into();
        let req = axum::extract::Request::builder()
            .body(Body::empty())
            .unwrap();
        let resp = run_middleware(expected, req).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn challenge_response_is_401_with_realm() {
        let resp = challenge_response();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers().get(header::WWW_AUTHENTICATE).unwrap(),
            r#"Bearer realm="Lumen""#
        );
    }

    // ── API token middleware ─────────────────────────────────────────────

    /// Build a router with the API middleware layered outermost, then a
    /// sentinel "primary auth" layer that mimics the real middlewares: it
    /// admits immediately when [`is_api_authenticated`] is set, otherwise it
    /// records that it ran its own check and admits.
    async fn run_api_middleware(
        api_token: Option<std::sync::Arc<str>>,
        req: axum::extract::Request,
    ) -> (Response, bool) {
        use std::sync::atomic::{AtomicBool, Ordering};
        let primary_ran = std::sync::Arc::new(AtomicBool::new(false));
        let ran = primary_ran.clone();
        let app = axum::Router::new()
            .route("/", axum::routing::get(|| async { StatusCode::OK }))
            // Primary auth stand-in: skips when API-authenticated, else records.
            .route_layer(axum::middleware::from_fn(move |req, next: Next| {
                let ran = ran.clone();
                async move {
                    if !is_api_authenticated(&req) {
                        ran.store(true, Ordering::SeqCst);
                    }
                    next.run(req).await
                }
            }))
            // API middleware outermost.
            .route_layer(axum::middleware::from_fn(api_middleware))
            .route_layer(axum::Extension(api_token));
        let resp = tower::ServiceExt::oneshot(app, req).await.unwrap();
        (resp, primary_ran.load(Ordering::SeqCst))
    }

    #[tokio::test]
    async fn api_middleware_passes_through_when_no_token_configured() {
        let req = axum::extract::Request::builder()
            .body(Body::empty())
            .unwrap();
        let (resp, ran) = run_api_middleware(None, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            ran,
            "primary auth should run its check when no API token set"
        );
    }

    #[tokio::test]
    async fn api_middleware_admits_matching_token_and_skips_primary_check() {
        let token: std::sync::Arc<str> = "apitoken".into();
        let req = axum::extract::Request::builder()
            .header(header::AUTHORIZATION, "Bearer apitoken")
            .body(Body::empty())
            .unwrap();
        let (resp, ran) = run_api_middleware(Some(token), req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            !ran,
            "primary auth check should be skipped for a valid API token"
        );
    }

    #[tokio::test]
    async fn api_middleware_rejects_wrong_token_without_fallthrough() {
        let token: std::sync::Arc<str> = "apitoken".into();
        let req = axum::extract::Request::builder()
            .header(header::AUTHORIZATION, "Bearer wrong")
            .body(Body::empty())
            .unwrap();
        let (resp, ran) = run_api_middleware(Some(token), req).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(
            !ran,
            "a bad bearer token must not fall through to primary auth"
        );
    }

    #[tokio::test]
    async fn api_middleware_defers_to_primary_when_no_bearer_header() {
        let token: std::sync::Arc<str> = "apitoken".into();
        let req = axum::extract::Request::builder()
            .body(Body::empty())
            .unwrap();
        let (resp, ran) = run_api_middleware(Some(token), req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            ran,
            "requests without a bearer header defer to primary auth"
        );
    }
}
