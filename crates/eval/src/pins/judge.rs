//! The judge settings an evaluation keeps for its later reports: the judge's
//! binding and the provider settings it is composed from. Credentials are held
//! only as references, as in the configuration; a `base_url` that could carry
//! one itself is refused rather than kept.

use std::collections::BTreeMap;

use config::{Config, ModelPresetConfig, ProviderProfileConfig, RoleBindingConfig, RoutingConfig};
use serde::{Deserialize, Serialize};
use storage::eval_sample::sha256_hex;

use crate::output::BindingSummary;

/// The file in an evaluation directory that holds the snapshot.
pub const FILE: &str = "pinned-judge.json";
/// The most a snapshot may be, on writing and on reading.
pub const MAX_BYTES: usize = 1 << 20;
const VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JudgeSnapshotV1 {
    version: u32,
    /// Where the binding came from, as [`BindingSummary::source`].
    source: String,
    binding: RoleBindingConfig,
    providers: BTreeMap<String, ProviderProfileConfig>,
    model_presets: BTreeMap<String, ModelPresetConfig>,
    routing: RoutingConfig,
}

impl JudgeSnapshotV1 {
    /// The judge part of a configuration [`crate::report::judge_config`] made,
    /// with its summary.
    pub fn project((config, summary): &(Config, BindingSummary)) -> Self {
        Self {
            version: VERSION,
            source: summary.source.clone(),
            binding: config.agents.orchestrator.clone(),
            providers: config.providers.clone(),
            model_presets: config.model_presets.clone(),
            routing: config.routing.clone(),
        }
    }

    /// # Errors
    /// A provider's `base_url` may carry a credential, or the snapshot cannot
    /// be serialized or is larger than [`MAX_BYTES`].
    pub fn to_bytes(&self) -> Result<Vec<u8>, String> {
        // Userinfo, a query and a fragment each need one of these, however the
        // URL is written or misspelt. The URL itself is never repeated.
        if let Some(name) = self.providers.iter().find_map(|(name, provider)| {
            provider.base_url.contains(['@', '?', '#']).then_some(name)
        }) {
            return Err(format!(
                "the base_url of provider `{name}` contains `@`, `?` or `#`, which can carry a \
                 credential that the evaluation would keep on disk; remove it from the URL and \
                 name the credential in `credential`"
            ));
        }
        let bytes = serde_json::to_vec(self).map_err(|error| error.to_string())?;
        if bytes.len() > MAX_BYTES {
            return Err(format!(
                "the judge settings are {} bytes, more than the {MAX_BYTES} an evaluation keeps",
                bytes.len()
            ));
        }
        Ok(bytes)
    }

    /// What identifies these settings in a judgment's cache key.
    pub(crate) fn hash(&self) -> String {
        sha256_hex(&serde_json::to_vec(self).unwrap_or_default())
    }

    /// The snapshot in `bytes`, when their hash is `digest`.
    ///
    /// # Errors
    /// The bytes are too large, are not the ones `digest` names, or are not a
    /// snapshot of this version.
    pub fn from_bytes(bytes: &[u8], digest: &str) -> Result<Self, String> {
        if bytes.len() > MAX_BYTES {
            return Err(format!("it is larger than {MAX_BYTES} bytes"));
        }
        if sha256_hex(bytes) != digest {
            return Err("it is not the file the evaluation recorded".into());
        }
        let snapshot: Self = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
        if snapshot.version != VERSION {
            return Err(format!("its version {} is not known", snapshot.version));
        }
        Ok(snapshot)
    }

    /// The judge's configuration and summary: these settings over `live`, every
    /// other setting staying live.
    pub fn apply_to(&self, live: &Config) -> (Config, BindingSummary) {
        let mut config = live.clone();
        config.providers = self.providers.clone();
        config.model_presets = self.model_presets.clone();
        config.routing = self.routing.clone();
        config.agents.orchestrator = self.binding.clone();
        let summary = BindingSummary {
            source: self.source.clone(),
            binding: self.binding.clone(),
        };
        (config, summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::judge_config;

    fn config() -> Config {
        let mut config = Config::default();
        config.providers.insert(
            "primary".into(),
            ProviderProfileConfig {
                provider_type: config::ProviderTypeConfig::OpenAiCompatible,
                api_protocol: config::ApiProtocolConfig::OpenAiCompletions,
                credential: config::CredentialRefConfig::Env {
                    var: "PRIMARY_KEY".into(),
                },
                ..ProviderProfileConfig::default()
            },
        );
        config.providers.insert(
            "keyring".into(),
            ProviderProfileConfig {
                credential: config::CredentialRefConfig::Keyring {
                    service: "evorch".into(),
                    account: "judge-account".into(),
                },
                ..ProviderProfileConfig::default()
            },
        );
        config.routing.routes.insert(
            "orchestrator".into(),
            vec![config::RouteCandidateConfig {
                profile: "primary".into(),
                ..Default::default()
            }],
        );
        config.eval.judge = Some(RoleBindingConfig {
            models: vec![config::ChainEntryConfig::with_effort(
                "orchestrator",
                "high",
            )],
            ..RoleBindingConfig::default()
        });
        config
    }

    #[test]
    fn a_snapshot_reads_back_as_written_and_applies_over_the_live_configuration() {
        let pinned = JudgeSnapshotV1::project(&judge_config(&config()));
        let bytes = pinned.to_bytes().unwrap();
        let read = JudgeSnapshotV1::from_bytes(&bytes, &sha256_hex(&bytes)).unwrap();
        assert_eq!(read, pinned);

        let mut live = config();
        live.providers.clear();
        live.eval.judge = None;
        live.eval.repeat_target = 9;
        let (applied, summary) = read.apply_to(&live);
        assert_eq!(summary.source, "eval.judge");
        assert_eq!(applied.providers, config().providers);
        assert_eq!(applied.routing, config().routing);
        assert_eq!(applied.agents.orchestrator, summary.binding);
        assert_eq!(applied.eval.repeat_target, 9);
        assert_eq!(JudgeSnapshotV1::project(&(applied, summary)), pinned);
    }

    #[test]
    fn a_snapshot_holds_credential_references_and_no_secret_values() {
        let text = String::from_utf8(
            JudgeSnapshotV1::project(&judge_config(&config()))
                .to_bytes()
                .unwrap(),
        )
        .unwrap();
        // The references name where each secret is; no type here can hold one.
        for reference in ["PRIMARY_KEY", "judge-account"] {
            assert!(text.contains(reference), "{reference}");
        }
    }

    #[test]
    fn a_base_url_that_may_carry_a_secret_is_refused_without_repeating_it() {
        // Given: a provider no route uses, with a secret written into its URL.
        for base_url in [
            "https://user:hunter2@host.example/v1",
            "https://hunter2@host.example/v1",
            "https://:hunter2@host.example/v1",
            "user:hunter2@host.example/v1",
            "https://user:hunter2@[not-an-address/v1",
            "https://host.example/v1?api-key=hunter2",
            "https://host.example/v1#hunter2",
        ] {
            let mut config = config();
            config.providers.get_mut("keyring").unwrap().base_url = base_url.into();

            // When: the settings are made into the bytes an evaluation keeps.
            let reason = JudgeSnapshotV1::project(&judge_config(&config))
                .to_bytes()
                .unwrap_err();

            // Then: there are none, and the reason names the provider only.
            assert!(reason.contains("provider `keyring`"), "{reason}");
            assert!(!reason.contains("hunter2"), "{reason}");
            assert!(!reason.contains("host.example"), "{reason}");
        }
    }

    #[test]
    fn a_snapshot_that_is_too_large_altered_or_of_another_version_is_refused() {
        let mut large = config();
        large.providers.get_mut("primary").unwrap().excluded_models = vec!["m".repeat(1024); 1025];
        let large = JudgeSnapshotV1::project(&judge_config(&large));
        assert!(large.to_bytes().unwrap_err().contains("more than"));

        let bytes = JudgeSnapshotV1::project(&judge_config(&config()))
            .to_bytes()
            .unwrap();
        let digest = sha256_hex(&bytes);
        assert!(JudgeSnapshotV1::from_bytes(b"{}", &digest).is_err());
        let newer = String::from_utf8(bytes)
            .unwrap()
            .replacen("\"version\":1", "\"version\":2", 1)
            .into_bytes();
        assert!(
            JudgeSnapshotV1::from_bytes(&newer, &sha256_hex(&newer))
                .unwrap_err()
                .contains("version 2")
        );
        let unknown = String::from_utf8(newer)
            .unwrap()
            .replacen("\"version\":2", "\"version\":1,\"extra\":1", 1)
            .into_bytes();
        assert!(JudgeSnapshotV1::from_bytes(&unknown, &sha256_hex(&unknown)).is_err());
    }
}
