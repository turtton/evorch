//! The quota reader uses the Codex CLI's own login (`auth.json`) and nothing of evorch's: it
//! only reads that file, never refreshes or writes anything, whatever the usage endpoint answers.

use std::path::{Path, PathBuf};

#[path = "codex_quota/label.rs"]
mod label;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use providers::provider::codex::quota::{CodexQuotaClient, QuotaConfig, QuotaError, QuotaSource};
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn usage() -> serde_json::Value {
    json!({"plan_type":"plus", "rate_limit": {
        "primary_window":{"used_percent":25.0,"limit_window_seconds":18000,"reset_at":2000000000},
        "secondary_window":{"used_percent":40.0,"limit_window_seconds":604800,"reset_at":2000600000}
    }, "code_review_rate_limit":{"used_percent":10.0,"limit_window_seconds":604800,"reset_at":2000600000}})
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn jwt(claims: &serde_json::Value) -> String {
    format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()))
}

/// A Codex CLI auth file whose access token expires `expires_in` seconds from now.
fn auth_file(directory: &Path, expires_in: i64) -> PathBuf {
    let exp = u64::try_from(i64::try_from(now()).unwrap() + expires_in).unwrap();
    let file = directory.join("auth.json");
    std::fs::write(
        &file,
        json!({
            "OPENAI_API_KEY": null,
            "tokens": {
                "id_token": "unused",
                "access_token": jwt(&json!({"exp": exp, "marker": "cli-access"})),
                "refresh_token": "cli-refresh-token",
                "account_id": "cli-account"
            },
            "last_refresh": "2026-01-01T00:00:00Z"
        })
        .to_string(),
    )
    .unwrap();
    file
}

fn client(server: &MockServer, auth: Option<PathBuf>) -> CodexQuotaClient {
    CodexQuotaClient::new(QuotaConfig {
        wham_endpoint: format!("{}/backend-api/wham/usage", server.uri()),
        cli_auth_path: auth,
        ..QuotaConfig::default()
    })
    .unwrap()
}

async fn mount_usage(server: &MockServer, response: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path("/backend-api/wham/usage"))
        .respond_with(response)
        .mount(server)
        .await;
}

// Given: the Codex CLI's auth file / When: quota is fetched / Then: its access token and account id
// reach the usage endpoint, the numbers are read, and the file is left byte for byte as it was
#[tokio::test]
async fn quota_reads_with_the_cli_token_and_leaves_the_file_alone() {
    let directory = tempfile::tempdir().unwrap();
    let file = auth_file(directory.path(), 3_600);
    let before = std::fs::read(&file).unwrap();
    let token =
        serde_json::from_slice::<serde_json::Value>(&before).unwrap()["tokens"]["access_token"]
            .as_str()
            .unwrap()
            .to_owned();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/backend-api/wham/usage"))
        .and(header("authorization", format!("Bearer {token}").as_str()))
        .and(header("chatgpt-account-id", "cli-account"))
        .and(header("originator", "evorch"))
        .respond_with(ResponseTemplate::new(200).set_body_json(usage()))
        .expect(1)
        .mount(&server)
        .await;
    let mut client = client(&server, Some(file.clone()));

    let snapshot = client.fetch_quota().await.expect("quota is read");

    assert_eq!(snapshot.source, QuotaSource::Wham);
    assert_eq!(snapshot.quota.plan.as_deref(), Some("plus"));
    assert!(snapshot.quota.primary.is_some() && snapshot.quota.secondary.is_some());
    assert_eq!(
        std::fs::read(&file).unwrap(),
        before,
        "the file is read only"
    );
    for entry in std::fs::read_dir(directory.path()).unwrap() {
        assert_eq!(
            entry.unwrap().file_name(),
            "auth.json",
            "nothing else is written"
        );
    }
}

// Given: the usage endpoint rejects the token / When: quota is fetched / Then: an HTTP status error
// without the body, no request but the usage one (no token endpoint), and the file is untouched
#[tokio::test]
async fn a_rejected_token_neither_refreshes_nor_writes() {
    for status in [401, 403, 500] {
        let directory = tempfile::tempdir().unwrap();
        let file = auth_file(directory.path(), 3_600);
        let before = std::fs::read(&file).unwrap();
        let server = MockServer::start().await;
        mount_usage(
            &server,
            ResponseTemplate::new(status).set_body_string("secret-body"),
        )
        .await;
        let mut client = client(&server, Some(file.clone()));

        let error = client.fetch_quota().await.expect_err("rejected");

        assert!(
            matches!(error, QuotaError::HttpStatus(s) if s == status),
            "{error:?}"
        );
        assert!(!format!("{error:?}").contains("secret-body"));
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "only the usage request is made");
        assert_eq!(requests[0].url.path(), "/backend-api/wham/usage");
        assert_eq!(std::fs::read(&file).unwrap(), before);
    }
}

// Given: an expired or expiring token / When: quota is fetched / Then: unavailable, with no request
// at all (no refresh, no usage request) and the file untouched
#[tokio::test]
async fn an_expiring_token_is_unavailable_without_any_request() {
    for expires_in in [-3_600_i64, 0, 30] {
        let directory = tempfile::tempdir().unwrap();
        let file = auth_file(directory.path(), expires_in);
        let before = std::fs::read(&file).unwrap();
        let server = MockServer::start().await;
        mount_usage(&server, ResponseTemplate::new(200).set_body_json(usage())).await;
        let mut client = client(&server, Some(file.clone()));

        let error = client.fetch_quota().await.expect_err("unavailable");

        assert!(
            matches!(error, QuotaError::TokenUnavailable),
            "{expires_in}: {error:?}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
        assert_eq!(std::fs::read(&file).unwrap(), before);
    }
}

// Given: no auth file, no path, an unreadable file and one without a token / When: quota is fetched
// Then: credentials unavailable and nothing is contacted
#[tokio::test]
async fn a_missing_or_unusable_file_is_credentials_unavailable() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let write = |name: &str, text: &str| {
        let file = directory.path().join(name);
        std::fs::write(&file, text).unwrap();
        file
    };
    for auth in [
        None,
        Some(directory.path().join("absent.json")),
        Some(write("garbage.json", "not json")),
        Some(write(
            "apikey.json",
            r#"{"OPENAI_API_KEY":"sk-x","tokens":null}"#,
        )),
        Some(write("empty.json", r#"{"tokens":{"access_token":""}}"#)),
    ] {
        let mut client = client(&server, auth.clone());

        let error = client.fetch_quota().await.expect_err("unavailable");

        assert!(
            matches!(error, QuotaError::Credentials),
            "{auth:?}: {error:?}"
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

// Given: a shape the endpoint should not return / When: quota is fetched / Then: a protocol error without the body
#[tokio::test]
async fn an_unexpected_body_is_a_protocol_error() {
    let directory = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    mount_usage(
        &server,
        ResponseTemplate::new(200).set_body_string("secret-not-json"),
    )
    .await;
    let mut client = client(&server, Some(auth_file(directory.path(), 3_600)));

    let error = client.fetch_quota().await.expect_err("protocol");

    assert!(matches!(error, QuotaError::Protocol(_)), "{error:?}");
    assert!(!format!("{error:?}").contains("secret-not-json"));
}

// Given: the quota module / When: its source is searched / Then: no app-server transport is left,
// and evorch's own Codex sign-in is not touched by the quota path
#[test]
fn no_app_server_transport_and_no_signin_dependency_remain() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/provider/codex");
    let sources = ["quota.rs", "quota/wire.rs", "quota/cli_credentials.rs"]
        .map(|file| std::fs::read_to_string(root.join(file)).unwrap());
    for source in &sources {
        assert!(!source.contains("app_server") && !source.contains("AppServer"));
        assert!(!source.contains("SiwcAccount") && !source.contains("siwc::"));
        // The Codex CLI's client id and token endpoint are not evorch's to use.
        assert!(!source.contains("app_EMoamEEZ73f0CkXaXp7hrann"));
        assert!(!source.contains("oauth/token"));
    }
    assert!(!root.join("quota/rpc.rs").exists());
}
