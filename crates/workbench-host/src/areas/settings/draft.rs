//! A provider that is not saved yet: how the core asks it for models with the key typed for
//! it, and how the key is kept out of everything else.
//!
//! The key arrives with the command and is used for that command only. The profile asked is
//! made from the draft input with a credential that names [`DRAFT_ACCOUNT`], and the only
//! store the composition reads is [`DraftKeyStore`], which holds the typed key: neither the
//! keychain nor the environment is read for a draft.
//!
//! A Codex provider has no typed key: it signs in first, and is asked with the store that holds
//! that sign-in in memory ([`held_codex_profile`], [`FetchCredential::Held`]).
use sandbox::{CredentialError, CredentialStore, Secret};
use std::sync::Arc;
use workbench_protocol::namespaces::settings::{
    FetchProviderModels, OpenaiCompatibleKind, ProviderInput, ProviderModelCandidates,
};

/// The keychain account a draft profile names; only [`DraftKeyStore`] answers for it.
pub(super) const DRAFT_ACCOUNT: &str = "<draft>";

/// What a fetch authenticates with.
#[derive(Clone)]
pub enum FetchCredential {
    /// The credential the saved profile names.
    Saved,
    /// The key typed for a provider that is not saved.
    Draft(Secret),
    /// The in-memory store of a sign-in made for a provider that is not saved.
    Held(Arc<dyn CredentialStore>),
}

/// A store with one readable entry, the typed key, and nothing writable.
pub(super) struct DraftKeyStore(pub(super) Secret);

impl CredentialStore for DraftKeyStore {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        Ok((key == DRAFT_ACCOUNT).then(|| self.0.clone()))
    }

    fn set(&self, _key: &str, _value: &Secret) -> Result<(), CredentialError> {
        Err(read_only())
    }

    fn delete(&self, _key: &str) -> Result<(), CredentialError> {
        Err(read_only())
    }
}

fn read_only() -> CredentialError {
    CredentialError::Io {
        detail: "the draft key store is read only".into(),
    }
}

/// Whether `address` is an http(s) URL with a host, judged before any path is appended to it.
/// A URL parser reads `http:///models` as the host `models`, so an address whose authority is
/// empty is refused as written, not as it would be parsed.
fn is_http_address(address: &str) -> bool {
    let Some((scheme, rest)) = address.split_once("://") else {
        return false;
    };
    matches!(scheme, "http" | "https")
        && !rest.starts_with(['/', '\\', '?', '#'])
        && reqwest::Url::parse(address)
            .is_ok_and(|url| url.host_str().is_some_and(|h| !h.is_empty()))
}

/// The profile a draft is asked as, or `None` when its address is not an http(s) URL.
pub(super) fn profile_of(input: &ProviderInput) -> Option<config::ProviderProfileConfig> {
    let (provider_type, base_url) = match input {
        ProviderInput::OpenaiCompatible { kind, base_url, .. } => (
            match kind {
                OpenaiCompatibleKind::OpenaiCompatible => {
                    config::ProviderTypeConfig::OpenAiCompatible
                }
                OpenaiCompatibleKind::KimiSubscription => {
                    config::ProviderTypeConfig::KimiSubscription
                }
                OpenaiCompatibleKind::OpencodeGo => config::ProviderTypeConfig::OpenCodeGo,
                OpenaiCompatibleKind::Neuralwatt => config::ProviderTypeConfig::Neuralwatt,
                OpenaiCompatibleKind::Openrouter => config::ProviderTypeConfig::Openrouter,
            },
            base_url,
        ),
        ProviderInput::Anthropic { base_url, .. } => {
            (config::ProviderTypeConfig::Anthropic, base_url)
        }
        ProviderInput::Openai { base_url, .. } => (config::ProviderTypeConfig::OpenAi, base_url),
        // Neither takes a typed key: a Codex draft is asked through [`held_codex_profile`].
        ProviderInput::Codex { .. } | ProviderInput::Subscription { .. } => return None,
    };
    let base_url = base_url.trim();
    if !is_http_address(base_url) {
        return None;
    }
    // Models and the default model are left to the configuration's own defaults: a draft is
    // asked for its models, and a provider kind that has none of its own still loads.
    serde_json::from_value(serde_json::json!({
        "type": provider_type.as_str(),
        "base_url": base_url,
        "credential": {
            "type": "keyring",
            "service": "evorch",
            "account": DRAFT_ACCOUNT,
        },
    }))
    .ok()
}

/// The profile a Codex draft that signed in is asked as: the fixed endpoint, with the credential
/// under `key` of its in-memory store.
pub(super) fn held_codex_profile(key: &str) -> Option<config::ProviderProfileConfig> {
    serde_json::from_value(serde_json::json!({
        "type": config::ProviderTypeConfig::OpenAiCodex.as_str(),
        "api_protocol": "openai-codex-responses",
        "credential": {
            "type": "keyring",
            "service": "evorch",
            "account": key,
        },
    }))
    .ok()
}

/// What a fetch with `key` may publish: a model id or label that holds the key is
/// dropped, so a provider that reflects the key cannot hand it to a client.
pub(super) fn without_key(candidates: &mut ProviderModelCandidates, key: &str) {
    let trimmed = key.trim();
    let holds = |text: &str| text.contains(key) || text.contains(trimmed);
    candidates.models.retain(|model| !holds(model));
    candidates
        .details
        .retain(|detail| !holds(&detail.id) && !detail.display_name.as_deref().is_some_and(holds));
}

/// The command with its secrets left out, for the digest that tells a repeated operation id
/// from a different request: the same id with another key is the same request.
pub(super) fn digest_form(
    command: &workbench_protocol::namespaces::settings::SettingsCommand,
) -> Vec<u8> {
    use workbench_protocol::namespaces::{auth::SecretValue, settings::SettingsCommand};
    let blank = || SecretValue::new("");
    let mut command = command.clone();
    match &mut command {
        SettingsCommand::SaveProvider(save) => {
            if save.api_key.is_some() {
                save.api_key = Some(blank());
            }
            if save.management_key.is_some() {
                save.management_key = Some(blank());
            }
        }
        SettingsCommand::FetchProviderModels(FetchProviderModels {
            draft: Some(draft), ..
        }) => draft.api_key = blank(),
        _ => {}
    }
    serde_json::to_vec(&command).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::namespaces::{
        auth::SecretValue,
        settings::{CredentialRef, ProviderDraft, SaveProvider, SettingsCommand, SettingsRevision},
    };

    const KEY: &str = "test-draft-key-1";

    fn input(base_url: &str) -> ProviderInput {
        ProviderInput::Openai {
            name: "oa".into(),
            base_url: base_url.into(),
            credential: CredentialRef::Keyring {
                service: "evorch".into(),
                account: String::new(),
            },
            models: vec![],
            excluded_models: vec![],
            default_model: String::new(),
            max_concurrent_requests: None,
        }
    }

    #[test]
    fn a_draft_store_answers_for_the_draft_account_only_and_writes_nothing() {
        let store = DraftKeyStore(Secret::from(KEY.to_owned()));
        assert_eq!(store.get(DRAFT_ACCOUNT).unwrap().unwrap().expose(), KEY);
        assert!(store.get("evorch-anything").unwrap().is_none());
        assert!(
            store
                .set(DRAFT_ACCOUNT, &Secret::from("x".to_owned()))
                .is_err()
        );
        assert!(store.delete(DRAFT_ACCOUNT).is_err());
    }

    #[test]
    fn a_held_codex_profile_names_its_key_and_the_fixed_protocol() {
        let profile = held_codex_profile("codex-draft-login-1").unwrap();
        assert_eq!(
            profile.provider_type,
            config::ProviderTypeConfig::OpenAiCodex
        );
        assert_eq!(
            profile.api_protocol,
            config::ApiProtocolConfig::OpenAiCodexResponses
        );
        assert_eq!(profile.base_url, "");
        assert_eq!(
            profile.credential,
            config::CredentialRefConfig::Keyring {
                service: "evorch".into(),
                account: "codex-draft-login-1".into(),
            }
        );
    }

    #[test]
    fn a_draft_profile_is_made_from_an_http_address_with_the_drafts_own_credential() {
        let profile = profile_of(&input("https://api.example.invalid/v1")).unwrap();
        assert_eq!(profile.provider_type, config::ProviderTypeConfig::OpenAi);
        assert_eq!(profile.base_url, "https://api.example.invalid/v1");
        assert_eq!(
            profile.credential,
            config::CredentialRefConfig::Keyring {
                service: "evorch".into(),
                account: DRAFT_ACCOUNT.into(),
            }
        );
        assert!(profile_of(&input("file:///etc/passwd")).is_none());
    }

    #[test]
    fn an_address_without_a_host_is_not_a_draft_address() {
        for address in [
            "http://",
            "https://",
            "http:///v1",
            "http:///models",
            "http://:80",
            "http://?x",
            "http://\\host",
            "ftp://host",
            "host/v1",
            "",
        ] {
            assert!(profile_of(&input(address)).is_none(), "{address:?}");
        }
        for address in [
            "http://localhost:8080",
            "https://api.example.invalid/v1",
            " https://h/v1 ",
        ] {
            assert!(profile_of(&input(address)).is_some(), "{address:?}");
        }
    }

    #[test]
    fn a_key_is_dropped_from_the_candidates_as_typed_and_without_its_edge_whitespace() {
        let mut candidates = ProviderModelCandidates {
            operation_id: workbench_protocol::ids::OperationId::new("op").unwrap(),
            provider: "oa".into(),
            models: vec![KEY.into(), "ok".into(), format!("m-{KEY}")],
            truncated: false,
            details: vec![],
            account: None,
        };
        without_key(&mut candidates, &format!(" {KEY}\t"));
        assert_eq!(candidates.models, ["ok"]);
    }

    #[test]
    fn the_digest_form_of_a_command_leaves_every_key_out() {
        let save = SettingsCommand::SaveProvider(Box::new(SaveProvider {
            sign_in: None,
            api_key: Some(SecretValue::new(KEY)),
            operation_id: workbench_protocol::ids::OperationId::new("op").unwrap(),
            expected_revision: SettingsRevision::from_bytes(&[0; 32]),
            original_name: None,
            provider: input("https://api.example.invalid/v1"),
            management_key: None,
        }));
        let fetch = SettingsCommand::FetchProviderModels(FetchProviderModels {
            sign_in: None,
            operation_id: workbench_protocol::ids::OperationId::new("op").unwrap(),
            expected_revision: SettingsRevision::from_bytes(&[0; 32]),
            provider: "oa".into(),
            draft: Some(ProviderDraft {
                input: input("https://api.example.invalid/v1"),
                api_key: SecretValue::new(KEY),
            }),
        });
        for command in [save, fetch] {
            let form = String::from_utf8(digest_form(&command)).unwrap();
            assert!(!form.contains(KEY), "{form}");
        }
    }
}
