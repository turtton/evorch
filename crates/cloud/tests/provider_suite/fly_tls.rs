//! Exec over TLS on a loopback socket, on the path production takes. The server holds each
//! answer until it has the client's bytes, so a frame that was written and not flushed stops
//! the test.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use async_trait::async_trait;
use cloud::{
    CloudError, CloudProvider, EnvironmentId, ExecOutcome, ExecSpec, FlyProvider, FlyTestEndpoints,
    WsConnect, WsStream,
};
use rcgen::{CertifiedKey, generate_simple_self_signed};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::{self, RootCertStore, ServerConfig};
use url::Url;

use crate::support::fly_fake::{
    IDENTITY, TOKEN, credentials, exit, read_frame, read_request, session_info, stream_message,
    switching,
};

struct Loopback(SocketAddr);

#[async_trait]
impl WsConnect for Loopback {
    async fn connect(&self) -> io::Result<Box<dyn WsStream>> {
        Ok(Box::new(TcpStream::connect(self.0).await?))
    }
}

/// A certificate for the one host the client names, and its key.
fn certificate() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    let CertifiedKey { cert, signing_key } =
        generate_simple_self_signed(vec!["api.sprites.dev".to_owned()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(signing_key.serialize_der());
    (cert.der().clone(), key.into())
}

async fn serve(socket: TcpStream, acceptor: TlsAcceptor) {
    let Ok(mut socket) = acceptor.accept(socket).await else {
        return;
    };
    let Some(request) = read_request(&mut socket).await else {
        return;
    };
    let mut answer = switching(&request);
    answer.extend(session_info());
    socket.write_all(&answer).await.unwrap();
    socket.flush().await.unwrap();
    if request.values("cmd")[0] == "cat" {
        assert_eq!(
            request.header("authorization"),
            Some(format!("Bearer {TOKEN}").as_str())
        );
        assert_eq!(
            read_frame(&mut socket).await.unwrap(),
            (2, b"\0abc".to_vec())
        );
        assert_eq!(read_frame(&mut socket).await.unwrap(), (2, vec![4]));
        socket.write_all(&stream_message(1, b"abc")).await.unwrap();
    }
    socket.write_all(&exit(0)).await.unwrap();
    socket.flush().await.unwrap();
    while read_frame(&mut socket).await.is_some() {}
}

async fn server(certificate: CertificateDer<'static>, key: PrivateKeyDer<'static>) -> SocketAddr {
    let config =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key)
            .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(serve(socket, acceptor.clone()));
        }
    });
    address
}

fn trusting(
    address: SocketAddr,
    trusted: CertificateDer<'static>,
) -> (FlyProvider, tempfile::TempDir) {
    let (credentials, store) = credentials(TOKEN);
    let mut roots = RootCertStore::empty();
    roots.add(trusted).unwrap();
    let provider = FlyProvider::with_test_endpoints(
        credentials,
        IDENTITY,
        FlyTestEndpoints {
            rest_base: Url::parse("http://127.0.0.1:9").unwrap(),
            ws: Arc::new(Loopback(address)),
            workspace_base: "/base".into(),
            tls_roots: Some(roots),
            probe: None,
        },
    );
    (provider, store)
}

#[tokio::test]
async fn an_exec_runs_over_tls() {
    let (cert, key) = certificate();
    let address = server(cert.clone(), key).await;
    let (provider, _store) = trusting(address, cert);
    let spec = ExecSpec::new(["cat"]).unwrap();
    let mut stream = provider
        .exec(&EnvironmentId::new("box"), &spec)
        .await
        .unwrap();
    stream.stdin.write_all(b"abc").await.unwrap();
    stream.stdin.shutdown().await.unwrap();
    let mut output = Vec::new();
    stream.stdout.read_to_end(&mut output).await.unwrap();
    assert_eq!(output, b"abc");
    assert_eq!(stream.control.wait().await.unwrap(), ExecOutcome::Exited(0));
}

#[tokio::test]
async fn an_untrusted_certificate_is_unreachable() {
    let (cert, key) = certificate();
    let address = server(cert, key).await;
    let (provider, _store) = trusting(address, certificate().0);
    let spec = ExecSpec::new(["cat"]).unwrap();
    let error = provider
        .exec(&EnvironmentId::new("box"), &spec)
        .await
        .unwrap_err();
    assert!(matches!(error, CloudError::Unreachable { .. }), "{error:?}");
}
