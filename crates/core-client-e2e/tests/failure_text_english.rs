//! The English reading of the Japanese errors the runtime, routing, providers and
//! sandbox crates produce: the GUI's translation table (`gui::model::failure_text`)
//! must keep matching their real wording, which the GUI itself cannot import.
use gui::model::failure_text::{contains_japanese, english};

#[test]
fn branch_restore_refusal_for_a_deleted_run_keeps_both_run_ids_in_english() {
    use runtime::{RunRestoreFailure, RuntimeError, thread_retention::ThreadDeleted};

    let (run_id, deleted_run_id) = ("run-restore", "run-deleted");
    let reason = RuntimeError::RunRestoreFailed {
        run_id: run_id.into(),
        reason: RunRestoreFailure::ThreadDeleted(ThreadDeleted::Run(deleted_run_id.into())),
    };
    assert_eq!(
        english(&reason.to_string()),
        format!(
            "Could not restore run {run_id}: Run {deleted_run_id} belongs to a thread deleted after its retention period expired."
        )
    );
}

// Given: the Japanese Display of the typed runtime errors the model also reads
// When: shown to the user / Then: English, with the variable parts kept
#[test]
fn runtime_error_displays_read_in_english() {
    use runtime::RuntimeError;
    let model = RuntimeError::Model {
        reason: "HTTP 500".into(),
    };
    assert_eq!(model.to_string(), "モデル呼び出しに失敗しました: HTTP 500");
    assert_eq!(english(&model.to_string()), "Model call failed: HTTP 500");

    let nested = RuntimeError::Model {
        reason: RuntimeError::Sandbox {
            detail: "bwrap missing".into(),
        }
        .to_string(),
    };
    assert_eq!(
        english(&nested.to_string()),
        "Model call failed: Sandbox setup failed: bwrap missing"
    );
}

#[test]
fn descriptor_format_mismatch_reads_in_english_with_serde_detail() {
    use runtime::{RunRestoreFailure, RuntimeError};

    let source = serde_json::from_str::<runtime::restore::RunRestoreDescriptor>("{}").unwrap_err();
    let detail = source.to_string();
    let failure = RuntimeError::RunRestoreFailed {
        run_id: "run-7".into(),
        reason: RunRestoreFailure::from_descriptor_decode(source),
    };
    let translated = english(&failure.to_string());
    assert!(
        translated.starts_with("Could not restore run run-7: "),
        "{translated}"
    );
    assert!(translated.contains("saved format mismatch"), "{translated}");
    assert!(translated.ends_with(&detail), "{translated}");
    assert!(!contains_japanese(&translated), "{translated}");
    assert!(
        !translated.contains("(message not available in English)"),
        "{translated}"
    );
}

// Given: the profile validation failures routing really produces when settings are saved
// and the models are rebuilt (RoutingError wraps the Japanese reason in English)
// When: translated / Then: English, with the protocol names and the actual value kept
#[test]
fn routing_profile_errors_translate() {
    use std::sync::Arc;

    use routing::factory::{FactoryOptions, build_provider_client};
    use routing::{CredentialRef, ProviderProfile};
    use sandbox::credential::CredentialStore;
    use sandbox::error::CredentialError;

    struct NoStore;
    impl CredentialStore for NoStore {
        fn get(&self, _: &str) -> Result<Option<sandbox::Secret>, CredentialError> {
            Ok(None)
        }
        fn set(&self, _: &str, _: &sandbox::Secret) -> Result<(), CredentialError> {
            Ok(())
        }
        fn delete(&self, _: &str) -> Result<(), CredentialError> {
            Ok(())
        }
    }
    let profile = |provider_type, api_protocol| ProviderProfile {
        name: "p".into(),
        provider_type,
        api_protocol,
        base_url: "https://example.invalid".into(),
        credential: CredentialRef::Env { var: "KEY".into() },
        models: vec![],
        default_model: "m".into(),
        reasoning_replay: Default::default(),
        edit_tool: config::EditToolSelection::default(),
        new_run_backend: None,
        backend_explicit: false,
        sdk_setup: None,
    };
    let failure = |profile: ProviderProfile| {
        build_provider_client(
            &profile,
            Arc::new(NoStore),
            None,
            &FactoryOptions::default(),
        )
        .err()
        .expect("a mismatched protocol is rejected")
        .to_string()
    };
    let openai = failure(profile(
        model::ProviderType::OpenAi,
        model::ApiProtocol::OpenAiCompletions,
    ));
    assert!(
        contains_japanese(&openai),
        "the producer keeps its wording: {openai}"
    );
    assert_eq!(
        english(&openai),
        "invalid provider profile: provider type `openai` supports only api protocol `openai-responses` (actual: openai-completions); set api_protocol to `openai-responses`"
    );
    let compatible = failure(profile(
        model::ProviderType::OpenAiCompatible,
        model::ApiProtocol::OpenAiResponses,
    ));
    assert!(!contains_japanese(&english(&compatible)), "{compatible}");
    let codex = failure(profile(
        model::ProviderType::OpenAiCodex,
        model::ApiProtocol::OpenAiResponses,
    ));
    assert!(!contains_japanese(&english(&codex)), "{codex}");
}

// Given: the real error chain of an unwired credential store, built from the real
// ProviderError, RuntimeError, CredentialError and routing wrapper wording
// When: translated / Then: every wrapped Japanese segment reads in English
#[test]
fn nested_provider_and_runtime_errors_translate_segment_by_segment() {
    use providers::ProviderError;
    use runtime::RuntimeError;
    use sandbox::error::CredentialError;
    let credential = CredentialError::KeychainUnavailable {
        detail: "GUI runtime は credential store を接続していない".into(),
    };
    let provider =
        ProviderError::Request(format!("credential store 操作に失敗しました: {credential}"));
    let reason = RuntimeError::Model {
        reason: provider.to_string(),
    }
    .to_string();
    assert_eq!(
        reason,
        "モデル呼び出しに失敗しました: request failed: credential store 操作に失敗しました: 資格情報サービスを利用できません: GUI runtime は credential store を接続していない"
    );
    assert_eq!(
        english(&reason),
        "Model call failed: request failed: Credential store operation failed: The credential service is unavailable: The GUI runtime has no credential store connected"
    );

    let retries = ProviderError::RetriesExhausted {
        attempts: 3,
        last: Box::new(ProviderError::InvalidJson {
            detail: "OpenAI response の解析に失敗しました: eof".into(),
        }),
    };
    assert_eq!(
        english(
            &RuntimeError::Model {
                reason: retries.to_string()
            }
            .to_string()
        ),
        "Model call failed: stream failed after 3 attempts: invalid JSON: Could not parse the OpenAI response: eof"
    );
}
