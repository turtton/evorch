//! The wasm web UI (ADR 0045 plan v3 §2.6): the files `scripts/build-web-ui.sh` produced, as the
//! core carries them, and how they are served.
//!
//! The table [`dist_files`] is what `build.rs` embedded from `EVORCH_WEB_DIST`: every file of the
//! dist, each asset as it is (`app.<hash>.js`) and in its two compressed forms (`….br`,
//! `….gz`). It is empty in a build that was not given a dist.
//!
//! The files are served under `/next/` **only when the route is on**. [`WEB_UI_ROUTE`] is on (the
//! step that publishes the UI): the production router serves the embedded files there, and `/`
//! stays the old web workbench. A build that embedded no dist has nothing to serve, so `/next/…`
//! is a `404` like any other unknown path there. A test passes its own table to
//! [`WebApp::with_assets_and_dist`](crate::WebApp::with_assets_and_dist).

use axum::body::Body;
use axum::response::Response;
use http::{HeaderValue, Method, StatusCode, header};

/// One file of the dist. `path` is relative to the dist directory, without a leading slash.
#[derive(Debug, Clone, Copy)]
pub struct DistFile {
    pub path: &'static str,
    pub body: &'static [u8],
}

include!(concat!(env!("OUT_DIR"), "/web_dist.rs"));

/// Whether the production router serves the wasm UI under [`NEXT_PREFIX`] (when the build embedded
/// a dist).
pub const WEB_UI_ROUTE: bool = true;

/// Where the wasm UI is served while it is not at `/`.
pub const NEXT_PREFIX: &str = "/next/";

/// Every file of the dist this binary carries, in path order. Empty without a dist.
pub fn dist_files() -> &'static [DistFile] {
    EMBEDDED
}

/// The table the production constructors give the router.
pub(crate) fn production() -> Option<&'static [DistFile]> {
    (WEB_UI_ROUTE && !EMBEDDED.is_empty()).then_some(EMBEDDED)
}

const IMMUTABLE: &str = "public, max-age=31536000, immutable";
const REVALIDATE: &str = "no-cache";

fn content_type(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, extension)| extension) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("webmanifest") => "application/manifest+json",
        _ => "application/octet-stream",
    }
}

/// Whether `Accept-Encoding` accepts `coding` (a token with a quality above zero).
fn accepts(header: &str, coding: &str) -> bool {
    header.split(',').any(|item| {
        let mut parts = item.split(';');
        let token = parts.next().unwrap_or("").trim();
        if !token.eq_ignore_ascii_case(coding) {
            return false;
        }
        parts
            .filter_map(|parameter| parameter.trim().strip_prefix("q="))
            .next_back()
            .is_none_or(|quality| {
                quality
                    .trim()
                    .parse::<f32>()
                    .is_ok_and(|quality| quality > 0.0)
            })
    })
}

fn not_found() -> Response {
    let mut response = Response::new(Body::from("not found"));
    *response.status_mut() = StatusCode::NOT_FOUND;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// Answer `GET /next/<rest>`.
pub(crate) fn serve(
    files: &[DistFile],
    method: &Method,
    path: &str,
    accept_encoding: Option<&str>,
) -> Response {
    let Some(rest) = path.strip_prefix(NEXT_PREFIX) else {
        return not_found();
    };
    if method != Method::GET {
        return not_found();
    }
    let wanted = if rest.is_empty() { "index.html" } else { rest };
    // The compressed forms are not addressable: they are what a request for the plain path gets.
    if wanted.ends_with(".br") || wanted.ends_with(".gz") {
        return not_found();
    }
    let find = |name: &str| files.iter().find(|file| file.path == name);
    let Some(plain) = find(wanted) else {
        return not_found();
    };
    let accept = accept_encoding.unwrap_or("");
    let brotli = accepts(accept, "br")
        .then(|| find(&format!("{wanted}.br")))
        .flatten();
    let gzip = accepts(accept, "gzip")
        .then(|| find(&format!("{wanted}.gz")))
        .flatten();
    let (file, encoding) = match (brotli, gzip) {
        (Some(file), _) => (file, Some("br")),
        (None, Some(file)) => (file, Some("gzip")),
        (None, None) => (plain, None),
    };
    let mut response = Response::new(Body::from(file.body));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type(wanted)),
    );
    headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    if let Some(encoding) = encoding {
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if wanted == "index.html" {
            REVALIDATE
        } else {
            IMMUTABLE
        }),
    );
    response
}
