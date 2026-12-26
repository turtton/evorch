//! The token's accepted range, and that no lower error's text reaches `Display`, `Debug` or
//! the log.

#![cfg(unix)]

use std::error::Error as _;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use cloud::local::{LocalOptions, LocalProvider};
use cloud::token::{self, Token};
use cloud::{
    CloudError, CloudErrorKind, CloudProvider, CreateSpec, EnvironmentName, ProviderKind, RelPath,
    UploadReject,
};
use sandbox::{CredentialError, CredentialStore, FileCredentialStore};
use secret_guard::SecretRedactor;
use tokio::io::{AsyncRead, ReadBuf};

const SENTINEL: &str = "sentinel-detail-5f2c";

#[test]
fn a_token_is_8_to_8192_printable_ascii_characters() {
    for rejected in [
        "1234567".to_owned(),
        "a".repeat(8193),
        "        ".to_owned(),
        "abcd\tefgh".to_owned(),
        "abcd\nefgh".to_owned(),
        "abcdefg\u{7f}".to_owned(),
        "abcdefgh\u{e9}".to_owned(),
    ] {
        let error = Token::parse(&rejected).unwrap_err();
        assert_eq!(error.kind(), CloudErrorKind::InvalidInput);
    }
    assert_eq!(Token::parse("12345678").unwrap().expose(), "12345678");
    assert!(Token::parse(&"a".repeat(8192)).is_ok());
    assert_eq!(Token::parse("  abcdefgh\n").unwrap().expose(), "abcdefgh");
    assert_eq!(Token::parse("abc defg").unwrap().expose(), "abc defg");
}

#[test]
fn the_shortest_token_is_covered_by_the_redactor_and_hidden_in_debug() {
    let token = Token::parse("k3y-0001").unwrap();
    let redactor = SecretRedactor::with_known_values([token.expose().to_owned()]);
    let redacted = redactor.redact("header k3y-0001 end");
    assert!(!redacted.text.contains("k3y-0001"), "{}", redacted.text);
    assert!(!format!("{token:?}").contains("k3y-0001"));
}

#[test]
fn the_token_is_stored_per_config_identity() {
    let dir = tempfile::tempdir().unwrap();
    let store = FileCredentialStore::open(dir.path()).unwrap();
    let identity = "0123456789abcdef".repeat(4);
    let first = token::key(ProviderKind::Fly, &identity);
    assert_eq!(first, "evorch-cloud-fly-0123456789abcdef0123456789abcdef");
    assert!(config::is_cloud_account(&first));
    let other = token::key(ProviderKind::Fly, &"f".repeat(64));

    assert!(matches!(
        token::load(&store, &first),
        Err(CloudError::TokenMissing)
    ));
    token::store(&store, &first, &Token::parse("abcdefgh").unwrap()).unwrap();
    assert!(token::is_set(&store, &first).unwrap());
    assert!(!token::is_set(&store, &other).unwrap());
    assert_eq!(token::load(&store, &first).unwrap().expose(), "abcdefgh");
    token::delete(&store, &first).unwrap();
    token::delete(&store, &first).unwrap();
    assert_eq!(store.get(&first).unwrap(), None);
}

fn assert_hidden(error: &CloudError) {
    for text in [
        error.to_string(),
        format!("{error:?}"),
        format!("{error:#?}"),
    ] {
        assert!(!text.contains(SENTINEL), "{text}");
    }
}

#[test]
fn lower_errors_are_kept_as_sources_and_not_printed() {
    let credential = CloudError::Credential(CredentialError::Io {
        detail: SENTINEL.to_owned(),
    });
    let local = CloudError::Io {
        op: cloud::Op::Exec,
        source: io::Error::other(SENTINEL),
    };
    let upload = CloudError::UploadRejected {
        reason: UploadReject::SourceFailed(io::Error::other(SENTINEL)),
    };
    for error in [&credential, &local, &upload] {
        assert_hidden(error);
    }

    let source = credential.source().unwrap();
    assert!(source.downcast_ref::<CredentialError>().is_some());
    let source = local.source().unwrap();
    assert!(source.downcast_ref::<io::Error>().is_some());
    let reason = upload.source().unwrap();
    assert!(reason.downcast_ref::<UploadReject>().is_some());
    let cause = reason.source().unwrap();
    assert_eq!(
        cause.downcast_ref::<io::Error>().unwrap().to_string(),
        SENTINEL
    );
}

struct Broken;

impl AsyncRead for Broken {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::Error::other(SENTINEL)))
    }
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl io::Write for Log {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_failed_upload_logs_only_its_classification() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    // The test runtime has one thread, so the upload logs through this default.
    let _default = tracing::subscriber::set_default(subscriber);

    let root = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(root.path(), LocalOptions::default());
    let env = provider
        .create(&CreateSpec {
            name: EnvironmentName::new("log").unwrap(),
        })
        .await
        .unwrap()
        .id;
    let error = provider
        .upload(
            &env,
            &RelPath::new("file").unwrap(),
            0o644,
            Box::new(Broken),
        )
        .await
        .unwrap_err();
    assert_hidden(&error);

    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(text.contains("upload-rejected"), "{text}");
    assert!(!text.contains(SENTINEL), "{text}");
}
