//! [`DestinationChecks`] on the guard itself: what `LimitsOnly` opens and what it keeps.

use std::{
    net::{IpAddr, Ipv4Addr},
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use reqwest::{Url, header::HeaderMap};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use super::*;

/// `blocked.test` resolves to loopback first and a CGNAT address second, so a request that
/// is allowed to connect reaches the local server without leaving the host. `metadata.test`
/// resolves to the cloud metadata address.
struct Names;

#[async_trait]
impl DnsResolver for Names {
    async fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, NetworkGuardError> {
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        Ok(match host {
            "blocked.test" => vec![loopback, IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))],
            "metadata.test" => vec![IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))],
            _ => vec![loopback],
        })
    }
}

/// A plain HTTP server. It records the request line of every HTTP request; a connection that
/// starts with anything else, such as a TLS hello, is dropped unrecorded.
struct Server {
    port: u16,
    requests: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                tokio::spawn(serve(stream, seen.clone()));
            }
        });
        Self {
            port,
            requests,
            task,
        }
    }

    fn url(&self, host: &str, path: &str) -> String {
        format!("http://{host}:{}{path}", self.port)
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.requests.lock().unwrap())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(mut stream: TcpStream, requests: Arc<Mutex<Vec<String>>>) {
    let mut received = Vec::new();
    let mut chunk = [0; 4096];
    let request = loop {
        let Ok(read @ 1..) = stream.read(&mut chunk).await else {
            return;
        };
        received.extend_from_slice(&chunk[..read]);
        if !b"GET ".starts_with(&received[..received.len().min(4)])
            && !b"POST".starts_with(&received[..received.len().min(4)])
        {
            return;
        }
        let text = String::from_utf8_lossy(&received).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, value)| value.trim().parse().unwrap());
            if body.len() >= length {
                break text;
            }
        }
    };
    let line = request.lines().next().unwrap_or_default().to_owned();
    requests.lock().unwrap().push(line.clone());
    let path = line.split(' ').nth(1).unwrap_or("/");
    let response = if let Some(hop) = path.strip_prefix("/hop/") {
        let hop: u32 = hop.parse().unwrap();
        redirect(&format!("/hop/{}", hop + 1))
    } else {
        match path {
            "/huge" => format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                MAX_RESPONSE_BYTES + 1
            ),
            "/to-ftp" => redirect("ftp://blocked.test/file"),
            "/post-redirect" => redirect("/ok"),
            _ => "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".into(),
        }
    };
    // The client may give up as soon as it has the head.
    let _ = stream.write_all(response.as_bytes()).await;
}

fn redirect(location: &str) -> String {
    format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
}

fn guard() -> NetworkGuard {
    NetworkGuard::with_resolver(Arc::new(Names))
}

async fn post(
    guard: &NetworkGuard,
    url: &str,
    checks: DestinationChecks,
) -> Result<GuardedResponse, NetworkGuardError> {
    guard
        .post_json_with(url, HeaderMap::new(), &serde_json::json!({}), checks)
        .await
}

#[tokio::test]
async fn limits_only_reaches_plain_http_on_loopback_that_enforced_refuses() {
    let server = Server::start().await;
    let guard = guard();
    let url = server.url("127.0.0.1", "/ok");

    let fetched = guard
        .get_with(&url, DestinationChecks::LimitsOnly)
        .await
        .expect("plain HTTP is allowed");
    assert_eq!(fetched.body, b"ok");
    assert_eq!(fetched.final_url.scheme(), "http");
    post(&guard, &url, DestinationChecks::LimitsOnly)
        .await
        .expect("plain HTTP POST is allowed");
    assert_eq!(server.take(), ["GET /ok HTTP/1.1", "POST /ok HTTP/1.1"]);

    for result in [
        guard.get(&url).await,
        guard.get_with(&url, DestinationChecks::Enforced).await,
        post(&guard, &url, DestinationChecks::Enforced).await,
    ] {
        assert!(matches!(
            result,
            Err(NetworkGuardError::HttpsConnectFailed(_))
        ));
    }
    assert!(server.take().is_empty());
}

#[tokio::test]
async fn limits_only_keeps_limits() {
    let server = Server::start().await;
    let guard = guard();
    let get = async |url: String| {
        guard
            .get_with(&url, DestinationChecks::LimitsOnly)
            .await
            .expect_err("still refused")
    };

    assert!(matches!(
        get(server.url("blocked.test", "/huge")).await,
        NetworkGuardError::ResponseTooLarge { .. }
    ));
    server.take();
    assert!(matches!(
        get(server.url("blocked.test", "/hop/0")).await,
        NetworkGuardError::TooManyRedirects
    ));
    assert_eq!(server.take().len(), MAX_REDIRECTS as usize + 1);
    for url in ["file:///etc/passwd", "ftp://blocked.test/file"] {
        assert!(matches!(
            get(url.into()).await,
            NetworkGuardError::NotHttpScheme { .. }
        ));
    }
    assert!(matches!(
        get(server.url("blocked.test", "/to-ftp")).await,
        NetworkGuardError::NotHttpScheme { .. }
    ));
    assert!(matches!(
        post(
            &guard,
            &server.url("blocked.test", "/post-redirect"),
            DestinationChecks::LimitsOnly,
        )
        .await,
        Err(NetworkGuardError::RedirectOnPost { .. })
    ));
}

#[tokio::test]
async fn checks_are_per_call_on_a_shared_guard() {
    let server = Server::start().await;
    let guard = guard();
    let url = server.url("blocked.test", "/ok");
    let blocked = |result: Result<GuardedResponse, NetworkGuardError>| {
        matches!(result, Err(NetworkGuardError::BlockedIp { .. }))
    };

    // A relaxed request leaves nothing behind for the next one.
    guard
        .get_with(&url, DestinationChecks::LimitsOnly)
        .await
        .expect("blocked address is allowed");
    assert!(blocked(guard.get(&url.replace("http:", "https:")).await));
    // Concurrent requests each follow their own choice.
    let (relaxed, enforced) = tokio::join!(
        guard.get_with(&url, DestinationChecks::LimitsOnly),
        guard.get_with(&url, DestinationChecks::Enforced),
    );
    relaxed.expect("relaxed request");
    assert!(blocked(enforced));
    assert_eq!(server.take().len(), 2);
    // The check used for the browser is never relaxed.
    let metadata = Url::parse("https://metadata.test/").unwrap();
    assert!(matches!(
        guard.check_destination(&metadata).await,
        Err(NetworkGuardError::BlockedIp { .. })
    ));
}

#[test]
fn refuses_only_under_enforced() {
    for addr in ["169.254.169.254", "100.64.0.1", "fe80::1"] {
        let addr: IpAddr = addr.parse().unwrap();
        assert!(DestinationChecks::Enforced.refuses(&IpPolicy, addr));
        assert!(!DestinationChecks::LimitsOnly.refuses(&IpPolicy, addr));
    }
}
