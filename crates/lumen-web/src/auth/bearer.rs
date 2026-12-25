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
}
