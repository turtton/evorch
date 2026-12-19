use std::sync::{Arc, Mutex};

use providers::provider::anthropic::{AnthropicClient, AnthropicConfig};
use providers::{HostedWebSearch, ProviderAuth};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::support::*;

#[tokio::test]
async fn cancellation_during_continuation_retains_only_completed_usage() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (requested, continuation_started) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut first, _) = listener.accept().await.unwrap();
        read_request(&mut first).await;
        let mut body = completed(json!([call("srv_one")]));
        body["stop_reason"] = json!("pause_turn");
        let body = body.to_string();
        first.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        drop(first);
        let (mut next, _) = listener.accept().await.unwrap();
        read_request(&mut next).await;
        requested.send(()).unwrap();
        let mut byte = [0; 1];
        assert_eq!(next.read(&mut byte).await.unwrap(), 0);
    });
    let client = AnthropicClient::new(AnthropicConfig {
        base_url: format!("http://{address}"),
        ..Default::default()
    })
    .unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let observed = recorded.clone();
    let mut request = request();
    request.usage_sink = Some(Arc::new(move |usage| observed.lock().unwrap().push(usage)));
    let search = tokio::spawn(async move {
        client
            .search(&ProviderAuth::new("dummy-key"), &request)
            .await
    });
    continuation_started.await.unwrap();
    search.abort();
    assert!(search.await.unwrap_err().is_cancelled());
    server.await.unwrap();
    assert_eq!(*recorded.lock().unwrap(), [usage()]);
}

async fn read_request(socket: &mut tokio::net::TcpStream) {
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let read = socket.read(&mut chunk).await.unwrap();
        assert_ne!(read, 0);
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            let headers = std::str::from_utf8(&bytes[..end]).unwrap();
            let content_length: usize = headers
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            if bytes.len() >= end + 4 + content_length {
                return;
            }
        }
    }
}
