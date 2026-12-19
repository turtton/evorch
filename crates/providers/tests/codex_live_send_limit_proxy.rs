//! The client of the live send limit ignores every proxy the environment names, where an ordinary
//! reqwest client (which the production client is built from) obeys them.
//!
//! Proxy variables are process-wide, so the test starts this same test binary as a child that
//! alone has them set, and compares what two loopback listeners saw. Nothing is waited for by
//! time: the child ends when both of its requests have been answered.

use std::{
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use providers::provider::codex::live_send_limit::limited_client;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

const CHILD_MARK: &str = "EVORCH_PROXY_PROBE_UPSTREAM";
const CHILD_TEST: &str = "the_probe_child_compares_a_plain_client_with_the_limited_one";

/// A listener that answers every request with 200 and counts the connections it accepted.
fn serving(listener: TcpListener) -> (Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let seen = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&seen);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            counted.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buffer = vec![0; 8192];
                let _ = stream.read(&mut buffer).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            });
        }
    });
    (seen, task)
}

// Given: every proxy variable names a loopback proxy / When: a plain reqwest client and the
// limited client each fetch a loopback upstream, in a child process / Then: the plain client's
// request reached the proxy and not the upstream, the limited client's reached the upstream and
// not the proxy
#[tokio::test]
async fn the_limited_client_never_uses_a_proxy_from_the_environment() {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let upstream_url = format!("http://{}/", upstream.local_addr().unwrap());
    let (proxied, proxy_task) = serving(proxy);
    let (direct, upstream_task) = serving(upstream);

    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", CHILD_TEST, "--ignored", "--nocapture"])
        .env(CHILD_MARK, &upstream_url);
    for name in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        child.env(name, &proxy_url);
    }
    child.env_remove("NO_PROXY").env_remove("no_proxy");
    let output = tokio::task::spawn_blocking(move || child.output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    proxy_task.abort();
    upstream_task.abort();

    assert_eq!(
        proxied.load(Ordering::SeqCst),
        1,
        "only the plain client's request went to the proxy"
    );
    assert_eq!(
        direct.load(Ordering::SeqCst),
        1,
        "only the limited client's request reached the upstream"
    );
}

#[tokio::test]
#[ignore = "run by the test above in a child process that has the proxy variables set"]
async fn the_probe_child_compares_a_plain_client_with_the_limited_one() {
    let Ok(upstream) = std::env::var(CHILD_MARK) else {
        return;
    };
    let plain = reqwest::Client::new().get(&upstream).send().await.unwrap();
    assert_eq!(plain.status(), 200, "the plain client reached the proxy");
    let limited = limited_client()
        .unwrap()
        .get(&upstream)
        .send()
        .await
        .unwrap();
    assert_eq!(limited.status(), 200);
}
