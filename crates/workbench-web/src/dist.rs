//! The wasm web UI (ADR 0045 plan v3 §2.6): the files `scripts/build-web-ui.sh` produced, as the
//! core carries them, and how they are served.
//!
//! The table [`dist_files`] is what `build.rs` embedded from `EVORCH_WEB_DIST`: every file of the
//! dist, each asset as it is (`app.<hash>.js`) and in its two compressed forms (`….br`,
//! `….gz`). It is empty in a build that was not given a dist.
//!
//! The router serves these files at `/`. A core without a dist serves build instructions there.
//! Tests can supply their own table to [`WebApp::with_dist`](crate::WebApp::with_dist).
//!
//! A development build with the `dev-dist` feature can read the dist from a directory instead
//! (module `dev`); every other build only ever serves the embedded table.

use axum::body::Body;
use axum::response::Response;
use http::{HeaderValue, Method, StatusCode, header};

#[cfg(feature = "dev-dist")]
mod dev;
#[cfg(feature = "dev-dist")]
pub use dev::DEV_DIST_ENV;

/// One file of the dist. `path` is relative to the dist directory, without a leading slash.
#[derive(Debug, Clone, Copy)]
pub struct DistFile {
    pub path: &'static str,
    pub body: &'static [u8],
}

include!(concat!(env!("OUT_DIR"), "/web_dist.rs"));

/// Every file of the dist this binary carries, in path order. Empty without a dist.
pub fn dist_files() -> &'static [DistFile] {
    EMBEDDED
}

/// Where a router reads the UI from.
#[derive(Debug, Clone)]
pub(crate) enum Source {
    Embedded(&'static [DistFile]),
    /// Development only: the files of this directory, read on each request.
    #[cfg(feature = "dev-dist")]
    Directory(std::sync::Arc<std::path::PathBuf>),
}

impl Source {
    /// What a running server serves: the embedded dist. A `dev-dist` build started with
    /// `EVORCH_WEB_DEV_DIST_DIR` reads that directory instead.
    pub(crate) fn at_startup() -> Self {
        #[cfg(feature = "dev-dist")]
        if let Some(dir) = dev::configured() {
            return Self::Directory(dir);
        }
        Self::Embedded(EMBEDDED)
    }

    /// Whether the root serves a wasm UI rather than the build instructions.
    pub(crate) fn has_ui(&self) -> bool {
        match self {
            Self::Embedded(files) => !files.is_empty(),
            #[cfg(feature = "dev-dist")]
            Self::Directory(_) => true,
        }
    }

    pub(crate) async fn serve(
        &self,
        method: &Method,
        path: &str,
        accept_encoding: Option<&str>,
    ) -> Response {
        match self {
            Self::Embedded(files) => serve(files, method, path, accept_encoding),
            #[cfg(feature = "dev-dist")]
            Self::Directory(dir) => {
                dev::serve_blocking(
                    dir.clone(),
                    method.clone(),
                    path.to_owned(),
                    accept_encoding.map(str::to_owned),
                )
                .await
            }
        }
    }
}

const IMMUTABLE: &str = "public, max-age=31536000, immutable";
const REVALIDATE: &str = "no-cache";
const NOT_BUILT: &str = include_str!("../web-ui-not-built.html");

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

fn text(status: StatusCode, message: impl Into<Body>) -> Response {
    let mut response = Response::new(message.into());
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

fn not_found() -> Response {
    text(StatusCode::NOT_FOUND, "not found")
}

/// The file a request asks for, or the answer that needs no file.
fn entry<'a>(method: &Method, path: &'a str) -> Result<&'a str, Box<Response>> {
    if method != Method::GET {
        return Err(Box::new(not_found()));
    }
    // No fragment in Location: the browser inherits the thread/inbox fragment of the old URL.
    if matches!(path, "/next" | "/next/") {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::TEMPORARY_REDIRECT;
        response
            .headers_mut()
            .insert(header::LOCATION, HeaderValue::from_static("/"));
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(REVALIDATE));
        return Err(Box::new(response));
    }
    let Some(rest) = path.strip_prefix('/') else {
        return Err(Box::new(not_found()));
    };
    let wanted = if rest.is_empty() { "index.html" } else { rest };
    // The compressed forms are not addressable: they are what a request for the plain path gets.
    if wanted.ends_with(".br") || wanted.ends_with(".gz") {
        return Err(Box::new(not_found()));
    }
    Ok(wanted)
}

/// The best form of `wanted` that `Accept-Encoding` takes: br, then gzip, then `plain`.
/// `find` looks a compressed form up by its name.
fn negotiate<T>(
    wanted: &str,
    accept_encoding: Option<&str>,
    plain: T,
    find: impl Fn(&str) -> Option<T>,
) -> (T, Option<&'static str>) {
    let accept = accept_encoding.unwrap_or("");
    let brotli = accepts(accept, "br")
        .then(|| find(&format!("{wanted}.br")))
        .flatten();
    let gzip = accepts(accept, "gzip")
        .then(|| find(&format!("{wanted}.gz")))
        .flatten();
    match (brotli, gzip) {
        (Some(file), _) => (file, Some("br")),
        (None, Some(file)) => (file, Some("gzip")),
        (None, None) => (plain, None),
    }
}

/// `200` with the bytes of `wanted`.
fn file_response(
    wanted: &str,
    body: Body,
    encoding: Option<&'static str>,
    cache_control: &'static str,
) -> Response {
    let mut response = Response::new(body);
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
        HeaderValue::from_static(cache_control),
    );
    response
}

/// Answer `GET /` and requests for individual assets.
pub(crate) fn serve(
    files: &[DistFile],
    method: &Method,
    path: &str,
    accept_encoding: Option<&str>,
) -> Response {
    let wanted = match entry(method, path) {
        Ok(wanted) => wanted,
        Err(response) => return *response,
    };
    if wanted == "index.html" && files.is_empty() {
        let mut response = Response::new(Body::from(NOT_BUILT));
        *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(content_type(wanted)),
        );
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(REVALIDATE));
        return response;
    }
    let find = |name: &str| files.iter().find(|file| file.path == name);
    let Some(plain) = find(wanted) else {
        return not_found();
    };
    let (file, encoding) = negotiate(wanted, accept_encoding, plain, find);
    file_response(
        wanted,
        Body::from(file.body),
        encoding,
        match wanted {
            // The install manifest and icon retain their stable URLs, like the page.
            "index.html" | "manifest.webmanifest" | "icon.svg" => REVALIDATE,
            _ => IMMUTABLE,
        },
    )
}
