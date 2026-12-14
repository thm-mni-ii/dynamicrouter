use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use once_cell::sync::Lazy;
use regex::Regex;
use rust_embed::RustEmbed;
use sha2::{Digest, Sha256};

#[derive(RustEmbed)]
#[folder = "ui/dist/"]
struct Asset;

pub static CSP_VALUE: Lazy<String> = Lazy::new(|| {
    let mut hashes = Vec::new();

    if let Some(file) = Asset::get("index.html") {
        if let Ok(html) = std::str::from_utf8(&file.data) {
            let re = Regex::new(r"(?is)<script\b([^>]*)>(.*?)</script>").unwrap();
            for cap in re.captures_iter(html) {
                let attrs = cap.get(1).map(|m| m.as_str()).unwrap_or("");
                // Skip external scripts that have a src attribute
                if attrs.to_lowercase().contains("src=") {
                    continue;
                }
                if let Some(script_content) = cap.get(2) {
                    let content = script_content.as_str();
                    if content.trim().is_empty() {
                        continue;
                    }
                    let mut hasher = Sha256::new();
                    hasher.update(content.as_bytes());
                    let digest = hasher.finalize();
                    let b64 = BASE64.encode(digest);
                    hashes.push(format!("'sha256-{}'", b64));
                }
            }
        }
    }

    let script_hashes = if hashes.is_empty() {
        String::new()
    } else {
        format!(" {}", hashes.join(" "))
    };

    format!(
        "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'{script_hashes}; style-src 'self' 'unsafe-inline'; font-src 'self' data:; img-src 'self' data: blob:; connect-src 'self'; media-src 'self'; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none';"
    )
});

pub static CSP_HEADER_VALUE: Lazy<HeaderValue> = Lazy::new(|| {
    HeaderValue::from_str(&CSP_VALUE).expect("Valid CSP header value")
});

pub async fn static_handler(req: Request) -> impl IntoResponse {
    let path = req.uri().path().trim_start_matches('/');

    // If path is empty, serve index.html
    let lookup_path = if path.is_empty() { "index.html" } else { path };

    // Try finding the exact static asset first
    if let Some(file) = Asset::get(lookup_path) {
        let mime = mime_guess::from_path(lookup_path).first_or_octet_stream();
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, HeaderValue::from_str(mime.as_ref()).unwrap_or(HeaderValue::from_static("application/octet-stream")))
            .header(header::CONTENT_SECURITY_POLICY, CSP_HEADER_VALUE.clone())
            .header(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"))
            .header(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"))
            .header(header::REFERRER_POLICY, HeaderValue::from_static("strict-origin-when-cross-origin"))
            .body(Body::from(file.data))
            .unwrap();
    }

    // SPA fallback: for all non-asset routes (e.g. /chat, /tokens, /admin/models), serve index.html
    if let Some(index) = Asset::get("index.html") {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"))
            .header(header::CONTENT_SECURITY_POLICY, CSP_HEADER_VALUE.clone())
            .header(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"))
            .header(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"))
            .header(header::REFERRER_POLICY, HeaderValue::from_static("strict-origin-when-cross-origin"))
            .body(Body::from(index.data))
            .unwrap();
    }

    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_SECURITY_POLICY, CSP_HEADER_VALUE.clone())
        .body(Body::from("404 Not Found"))
        .unwrap()
}

pub fn new_static_router() -> Router {
    Router::new().fallback(get(static_handler))
}
