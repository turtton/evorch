use super::*;
use crate::network_guard::{DnsResolver, NetworkGuardError};
use std::net::IpAddr;
#[path = "../../../tests/common/mod.rs"]
mod common;
use common::{FixtureServer, TestResult, response_with_status};

struct Dns(Vec<IpAddr>);

#[async_trait::async_trait]
impl DnsResolver for Dns {
    async fn resolve(&self, name: &str) -> Result<Vec<IpAddr>, NetworkGuardError> {
        assert_eq!(name, "fixture.test.");
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn public_ipv4_never_hides_an_internal_ipv6_answer() -> TestResult {
    use hickory_resolver::{
        Hosts, TokioResolver, config::ResolverConfig, name_server::TokioConnectionProvider,
    };
    let mut hosts = Hosts::default();
    hosts.read_hosts_conf(&b"1.1.1.1 mixed.example.org\nfd00::1 mixed.example.org\n"[..])?;
    let builder = TokioResolver::builder_with_config(
        ResolverConfig::new(),
        TokioConnectionProvider::default(),
    );
    let resolver = super::super::HickoryResolver::reviewed_with_hosts(builder, hosts);
    let answers = resolver.resolve("mixed.example.org.").await?;
    assert!(answers.contains(&"1.1.1.1".parse()?));
    assert!(answers.contains(&"fd00::1".parse()?));
    let guard = NetworkGuard::with_resolver(Arc::new(resolver));
    let read = PublicRead::parse("curl https://mixed.example.org/").unwrap();
    assert!(matches!(
        guard.prepare_public(read).await,
        Err(Failure::Destination)
    ));
    Ok(())
}

#[tokio::test]
async fn one_private_result_disqualifies_the_entire_answer() {
    for addresses in [
        vec![],
        vec!["127.0.0.1"],
        vec!["1.1.1.1", "10.0.0.1"],
        vec!["::ffff:127.0.0.1", "2606:4700:4700::1111"],
        vec!["1.1.1.1"; 65],
    ] {
        let guard = NetworkGuard::with_resolver(Arc::new(Dns(addresses
            .into_iter()
            .map(|s| s.parse().unwrap())
            .collect())));
        let read = PublicRead::parse("curl https://fixture.test").unwrap();
        assert!(matches!(
            guard.prepare_public(read).await,
            Err(Failure::Destination)
        ));
    }
    let guard = NetworkGuard::with_resolver(Arc::new(Dns(vec!["1.1.1.1".parse().unwrap()])));
    let read = PublicRead::parse("curl https://fixture.test").unwrap();
    // Resolution and client preparation are independent of sending.
    assert!(guard.prepare_public(read).await.is_ok());
}

async fn read(server: &FixtureServer, command: &str) -> Result<Vec<u8>, Failure> {
    // Only this test binds a reviewed host to a local TLS fixture.
    let guard = NetworkGuard::with_resolver_and_root_certificate(
        Arc::new(Dns(vec![])),
        server.certificate(),
    );
    let port = reqwest::Url::parse(&server.url("/"))
        .unwrap()
        .port()
        .unwrap();
    let peer = SocketAddr::new(server.resolver_addr(), port);
    let read = PublicRead::parse(command).unwrap();
    guard.prepare_at(&read, peer)?.send().await
}

#[tokio::test]
async fn exactly_one_request_uses_the_reviewed_method_path_and_tls_name() -> TestResult {
    let server = FixtureServer::start(|path| {
        assert_eq!(path, "/checked");
        response_with_status(
            "200 OK",
            &[
                "Set-Cookie: private=do-not-forward".into(),
                "Content-Type: text/plain; charset=utf-8".into(),
                "Content-Length: 2".into(),
            ],
            b"OK",
        )
    })
    .await?;
    assert_eq!(
        read(&server, "curl https://fixture.test/checked")
            .await
            .unwrap(),
        b"OK"
    );
    let requests = server.captured_requests();
    assert_eq!(requests.len(), 1);
    let request = String::from_utf8_lossy(&requests[0]).to_ascii_lowercase();
    assert!(request.starts_with("get /checked http/1.1\r\n"));
    assert!(request.contains("\r\nhost: fixture.test\r\n"));
    assert!(!request.contains("cookie:") && !request.contains("authorization:"));
    assert_eq!(
        read(&server, "curl --head https://fixture.test/checked")
            .await
            .unwrap(),
        b"HTTP 200\ncontent-length: 2\ncontent-type: text/plain\n"
    );
    assert_eq!(server.captured_requests().len(), 2);
    assert!(server.captured_requests()[1].starts_with(b"HEAD /checked HTTP/1.1"));
    assert_eq!(
        read(&server, "curl https://other.test/checked").await,
        Err(Failure::Transport)
    );
    assert_eq!(server.captured_requests().len(), 2);
    Ok(())
}

#[tokio::test]
async fn approved_query_is_sent_once_in_its_original_order_and_case() -> TestResult {
    const TARGET: &str = "/items?q=Upper_~.1-A&sort=Z&page=2";
    let server = FixtureServer::start(|path| {
        assert_eq!(path, TARGET);
        response_with_status("200 OK", &["Content-Length: 0".into()], b"")
    })
    .await?;
    for (command, method) in [("curl", "GET"), ("curl --head", "HEAD")] {
        read(
            &server,
            &format!(r#"{command} "https://fixture.test{TARGET}""#),
        )
        .await
        .unwrap();
        let requests = server.captured_requests();
        assert_eq!(requests.len(), if method == "GET" { 1 } else { 2 });
        let request = requests.last().unwrap();
        assert!(request.starts_with(format!("{method} {TARGET} HTTP/1.1\r\n").as_bytes()));
    }
    Ok(())
}

#[tokio::test]
async fn never_follow_a_redirect_or_expose_remote_diagnostics() -> TestResult {
    let server = FixtureServer::start(|_| {
        response_with_status(
            "302 Found",
            &[
                "Location: https://fixture.test/secret".into(),
                "Content-Length: 0".into(),
            ],
            b"",
        )
    })
    .await?;
    let result = read(&server, r#"curl "https://fixture.test/entry?q=private""#)
        .await
        .unwrap_err();
    assert_eq!(result, Failure::Status(302));
    assert_eq!(result.diagnostic(), "HTTPS request returned HTTP 302");
    assert_eq!(server.captured_requests().len(), 1);
    Ok(())
}

#[tokio::test]
async fn never_retry_or_forward_an_oversized_or_encoded_response() -> TestResult {
    for header in [
        "Content-Length: 5242881".to_owned(),
        "Content-Encoding: gzip".to_owned(),
        format!("X-Long: {}", "a".repeat(16500)),
    ] {
        let server = FixtureServer::start(move |_| {
            response_with_status("200 OK", std::slice::from_ref(&header), b"")
        })
        .await?;
        assert_eq!(
            read(&server, "curl https://fixture.test/").await,
            Err(Failure::Response)
        );
        assert_eq!(server.captured_requests().len(), 1);
    }
    Ok(())
}
