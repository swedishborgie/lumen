use axum::{
    body::Body,
    http::{header, Response, StatusCode, Uri},
    response::IntoResponse,
};
use rust_embed::RustEmbed;

/// Embedded static web assets.
///
/// In release builds the `web/` directory is baked into the binary at
/// compile time. In debug builds rust-embed falls back to reading files
/// from disk, so edits to JS/CSS take effect without recompiling.
#[derive(RustEmbed)]
#[folder = "../../web"]
struct Assets;

/// Serves `index.html` from the embedded assets.
pub async fn index_handler() -> impl IntoResponse {
    serve_asset("index.html")
}

/// Fallback handler — serves any other static asset from the embedded
/// assets, stripping the leading `/` from the URI path.
pub async fn static_file_handler(uri: Uri) -> impl IntoResponse {
    let path = uri.path().trim_start_matches('/');
    serve_asset(path)
}

fn serve_asset(path: &str) -> Response<Body> {
    match Assets::get(path) {
        Some(content) => {
            let mime = content.metadata.mimetype().to_owned();
            Response::builder()
                .header(header::CONTENT_TYPE, mime)
                .body(Body::from(content.data))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[cfg(test)]
// Test code may use unwrap/expect freely — a failed assertion should panic.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn index_handler_serves_html() {
        let resp = index_handler().await.into_response();
        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp.headers().get(header::CONTENT_TYPE).unwrap();
        assert!(ct.to_str().unwrap().contains("text/html"));
    }

    #[tokio::test]
    async fn unknown_asset_is_not_found() {
        let uri = Uri::from_static("/definitely-not-a-real-file.js");
        let resp = static_file_handler(uri).await.into_response();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn known_js_asset_is_served() {
        // lumen-client.mjs is served by the static file server.
        let uri = Uri::from_static("/lumen-client.mjs");
        let resp = static_file_handler(uri).await.into_response();
        assert_eq!(resp.status(), StatusCode::OK);
    }
}
