//! The 127.0.0.1 listener against a real TCP client.

use std::time::Duration;

use providers::provider::codex::siwc::{LoginCallback, LoopbackServer, SiwcError};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::support::{HOST_ID, Issuer, MemStore, account, query};

async fn browser(server: &LoopbackServer, target: &str) -> String {
    let port = server
        .redirect_uri()
        .split(':')
        .nth(2)
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .to_owned();
    let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
        .await
        .unwrap();
    stream
        .write_all(
            format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

// Given: a bound listener and a started sign-in / When: the browser is redirected with a good callback / Then: the code and client id are returned and the browser gets 200
#[tokio::test]
async fn a_good_redirect_is_received() {
    let issuer = Issuer::start().await;
    let server = LoopbackServer::bind_addr("127.0.0.1:0".parse().unwrap()).unwrap();
    let account = account(MemStore::empty(), &issuer);
    let request = account
        .begin_login(HOST_ID, &server.redirect_uri())
        .await
        .unwrap();
    let state = query(request.authorize_url())["state"].clone();

    let target = format!("/auth/callback?code=abc&state={state}&client_id=issued");
    let (callback, response) = tokio::join!(
        server.wait_for_callback(&request, Duration::from_secs(10)),
        browser(&server, &target)
    );

    assert_eq!(
        callback,
        Ok(LoginCallback::Code {
            code: "abc".into(),
            client_id: Some("issued".into())
        })
    );
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
}

// Given: a bad state, another path, and a denial / When: the browser is redirected / Then: 400 and CallbackRejected for the first two, Declined for the denial
#[tokio::test]
async fn bad_redirects_are_refused_with_400() {
    let issuer = Issuer::start().await;
    let server = LoopbackServer::bind_addr("127.0.0.1:0".parse().unwrap()).unwrap();
    let account = account(MemStore::empty(), &issuer);
    let request = account
        .begin_login(HOST_ID, &server.redirect_uri())
        .await
        .unwrap();
    let state = query(request.authorize_url())["state"].clone();

    for target in [
        "/auth/callback?code=abc&state=wrong".to_owned(),
        "/favicon.ico".to_owned(),
    ] {
        let (callback, response) = tokio::join!(
            server.wait_for_callback(&request, Duration::from_secs(10)),
            browser(&server, &target)
        );
        assert_eq!(callback, Err(SiwcError::CallbackRejected), "{target}");
        assert!(response.starts_with("HTTP/1.1 400"), "{target}: {response}");
    }
    let target = format!("/auth/callback?error=access_denied&state={state}");
    let (callback, response) = tokio::join!(
        server.wait_for_callback(&request, Duration::from_secs(10)),
        browser(&server, &target)
    );
    assert_eq!(callback, Ok(LoginCallback::Declined));
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
}

// Given: nobody connects / When: waiting with a short timeout / Then: Timeout
#[tokio::test]
async fn waiting_times_out() {
    let issuer = Issuer::start().await;
    let server = LoopbackServer::bind_addr("127.0.0.1:0".parse().unwrap()).unwrap();
    let account = account(MemStore::empty(), &issuer);
    let request = account
        .begin_login(HOST_ID, &server.redirect_uri())
        .await
        .unwrap();
    assert_eq!(
        server
            .wait_for_callback(&request, Duration::from_millis(150))
            .await,
        Err(SiwcError::Timeout)
    );
}
