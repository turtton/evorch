//! Root wasm delivery, the no-dist page and the retired preview URL.

mod common;

use axum::Router;
use axum::body::Body;
use common::*;
use http::{StatusCode, header};
use std::sync::Arc;
use workbench_web::{DistFile, WebApp, WebServerConfig, dist_files};

static DIST: &[DistFile] = &[
    DistFile {
        path: "app.0123456789ab.js",
        body: b"plain js",
    },
    DistFile {
        path: "app.0123456789ab.js.br",
        body: b"brotli js",
    },
    DistFile {
        path: "app.0123456789ab.js.gz",
        body: b"gzip js",
    },
    DistFile {
        path: "index.html",
        body: b"<!doctype html>",
    },
    DistFile {
        path: "index.html.gz",
        body: b"gzip html",
    },
    DistFile {
        path: "only-plain.0123456789ab.css",
        body: b"body{}",
    },
    DistFile {
        path: "x.0123456789ab.wasm",
        body: b"\0asm",
    },
];

fn production() -> Router {
    WebApp::new(&WebServerConfig::default(), Arc::new(FakeBackend::new()))
        .unwrap()
        .router()
}

fn with_dist() -> Router {
    WebApp::with_dist(
        &WebServerConfig::default(),
        Arc::new(FakeBackend::new()),
        DIST,
    )
    .unwrap()
    .router()
}

fn request(uri: &str, accept_encoding: Option<&str>) -> http::Request<Body> {
    let mut builder = get(uri);
    if let Some(value) = accept_encoding {
        builder = builder.header(header::ACCEPT_ENCODING, value);
    }
    builder.body(Body::empty()).unwrap()
}

fn csp(response: &http::Response<Body>) -> String {
    response.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn production_serves_what_the_core_embedded_at_root() {
    let router = production();
    let root = send(&router, request("/", None)).await;
    if let Some(index) = dist_files().iter().find(|file| file.path == "index.html") {
        assert_eq!(root.status(), StatusCode::OK);
        assert_eq!(body_bytes(root).await, index.body);
        for file in dist_files()
            .iter()
            .filter(|file| !file.path.ends_with(".br") && !file.path.ends_with(".gz"))
        {
            let response = send(&router, request(&format!("/{}", file.path), None)).await;
            assert_eq!(response.status(), StatusCode::OK, "{}", file.path);
            assert!(
                csp(&response).contains("'wasm-unsafe-eval'"),
                "{}",
                file.path
            );
            assert_eq!(body_bytes(response).await, file.body, "{}", file.path);
        }
    } else {
        assert!(dist_files().is_empty());
        assert_not_built(root).await;
    }
}

async fn assert_not_built(response: http::Response<Body>) {
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/html; charset=utf-8"
    );
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-cache");
    assert!(!csp(&response).contains("wasm-unsafe-eval"));
    let html = String::from_utf8(body_bytes(response).await).unwrap();
    assert!(html.contains("<h1>Web UI not built</h1>"));
    assert!(html.contains("development.md#the-gui-for-the-browser-wasm32"));
}

#[tokio::test]
async fn an_empty_dist_explains_the_build_instead_of_serving_the_old_ui() {
    let router = WebApp::with_dist(
        &WebServerConfig::default(),
        Arc::new(FakeBackend::new()),
        &[],
    )
    .unwrap()
    .router();
    for path in ["/", "/index.html"] {
        assert_not_built(send(&router, request(path, None)).await).await;
    }
    assert_eq!(
        send(&router, request("/api/v1/health", None))
            .await
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn only_the_preview_entry_points_redirect_to_root() {
    let router = with_dist();
    for path in ["/next", "/next/"] {
        let response = send(&router, request(path, None)).await;
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(response.headers()[header::LOCATION], "/");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-cache");
        assert!(!csp(&response).contains("wasm-unsafe-eval"));
    }
}

// Given: a router that serves a dist
// When: files are asked for with each Accept-Encoding
// Then: br, then gzip, then the plain file; Vary always; hashed files are immutable, the page is not
#[tokio::test]
async fn files_are_served_in_the_best_accepted_encoding() {
    let router = with_dist();
    for (accept, body, encoding) in [
        (Some("br, gzip"), "brotli js", Some("br")),
        (Some("gzip, deflate, br"), "brotli js", Some("br")),
        (Some("gzip"), "gzip js", Some("gzip")),
        (Some("gzip;q=0.5, br;q=0"), "gzip js", Some("gzip")),
        (Some("br;q=0, gzip;q=0"), "plain js", None),
        (Some("identity"), "plain js", None),
        (Some("deflate"), "plain js", None),
        (None, "plain js", None),
    ] {
        let response = send(&router, request("/app.0123456789ab.js", accept)).await;
        assert_eq!(response.status(), StatusCode::OK, "{accept:?}");
        let headers = response.headers().clone();
        assert_eq!(headers[header::VARY], "Accept-Encoding", "{accept:?}");
        assert_eq!(
            headers[header::CONTENT_TYPE],
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            headers[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            headers
                .get(header::CONTENT_ENCODING)
                .map(|v| v.to_str().unwrap()),
            encoding,
            "{accept:?}"
        );
        assert_eq!(body_bytes(response).await, body.as_bytes(), "{accept:?}");
    }
}

// Given: the page and a file that has no compressed form
// Then: the page is revalidated; a file without a variant is served plain whatever is accepted
#[tokio::test]
async fn the_page_is_revalidated_and_a_file_without_variants_is_plain() {
    let router = with_dist();
    for uri in ["/", "/index.html"] {
        let response = send(&router, request(uri, Some("gzip"))).await;
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-cache");
        assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
    }
    let response = send(
        &router,
        request("/only-plain.0123456789ab.css", Some("br, gzip")),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().get(header::CONTENT_ENCODING).is_none());
    assert_eq!(response.headers()[header::VARY], "Accept-Encoding");
    let response = send(&router, request("/x.0123456789ab.wasm", None)).await;
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/wasm");
}

// Given: a router that serves a dist
// When: something that is not a file of it is asked for
// Then: 404 with the security headers, never the page as a fallback
#[tokio::test]
async fn what_is_not_a_file_of_the_dist_is_404() {
    let router = with_dist();
    for uri in [
        "/missing.js",
        "/next/app.0123456789ab.js",
        "/js/app.js",
        "/app.css",
        "/tests/web/unit.mjs",
        "/app.0123456789ab.js.br",
        "/app.0123456789ab.js.gz",
        "/index.html.gz",
        "/../Cargo.toml",
        "/%2e%2e/Cargo.toml",
        "/dist-manifest.json",
    ] {
        let response = send(&router, request(uri, Some("br, gzip"))).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff",
            "{uri}"
        );
    }
    let post = http::Request::post("/")
        .header(header::HOST, "127.0.0.1")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    assert_eq!(send(&router, post).await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_policy_of_the_wasm_ui_only_adds_wasm_unsafe_eval() {
    let router = with_dist();
    let api = send(&router, request("/api/v1/health", None)).await;
    let base = csp(&api);
    let root = send(&router, request("/", None)).await;
    let wasm = csp(&root);
    assert!(!base.contains("wasm-unsafe-eval"));
    assert_eq!(
        wasm,
        base.replace(
            "script-src 'self';",
            "script-src 'self' 'wasm-unsafe-eval';"
        )
    );
    assert!(wasm.contains("require-trusted-types-for 'script'"));
    assert!(wasm.contains("trusted-types 'none'"));
    for forbidden in ["'unsafe-inline'", "'unsafe-eval'", "'unsafe-hashes'"] {
        assert!(!wasm.contains(forbidden), "{forbidden}");
    }
    assert_eq!(api.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(root.headers()[header::X_FRAME_OPTIONS], "DENY");
    assert_eq!(root.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(root.headers()[header::REFERRER_POLICY], "no-referrer");
}

#[test]
fn the_html_shells_use_external_same_origin_code_only() {
    for html in [
        include_str!("../../gui/web/index.html"),
        include_str!("../web-ui-not-built.html"),
    ] {
        let lower = html.to_ascii_lowercase();
        assert_eq!(
            lower.matches("<script").count(),
            lower.matches(r#" src="./"#).count()
        );
        assert!(!lower.contains("<style"));
        assert!(!lower.contains(" style="));
        assert!(!lower.contains("javascript:"));
        for (index, _) in lower.match_indices(" on") {
            let attr: String = lower[index + 3..]
                .chars()
                .take_while(char::is_ascii_alphabetic)
                .collect();
            assert!(
                !lower[index + 3 + attr.len()..].starts_with('='),
                "inline event handler on{attr}"
            );
        }
        assert_eq!(
            lower.matches(r#"rel="stylesheet""#).count(),
            lower.matches(r#"rel="stylesheet" href="./"#).count()
        );
    }
}
