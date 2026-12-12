//! The wasm web UI under `/next/` (`dist`): public in production when the build embedded a dist,
//! and served with the right encoding, caching and policy; `/` stays the old web workbench.

mod common;

use axum::Router;
use axum::body::Body;
use common::*;
use http::{StatusCode, header};
use std::sync::Arc;
use workbench_web::{DistFile, UI_ASSETS, WEB_UI_ROUTE, WebApp, WebServerConfig, dist_files};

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
    WebApp::with_assets_and_dist(
        &WebServerConfig::default(),
        Arc::new(FakeBackend::new()),
        UI_ASSETS,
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

// Given: the router the core builds, with the files the build embedded (none in a plain build)
// When: /next/ and the files of the dist are asked for
// Then: the files are served, each with the bytes the build embedded and the policy of the wasm UI
//       (a build without a dist serves nothing: every answer is 404); what is not a file of the dist
//       is 404 either way; and `/` is still the web workbench under the unchanged policy
#[tokio::test]
async fn the_production_router_serves_the_embedded_dist_under_next_and_the_old_ui_at_root() {
    const { assert!(WEB_UI_ROUTE) };
    let router = production();
    let embedded = !dist_files().is_empty();
    // The plain (uncompressed) files, asked for without Accept-Encoding.
    for file in dist_files()
        .iter()
        .filter(|file| !file.path.ends_with(".br") && !file.path.ends_with(".gz"))
    {
        let response = send(&router, request(&format!("/next/{}", file.path), None)).await;
        assert_eq!(response.status(), StatusCode::OK, "{}", file.path);
        assert!(
            csp(&response).contains("'wasm-unsafe-eval'"),
            "{}",
            file.path
        );
        assert_eq!(body_bytes(response).await, file.body, "{}", file.path);
    }
    let index = send(&router, request("/next/", Some("br, gzip"))).await;
    if embedded {
        assert_eq!(index.status(), StatusCode::OK);
        assert!(csp(&index).contains("'wasm-unsafe-eval'"));
    } else {
        assert_eq!(index.status(), StatusCode::NOT_FOUND);
    }
    let mut paths = vec![
        "/next".to_owned(),
        "/next/dist-manifest.json".to_owned(),
        "/next/missing.js".to_owned(),
        "/dist-manifest.json".to_owned(),
    ];
    paths.extend(
        dist_files()
            .iter()
            .filter(|file| !file.path.starts_with("index.html"))
            .map(|file| format!("/{}", file.path)),
    );
    for path in paths {
        let response = send(&router, request(&path, Some("br, gzip"))).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        if !path.starts_with("/next") {
            assert!(!csp(&response).contains("wasm-unsafe-eval"), "{path}");
        }
    }
    let root = send(&router, request("/", None)).await;
    assert_eq!(root.status(), StatusCode::OK);
    assert!(!csp(&root).contains("wasm-unsafe-eval"));
    let body = String::from_utf8(body_bytes(root).await).unwrap();
    assert!(body.contains("/js/app.js"), "the old web workbench");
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
        let response = send(&router, request("/next/app.0123456789ab.js", accept)).await;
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
    for uri in ["/next/", "/next/index.html"] {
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
        request("/next/only-plain.0123456789ab.css", Some("br, gzip")),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().get(header::CONTENT_ENCODING).is_none());
    assert_eq!(response.headers()[header::VARY], "Accept-Encoding");
    let response = send(&router, request("/next/x.0123456789ab.wasm", None)).await;
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/wasm");
}

// Given: a router that serves a dist
// When: something that is not a file of it is asked for
// Then: 404 with the security headers, never the page as a fallback
#[tokio::test]
async fn what_is_not_a_file_of_the_dist_is_404() {
    let router = with_dist();
    for uri in [
        "/next",
        "/next/missing.js",
        "/next/app.0123456789ab.js.br",
        "/next/app.0123456789ab.js.gz",
        "/next/index.html.gz",
        "/next/../Cargo.toml",
        "/next/%2e%2e/Cargo.toml",
        "/next/dist-manifest.json",
    ] {
        let response = send(&router, request(uri, Some("br, gzip"))).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff",
            "{uri}"
        );
    }
    let post = http::Request::post("/next/")
        .header(header::HOST, "127.0.0.1")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    assert_eq!(send(&router, post).await.status(), StatusCode::NOT_FOUND);
}

// Given: the policy of `/` and the policy of `/next/`
// Then: they differ by `'wasm-unsafe-eval'` in `script-src` and nothing else
#[tokio::test]
async fn the_policy_of_the_wasm_ui_only_adds_wasm_unsafe_eval() {
    let router = with_dist();
    let root = csp(&send(&router, request("/", None)).await);
    let next = csp(&send(&router, request("/next/", None)).await);
    assert!(!root.contains("wasm-unsafe-eval"));
    assert_eq!(
        next,
        root.replace(
            "script-src 'self';",
            "script-src 'self' 'wasm-unsafe-eval';"
        )
    );
    assert!(next.contains("require-trusted-types-for 'script'"));
    assert!(next.contains("trusted-types 'none'"));
    for forbidden in ["'unsafe-inline'", "'unsafe-eval'", "'unsafe-hashes'"] {
        assert!(!next.contains(forbidden), "{forbidden}");
    }
    // The API keeps the policy of `/`, and no cache.
    let api = send(&router, request("/api/v1/health", None)).await;
    assert_eq!(csp(&api), root);
    assert_eq!(api.headers()[header::CACHE_CONTROL], "no-store");
    let old = send(&router, request("/app.css", None)).await;
    assert_eq!(old.headers()[header::CACHE_CONTROL], "no-cache");
}

// Given: a build that embedded no dist
// Then: the table is empty and there is nothing to serve
#[test]
fn a_build_without_a_dist_carries_no_file() {
    if std::env::var_os("EVORCH_WEB_DIST").is_none() {
        assert!(dist_files().is_empty());
    } else {
        assert!(dist_files().iter().any(|file| file.path == "index.html"));
    }
}
