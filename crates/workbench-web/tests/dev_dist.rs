//! The development-only disk dist (feature `dev-dist`, #2397).
//!
//! The first test runs in every build: only a `dev-dist` build may follow the environment.
//! The others need the feature: `cargo nextest run -p workbench-web --features dev-dist`.

mod common;

use common::FakeBackend;
use std::process::Command;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use workbench_web::{WebServer, WebServerConfig, dist_files};

const DEV_DIST_ENV: &str = "EVORCH_WEB_DEV_DIST_DIR";
/// Marks the process that the environment test started for itself.
const CHILD_ENV: &str = "EVORCH_TEST_DEV_DIST_CHILD";

const FROM_DISK: &str = "<!doctype html>from disk";

// Given: a directory with a page, named by the environment of the server process
// When: the real server is started and asked for the page
// Then: a `dev-dist` build serves the directory; any other build serves what it embedded
#[test]
fn only_a_dev_dist_build_follows_the_environment() {
    if std::env::var_os(CHILD_ENV).is_some() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(serve_under_the_environment());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("index.html"), FROM_DISK).unwrap();
    // The variable is process wide, so it is set on a process of its own, not on this one.
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "only_a_dev_dist_build_follows_the_environment",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .env(DEV_DIST_ENV, dir.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn serve_under_the_environment() {
    let config = WebServerConfig {
        enabled: true,
        bind: ([127, 0, 0, 1], 0).into(),
        ..Default::default()
    };
    let server = WebServer::start(config, Arc::new(FakeBackend::new()))
        .await
        .unwrap()
        .unwrap();
    let address = server.local_addr();
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    let request = format!("GET / HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    server.shutdown().await.unwrap();

    let body_at = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let body = &response[body_at..];
    if cfg!(feature = "dev-dist") {
        assert_eq!(body, FROM_DISK.as_bytes());
    } else if let Some(index) = dist_files().iter().find(|file| file.path == "index.html") {
        assert_eq!(body, index.body);
    } else {
        assert!(String::from_utf8_lossy(body).contains("<h1>Web UI not built</h1>"));
    }
}

#[cfg(feature = "dev-dist")]
mod enabled {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use common::{body_bytes, get, send};
    use http::{StatusCode, header};
    use std::path::Path;
    use workbench_web::{DistFile, WebApp};

    const HASHED: &str = "app.0123456789ab.js";

    fn router(dir: &Path) -> Router {
        WebApp::with_dist_dir(
            &WebServerConfig::default(),
            Arc::new(FakeBackend::new()),
            dir.to_owned(),
        )
        .unwrap()
        .router()
    }

    fn write(dir: &Path, name: &str, body: &str) {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    async fn fetch(router: &Router, uri: &str, accept: Option<&str>) -> http::Response<Body> {
        let mut request = get(uri);
        if let Some(accept) = accept {
            request = request.header(header::ACCEPT_ENCODING, accept);
        }
        send(router, request.body(Body::empty()).unwrap()).await
    }

    async fn text(response: http::Response<Body>) -> String {
        String::from_utf8(body_bytes(response).await).unwrap()
    }

    // Given: a running router over a dist directory
    // When: the directory is removed and built again, as scripts/build-web-ui.sh does
    // Then: the next request sees the new files
    #[tokio::test]
    async fn a_rebuild_is_visible_to_the_next_request() {
        let temp = tempfile::tempdir().unwrap();
        let dist = temp.path().join("dist");
        write(&dist, "index.html", "first page");
        write(&dist, HASHED, "first js");
        let router = router(&dist);
        assert_eq!(text(fetch(&router, "/", None).await).await, "first page");

        std::fs::remove_dir_all(&dist).unwrap();
        let missing = fetch(&router, "/", None).await;
        assert_eq!(missing.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            text(missing)
                .await
                .contains("cannot read the dev dist directory")
        );

        write(&dist, "index.html", "second page");
        write(&dist, "app.ba9876543210.js", "second js");
        assert_eq!(text(fetch(&router, "/", None).await).await, "second page");
        let new = fetch(&router, "/app.ba9876543210.js", None).await;
        assert_eq!(text(new).await, "second js");
        let old = fetch(&router, &format!("/{HASHED}"), None).await;
        assert_eq!(old.status(), StatusCode::NOT_FOUND);
    }

    // Given: the same dist, on disk and embedded
    // Then: the headers match, except that nothing read from disk is immutable
    #[tokio::test]
    async fn the_headers_are_those_of_the_embedded_dist_without_immutable_caching() {
        static EMBEDDED: &[DistFile] = &[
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
        ];
        let temp = tempfile::tempdir().unwrap();
        for file in EMBEDDED {
            write(
                temp.path(),
                file.path,
                std::str::from_utf8(file.body).unwrap(),
            );
        }
        let disk = router(temp.path());
        let embedded = WebApp::with_dist(
            &WebServerConfig::default(),
            Arc::new(FakeBackend::new()),
            EMBEDDED,
        )
        .unwrap()
        .router();
        let hashed = format!("/{HASHED}");
        for uri in ["/", hashed.as_str(), "/missing.js", "/next"] {
            for accept in [None, Some("gzip"), Some("br, gzip")] {
                let from_disk = fetch(&disk, uri, accept).await;
                let from_core = fetch(&embedded, uri, accept).await;
                assert_eq!(from_disk.status(), from_core.status(), "{uri} {accept:?}");
                let mut expected = from_core.headers().clone();
                if from_core.status() == StatusCode::OK {
                    expected.insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
                }
                assert_eq!(from_disk.headers(), &expected, "{uri} {accept:?}");
                assert_eq!(
                    body_bytes(from_disk).await,
                    body_bytes(from_core).await,
                    "{uri} {accept:?}"
                );
            }
        }
    }

    // Given: a dist directory with a secret beside it
    // When: paths climb out of it
    // Then: 404, and the secret is never in an answer
    #[tokio::test]
    async fn nothing_outside_the_directory_is_served() {
        let temp = tempfile::tempdir().unwrap();
        let dist = temp.path().join("dist");
        write(temp.path(), "secret", "top secret");
        write(&dist, "index.html", "page");
        write(&dist, "dist-manifest.json", "{}");
        write(&dist, "app.css", "plain css");
        write(&dist, "app.css.br", "brotli css");
        write(&dist, "sub/file.js", "nested");
        let router = router(&dist);
        let absolute = format!("/{}", temp.path().join("secret").display());
        for uri in [
            "/../secret",
            "/sub/../../secret",
            "/sub/../index.html",
            "/%2e%2e/secret",
            "/..%2fsecret",
            "/..\\secret",
            "/./index.html",
            "/sub//file.js",
            absolute.as_str(),
            "/dist-manifest.json",
            "/app.css.br",
            "/sub",
            "/index.html/file",
        ] {
            let response = fetch(&router, uri, Some("br, gzip")).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
            assert_eq!(text(response).await, "not found", "{uri}");
        }
        let nested = fetch(&router, "/sub/file.js", None).await;
        assert_eq!(text(nested).await, "nested");
    }

    // Given: symlinks that lead out of the directory, as a file, a directory and a variant
    // Then: they are not followed; a link that stays inside is
    #[cfg(unix)]
    #[tokio::test]
    async fn symlinks_do_not_lead_out_of_the_directory() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let dist = temp.path().join("dist");
        write(temp.path(), "outside/secret", "top secret");
        write(&dist, "index.html", "page");
        write(&dist, "app.css", "plain css");
        symlink(temp.path().join("outside/secret"), dist.join("leak")).unwrap();
        symlink(temp.path().join("outside"), dist.join("leakdir")).unwrap();
        symlink(temp.path().join("outside/secret"), dist.join("app.css.br")).unwrap();
        symlink("app.css", dist.join("alias.css")).unwrap();
        // The directory itself may be a link, for example to a build output.
        symlink(&dist, temp.path().join("linked")).unwrap();
        let router = router(&temp.path().join("linked"));
        for uri in ["/leak", "/leakdir/secret"] {
            let response = fetch(&router, uri, None).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
        }
        let css = fetch(&router, "/app.css", Some("br")).await;
        assert!(css.headers().get(header::CONTENT_ENCODING).is_none());
        assert_eq!(text(css).await, "plain css");
        let alias = fetch(&router, "/alias.css", None).await;
        assert_eq!(text(alias).await, "plain css");
    }

    // Given: a directory without a page, then files that cannot be read
    // Then: the answer says what is wrong
    #[cfg(unix)]
    #[tokio::test]
    async fn missing_and_unreadable_files_are_explained() {
        let temp = tempfile::tempdir().unwrap();
        let router = router(temp.path());
        let empty = fetch(&router, "/", None).await;
        assert_eq!(empty.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(text(empty).await.contains("no index.html"));

        // A link to itself cannot be resolved, whoever runs the test.
        std::os::unix::fs::symlink("loop.js", temp.path().join("loop.js")).unwrap();
        let broken = fetch(&router, "/loop.js", None).await;
        assert_eq!(broken.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(text(broken).await.starts_with("cannot read loop.js"));
    }

    // Given: a router over a dist directory
    // Then: the Host and cross-site checks refuse requests as they do for the embedded dist
    #[tokio::test]
    async fn the_browser_checks_still_apply() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "index.html", "page");
        let router = router(temp.path());
        for (name, value) in [
            ("host", "evil.example"),
            ("origin", "https://evil.example"),
            ("sec-fetch-site", "cross-site"),
        ] {
            let mut request = get("/").body(Body::empty()).unwrap();
            request.headers_mut().insert(
                header::HeaderName::from_static(name),
                value.parse().unwrap(),
            );
            let response = send(&router, request).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{name}");
        }
    }
}
