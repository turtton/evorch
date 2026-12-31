//! The judge settings an evaluation keeps for its later reports: the judge's
//! binding and the provider settings it is composed from. Credentials are held
//! only as references, as in the configuration. No provider's `base_url` is
//! kept, only its hash: a report takes the URL from the current configuration
//! and is refused when it is another one.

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
    providers: BTreeMap<String, PinnedProvider>,
    model_presets: BTreeMap<String, ModelPresetConfig>,
    routing: RoutingConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PinnedProvider {
    /// SHA-256 of the `base_url` as configured.
    base_url_sha256: String,
    /// The profile, its `base_url` empty.
    profile: ProviderProfileConfig,
}

impl JudgeSnapshotV1 {
    /// The judge part of a configuration [`crate::report::judge_config`] made,
    /// with its summary.
    pub fn project((config, summary): &(Config, BindingSummary)) -> Self {
        Self {
            version: VERSION,
            source: summary.source.clone(),
            binding: config.agents.orchestrator.base.clone(),
            providers: config
                .providers
                .iter()
                .map(|(name, provider)| {
                    let mut profile = provider.clone();
                    profile.base_url.clear();
                    let base_url_sha256 = sha256_hex(provider.base_url.as_bytes());
                    (
                        name.clone(),
                        PinnedProvider {
                            base_url_sha256,
                            profile,
                        },
                    )
                })
                .collect(),
            model_presets: config.model_presets.clone(),
            routing: config.routing.clone(),
        }
    }

    /// # Errors
    /// It cannot be serialized, or is larger than [`MAX_BYTES`].
    pub fn to_bytes(&self) -> Result<Vec<u8>, String> {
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
    /// other setting, and each provider's `base_url`, staying live.
    ///
    /// # Errors
    /// A kept provider is not in `live`, or has another `base_url` there. The
    /// reason names every such provider and no URL.
    pub fn apply_to(&self, live: &Config) -> Result<(Config, BindingSummary), String> {
        let mut config = live.clone();
        config.providers.clear();
        let mut changed = Vec::new();
        for (name, pinned) in &self.providers {
            match live.providers.get(name) {
                Some(now) if sha256_hex(now.base_url.as_bytes()) == pinned.base_url_sha256 => {
                    let mut profile = pinned.profile.clone();
                    profile.base_url.clone_from(&now.base_url);
                    config.providers.insert(name.clone(), profile);
                }
                _ => changed.push(format!("`{name}`")),
            }
        }
        if !changed.is_empty() {
            return Err(format!(
                "the judge the evaluation kept cannot be used: these providers are missing from \
                 the current configuration or have another base_url than at the start: {}; \
                 restore them to report this evaluation",
                changed.join(", ")
            ));
        }
        config.model_presets = self.model_presets.clone();
        config.routing = self.routing.clone();
        config.agents.orchestrator.base = self.binding.clone();
        let summary = BindingSummary {
            source: self.source.clone(),
            binding: self.binding.clone(),
        };
        Ok((config, summary))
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
        live.eval.judge = None;
        live.eval.repeat_target = 9;
        live.providers.get_mut("primary").unwrap().default_model = "later".into();
        live.providers
            .insert("added".into(), ProviderProfileConfig::default());
        let (applied, summary) = read.apply_to(&live).unwrap();
        assert_eq!(summary.source, "eval.judge");
        assert_eq!(applied.providers, config().providers);
        assert_eq!(applied.routing, config().routing);
        assert_eq!(applied.agents.orchestrator.base, summary.binding);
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
    fn a_snapshot_keeps_no_url_of_any_provider() {
        // Given: URLs with a token in the path, a query, userinfo and no scheme.
        for base_url in [
            "https://proxy.example/api-key/hunter2/v1",
            "https://proxy.example/v1?api-version=1&key=hunter2",
            "https://user:hunter2@proxy.example/v1#part",
            "proxy.example/hunter2",
        ] {
            let mut live = config();
            live.providers.get_mut("keyring").unwrap().base_url = base_url.into();

            // When: the settings are made into the bytes an evaluation keeps.
            let pinned = JudgeSnapshotV1::project(&judge_config(&live));
            let text = String::from_utf8(pinned.to_bytes().unwrap()).unwrap();

            // Then: no part of a URL is in them, the default one of `primary` included.
            for part in ["://", "proxy.example", "hunter2", "api.anthropic.com"] {
                assert!(!text.contains(part), "{part}: {text}");
            }
            // And: the same URL lets the settings be applied, as it was.
            let (applied, _) = pinned.apply_to(&live).unwrap();
            assert_eq!(applied.providers, live.providers);
        }
    }

    #[test]
    fn another_url_or_a_missing_provider_refuses_the_settings_by_name_only() {
        // Given: kept settings.
        let pinned = JudgeSnapshotV1::project(&judge_config(&config()));

        // When: one provider has another URL and another one is gone.
        let mut live = config();
        live.providers.get_mut("primary").unwrap().base_url = "https://other.example/v1".into();
        live.providers.remove("keyring");
        let reason = pinned.apply_to(&live).unwrap_err();

        // Then: both are named, and no URL is.
        assert!(reason.contains("`keyring`, `primary`"), "{reason}");
        assert!(!reason.contains("://"), "{reason}");
        assert!(!reason.contains("other.example"), "{reason}");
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
