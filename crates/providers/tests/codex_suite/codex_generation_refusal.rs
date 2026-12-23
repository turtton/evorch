//! The Codex client says before any send which models it refuses, with the send's own text.

#[allow(dead_code)]
#[path = "../support/codex.rs"]
mod codex_support;
#[allow(dead_code)]
#[path = "../support/codex_contract.rs"]
mod contract_support;
#[allow(dead_code)]
#[path = "../support/mod.rs"]
mod support;

use codex_support::{client, request};
use contract_support::seeded_store;
use providers::{ProviderAuth, ProviderClient, ProviderError};
use wiremock::MockServer;

// Given: Kimi and Moonshot model names (also behind a vendor prefix, in any case) and a GPT model
// When: the client is asked before any send and the same request is then sent
// Then: the Kimi names are refused with the very text the send fails with, before any HTTP
//       request, and the GPT model is not refused
#[tokio::test]
async fn codex_generation_refusal_names_kimi_models_as_the_send_does() {
    let server = MockServer::start().await;
    codex_support::mount_empty_catalog(&server).await;
    let client = client(&server, seeded_store());
    for model in ["kimi-k2", "moonshot-v1", "vendor/Kimi-x"] {
        let mut input = request();
        input.model = model.to_owned();
        let asked = client.generation_refusal(&input);
        let error = client
            .send(&ProviderAuth::new(""), &input)
            .await
            .expect_err("a Kimi model is refused by the send");
        let ProviderError::Request(sent) = error else {
            panic!("{model}: {error}");
        };
        assert_eq!(asked.as_deref(), Some(sent.as_str()), "{model}");
    }
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "nothing reaches the backend"
    );
    for model in ["gpt-5.4", "gpt-5.5-codex"] {
        let mut input = request();
        input.model = model.to_owned();
        assert_eq!(client.generation_refusal(&input), None, "{model}");
    }
}
