//! `anthropic-subscription` プロファイルの推論 backend 選択 (ADR 0048)。
//!
//! 指定がなければ SDK の既定。`agent-sdk` は、offline の loopback mock (`offline_mock`) と、
//! 専用 profile の公式 account で動く live 構成 (`live`) の**高々一方**を併記できる。
//! どちらも書かなければ、起動材料は `backend` を省略したときと同じ経路 (GUI のサインイン、
//! または `sdk_live`) から得る。live 構成にも、試験先や CA を差し替える項目は無い (差替えは試験専用の
//! cargo feature の下にだけ存在し、設定からは名指しできない)。

use std::net::SocketAddr;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::provider::ProviderTypeConfig;

/// Specification that points the Claude Agent SDK at an offline mock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentSdkOfflineMock {
    /// Pinned bridge bundle (output directory in the Nix store).
    pub bundle: PathBuf,
    /// Loopback TLS mock to connect to instead of upstream (such as `127.0.0.1:PORT`).
    pub address: SocketAddr,
    /// PEM of the CA that makes the mock's certificate trusted.
    pub ca_file: PathBuf,
}

/// Specification that runs the Claude Agent SDK with the official account of a dedicated profile (ADR 0048 stage 2).
///
/// A new run is bound to the account selected here, and a resuming run must also match the account in the
/// stored binding. The expected value is never rebuilt from the current credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentSdkLive {
    /// Pinned bridge bundle (output directory in the Nix store).
    pub bundle: PathBuf,
    /// Credential store of the dedicated profile (1 directory = 1 account). Absolute path.
    pub store: PathBuf,
    /// Identifier of the account the user selected (`acct-` followed by 32 hexadecimal digits). It is a digest built from the account and organization
    /// UUIDs, not the email or the UUIDs themselves.
    pub expected_account: String,
}

/// Where an `anthropic-subscription` profile sends what the Claude Agent SDK cannot do for it
/// (ADR 0048). A destination is named here or it does not exist: nothing is chosen by default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SdkFallbackConfig {
    /// The profile that answers an escalation review when the SDK cannot give its answer as a
    /// structured output. It answers with its `default_model` and no chain. A review the SDK
    /// could have answered but failed is never sent there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<String>,
    /// The profile that answers a web search when the SDK cannot search the web (its own
    /// `WebSearch` is the one built-in tool of a search session, ADR 0048 §4). It answers with its
    /// `default_model` and its hosted web search. A search the SDK could have answered but failed
    /// is never sent there, and no search service of the environment is used instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_search: Option<String>,
}

/// 専用 profile で SDK を起動するための材料 (設定の正規化後)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentSdkSetup {
    /// offline の loopback mock。
    OfflineMock(AgentSdkOfflineMock),
    /// 専用 profile の公式 account。
    Live(AgentSdkLive),
}

/// Inference backend used by `anthropic-subscription` runs. Fixed at the start of each run and persisted.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum SubscriptionBackend {
    /// Legacy self-implemented OAuth Messages communication.
    Native,
    /// Resident Claude Agent SDK.
    AgentSdk,
}

impl SubscriptionBackend {
    /// 設定・保存で使う語 (`native` / `agent-sdk`)。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::AgentSdk => "agent-sdk",
        }
    }

    /// [`Self::as_str`] の逆。知らない語は `None`。
    pub fn parse(text: &str) -> Option<Self> {
        [Self::Native, Self::AgentSdk]
            .into_iter()
            .find(|backend| backend.as_str() == text)
    }
}

/// Inference backend of the profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ProviderBackendConfig {
    /// Legacy self-implemented OAuth Messages communication.
    Native,
    /// Resident Claude Agent SDK. At most one of `offline_mock` and `live` may be given. With neither, the
    /// launch material comes from the same place as when `backend` is omitted (the managed sign-in made from the
    /// settings, or the profile's `sdk_live`); this form is then only a place to set `max_resident_sessions`.
    AgentSdk {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offline_mock: Option<AgentSdkOfflineMock>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        live: Option<AgentSdkLive>,
        /// Maximum number of resident SDK process trees (1 or more). Counts every session that is starting, running inference,
        /// waiting for a tool, or waiting for input, summed across all SDK runs of the same core. When the limit is reached, only
        /// the start of a new session is held; existing sessions are not evicted. This is a separate limit from `max_concurrent_requests`,
        /// which counts only in-flight inference requests.
        ///
        /// The limit is a single value for the whole core. If any profile sets it, that value applies to all
        /// `agent-sdk` profiles (including those that did not set it), and writing different values in different
        /// profiles is rejected at load. If no profile sets it, it is
        /// [`DEFAULT_MAX_RESIDENT_SESSIONS`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_resident_sessions: Option<std::num::NonZeroU32>,
    },
}

/// Deserialization shape of [`ProviderBackendConfig`], which deserializes through it by hand (so
/// the schema is still derived from the enum itself). serde's internally tagged enums accept
/// extra keys on a unit variant even under `deny_unknown_fields`, so `native` is spelled as an
/// empty struct variant here: a key such as `max_resident_sessions` on `native` is then rejected
/// at load instead of being silently ignored. Keep the variants and fields in step with
/// [`ProviderBackendConfig`].
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
enum ProviderBackendWire {
    Native {},
    AgentSdk {
        #[serde(default)]
        offline_mock: Option<AgentSdkOfflineMock>,
        #[serde(default)]
        live: Option<AgentSdkLive>,
        #[serde(default)]
        max_resident_sessions: Option<std::num::NonZeroU32>,
    },
}

impl From<ProviderBackendWire> for ProviderBackendConfig {
    fn from(wire: ProviderBackendWire) -> Self {
        match wire {
            ProviderBackendWire::Native {} => Self::Native,
            ProviderBackendWire::AgentSdk {
                offline_mock,
                live,
                max_resident_sessions,
            } => Self::AgentSdk {
                offline_mock,
                live,
                max_resident_sessions,
            },
        }
    }
}

impl<'de> Deserialize<'de> for ProviderBackendConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        ProviderBackendWire::deserialize(deserializer).map(Self::from)
    }
}

/// `max_resident_sessions` を省略したときの上限。
pub const DEFAULT_MAX_RESIDENT_SESSIONS: u32 = 10;

/// `acct-` と 32 桁の小文字 16 進数か。
fn is_account_id(text: &str) -> bool {
    text.strip_prefix("acct-").is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

impl ProviderBackendConfig {
    /// この指定が設定として成立するか。成立しなければ理由を返す。
    pub fn problem(&self, provider_type: ProviderTypeConfig) -> Option<String> {
        if provider_type != ProviderTypeConfig::AnthropicSubscription {
            return Some(format!(
                "backend can only be set on an anthropic-subscription profile, not {}",
                provider_type.as_str()
            ));
        }
        let Self::AgentSdk {
            offline_mock, live, ..
        } = self
        else {
            return None;
        };
        let offline_mock = match (offline_mock, live) {
            (Some(offline_mock), None) => offline_mock,
            (None, Some(live)) => return live_problem(live),
            (Some(_), Some(_)) => {
                return Some(
                    "the agent-sdk backend takes offline_mock or live, not both".to_owned(),
                );
            }
            // No launch material of its own: it comes from where a profile without `backend`
            // gets it (the managed sign-in, or `sdk_live`).
            (None, None) => return None,
        };
        if !offline_mock.address.ip().is_loopback() {
            return Some(format!(
                "offline_mock.address {} is not a loopback address; the agent-sdk backend only runs against an offline mock",
                offline_mock.address
            ));
        }
        if !offline_mock.bundle.starts_with("/nix/store") {
            return Some(format!(
                "offline_mock.bundle {} must be a Nix store output (/nix/store/...)",
                offline_mock.bundle.display()
            ));
        }
        if !offline_mock.ca_file.is_absolute() {
            return Some("offline_mock.ca_file must be an absolute path".to_owned());
        }
        None
    }

    pub const fn is_agent_sdk(&self) -> bool {
        matches!(self, Self::AgentSdk { .. })
    }

    /// この profile が書いた (または既定の) 上限。`native` には適用先がなく `None`。
    /// 実効値は core 全体で一つで、[`crate::Config::resident_session_limit`] が決める。
    pub fn max_resident_sessions(&self) -> Option<u32> {
        match self {
            Self::Native => None,
            Self::AgentSdk {
                max_resident_sessions,
                ..
            } => Some(max_resident_sessions.map_or(DEFAULT_MAX_RESIDENT_SESSIONS, |n| n.get())),
        }
    }
}

impl crate::Config {
    /// core 全体で一つの常駐 SDK session 数の上限。`agent-sdk` の profile が書いた
    /// `max_resident_sessions` があればその値、どの profile も書いていなければ
    /// [`DEFAULT_MAX_RESIDENT_SESSIONS`]。数えるのは core 全体の常駐プロセス木なので、
    /// 上限も profile ごとには決められない。書かなかった profile も同じ値になる。
    ///
    /// # Errors
    /// profile が異なる値を書いた場合 ([`ConfigError::InvalidField`])。
    pub fn resident_session_limit(&self) -> Result<u32, crate::ConfigError> {
        let mut chosen: Option<(&str, u32)> = None;
        for (name, profile) in &self.providers {
            let Some(ProviderBackendConfig::AgentSdk {
                max_resident_sessions: Some(limit),
                ..
            }) = &profile.backend
            else {
                continue;
            };
            match chosen {
                Some((first, value)) if value != limit.get() => {
                    return Err(crate::ConfigError::InvalidField {
                        path: format!("providers.{name}.backend.max_resident_sessions"),
                        message: format!(
                            "the limit on resident SDK sessions is one value for the whole core, but providers.{first} sets {value} and this profile sets {limit}; set the same value on every agent-sdk profile that sets it, or only on one"
                        ),
                    });
                }
                Some(_) => {}
                None => chosen = Some((name, limit.get())),
            }
        }
        Ok(chosen.map_or(DEFAULT_MAX_RESIDENT_SESSIONS, |(_, value)| value))
    }
}

pub(super) fn live_problem(live: &AgentSdkLive) -> Option<String> {
    if !live.bundle.starts_with("/nix/store") {
        return Some(format!(
            "live.bundle {} must be a Nix store output (/nix/store/...)",
            live.bundle.display()
        ));
    }
    let plain = |path: &std::path::Path| {
        path.is_absolute()
            && path.components().all(|c| {
                !matches!(
                    c,
                    std::path::Component::ParentDir | std::path::Component::CurDir
                )
            })
    };
    if !plain(&live.store) {
        return Some("live.store must be a plain absolute path (no . or .. components)".to_owned());
    }
    if !is_account_id(&live.expected_account) {
        return Some(
            "live.expected_account must be the account digest: acct- and 32 lowercase hex digits"
                .to_owned(),
        );
    }
    None
}

impl crate::Config {
    /// Checks the profiles named by every `sdk_fallback`: each exists, is not the profile that
    /// names it, and is not itself an `anthropic-subscription` profile (whose SDK backend would
    /// need a fallback of its own for the same request).
    ///
    /// # Errors
    /// The first profile that does not qualify.
    pub fn validate_sdk_fallback(&self) -> Result<(), crate::ConfigError> {
        for (name, profile) in &self.providers {
            let Some(fallback) = profile.sdk_fallback.as_ref() else {
                continue;
            };
            for (key, target) in [
                ("structured_output", fallback.structured_output.as_ref()),
                ("web_search", fallback.web_search.as_ref()),
            ] {
                let Some(target) = target else {
                    continue;
                };
                let invalid = |reason: &str| {
                    crate::ConfigError::Migration(format!(
                        "providers.{name}.sdk_fallback.{key} {target:?}: {reason}"
                    ))
                };
                if target == name {
                    return Err(invalid("a profile cannot be its own fallback"));
                }
                let Some(other) = self.providers.get(target) else {
                    return Err(invalid("no such provider profile"));
                };
                if other.provider_type == super::ProviderTypeConfig::AnthropicSubscription {
                    return Err(invalid(
                        "an anthropic-subscription profile cannot be the fallback of another",
                    ));
                }
                if !other.enabled_model_ids().contains(&other.default_model) {
                    return Err(invalid("its default_model is not an enabled model"));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sdk(address: &str, bundle: &str) -> ProviderBackendConfig {
        ProviderBackendConfig::AgentSdk {
            offline_mock: Some(AgentSdkOfflineMock {
                bundle: bundle.into(),
                address: address.parse().unwrap(),
                ca_file: "/tmp/ca.pem".into(),
            }),
            live: None,
            max_resident_sessions: None,
        }
    }

    fn live(bundle: &str, store: &str, account: &str) -> AgentSdkLive {
        AgentSdkLive {
            bundle: bundle.into(),
            store: store.into(),
            expected_account: account.into(),
        }
    }

    const ACCOUNT: &str = "acct-0123456789abcdef0123456789abcdef";

    #[test]
    fn only_the_subscription_profile_takes_a_backend() {
        for provider_type in [
            ProviderTypeConfig::Anthropic,
            ProviderTypeConfig::OpenAi,
            ProviderTypeConfig::OpenAiCodex,
            ProviderTypeConfig::Cursor,
        ] {
            assert!(
                ProviderBackendConfig::Native
                    .problem(provider_type)
                    .is_some_and(|reason| reason.contains("anthropic-subscription")),
                "{provider_type:?}"
            );
            assert!(
                sdk("127.0.0.1:1", "/nix/store/x")
                    .problem(provider_type)
                    .is_some()
            );
        }
        let subscription = ProviderTypeConfig::AnthropicSubscription;
        assert_eq!(ProviderBackendConfig::Native.problem(subscription), None);
        assert_eq!(
            sdk("127.0.0.1:1", "/nix/store/x").problem(subscription),
            None
        );
        assert_eq!(sdk("[::1]:1", "/nix/store/x").problem(subscription), None);
    }

    #[test]
    fn the_sdk_backend_reaches_only_a_loopback_mock_from_the_store() {
        let subscription = ProviderTypeConfig::AnthropicSubscription;
        for address in ["8.8.8.8:443", "10.0.0.1:443", "0.0.0.0:443"] {
            assert!(
                sdk(address, "/nix/store/x").problem(subscription).is_some(),
                "{address}"
            );
        }
        assert!(
            sdk("127.0.0.1:1", "/home/me/bundle")
                .problem(subscription)
                .is_some()
        );
    }

    #[test]
    fn at_most_one_of_the_offline_mock_and_the_live_launch_is_chosen() {
        let subscription = ProviderTypeConfig::AnthropicSubscription;
        let chosen = live("/nix/store/x", "/home/me/sdk/auth", ACCOUNT);
        let live_only = ProviderBackendConfig::AgentSdk {
            offline_mock: None,
            live: Some(chosen.clone()),
            max_resident_sessions: None,
        };
        assert_eq!(live_only.problem(subscription), None);
        let both = match sdk("127.0.0.1:1", "/nix/store/x") {
            ProviderBackendConfig::AgentSdk { offline_mock, .. } => {
                ProviderBackendConfig::AgentSdk {
                    offline_mock,
                    live: Some(chosen),
                    max_resident_sessions: None,
                }
            }
            ProviderBackendConfig::Native => unreachable!(),
        };
        assert!(
            both.problem(subscription)
                .is_some_and(|reason| reason.contains("not both"))
        );
        let neither = ProviderBackendConfig::AgentSdk {
            offline_mock: None,
            live: None,
            max_resident_sessions: None,
        };
        assert_eq!(neither.problem(subscription), None);
        assert!(
            neither
                .problem(ProviderTypeConfig::OpenAi)
                .is_some_and(|reason| reason.contains("anthropic-subscription"))
        );
    }

    #[test]
    fn a_live_launch_names_a_store_outside_the_bundle_and_the_account_it_is_bound_to() {
        let subscription = ProviderTypeConfig::AnthropicSubscription;
        let problem = |live: AgentSdkLive| {
            ProviderBackendConfig::AgentSdk {
                offline_mock: None,
                live: Some(live),
                max_resident_sessions: None,
            }
            .problem(subscription)
        };
        assert_eq!(problem(live("/nix/store/x", "/p/auth", ACCOUNT)), None);
        for (case, bundle, store, account) in [
            (
                "a bundle outside the store",
                "/home/me/bundle",
                "/p/auth",
                ACCOUNT,
            ),
            ("a relative store", "/nix/store/x", "auth", ACCOUNT),
            (
                "a store with a parent link",
                "/nix/store/x",
                "/p/../q/auth",
                ACCOUNT,
            ),
            ("no account", "/nix/store/x", "/p/auth", ""),
            (
                "an email as the account",
                "/nix/store/x",
                "/p/auth",
                "me@example.com",
            ),
            ("a short digest", "/nix/store/x", "/p/auth", "acct-0123"),
            (
                "an upper-case digest",
                "/nix/store/x",
                "/p/auth",
                "acct-0123456789ABCDEF0123456789abcdef",
            ),
        ] {
            assert!(problem(live(bundle, store, account)).is_some(), "{case}");
        }
    }

    // Given: the agent-sdk backend with and without `max_resident_sessions`
    // When: it is parsed and its limit asked for
    // Then: an omitted key is the default, a positive number is taken as it is, and zero,
    //       a negative or a non-integer value is a configuration error; a native backend has none
    #[test]
    fn the_resident_session_limit_defaults_and_rejects_invalid_values() {
        let table = |limit: &str| {
            format!(
                "type = \"agent-sdk\"\n{limit}\n[offline_mock]\nbundle = \"/nix/store/x\"\naddress = \"127.0.0.1:1\"\nca_file = \"/tmp/ca.pem\"\n"
            )
        };
        let parse = |limit: &str| toml::from_str::<ProviderBackendConfig>(&table(limit));
        assert_eq!(
            parse("").unwrap().max_resident_sessions(),
            Some(DEFAULT_MAX_RESIDENT_SESSIONS)
        );
        assert_eq!(DEFAULT_MAX_RESIDENT_SESSIONS, 10);
        assert_eq!(
            parse("max_resident_sessions = 3")
                .unwrap()
                .max_resident_sessions(),
            Some(3)
        );
        for bad in [
            "max_resident_sessions = 0",
            "max_resident_sessions = -1",
            "max_resident_sessions = 1.5",
            "max_resident_sessions = \"many\"",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert_eq!(ProviderBackendConfig::Native.max_resident_sessions(), None);
    }

    #[test]
    fn a_limit_alone_is_enough_for_the_agent_sdk_backend() {
        let backend = toml::from_str::<ProviderBackendConfig>(
            "type = \"agent-sdk\"\nmax_resident_sessions = 2\n",
        )
        .unwrap();
        assert_eq!(backend.max_resident_sessions(), Some(2));
        assert_eq!(
            backend.problem(ProviderTypeConfig::AnthropicSubscription),
            None
        );
    }

    #[test]
    fn the_settings_file_has_no_way_to_redirect_a_live_launch() {
        let toml = r#"
type = "agent-sdk"
[live]
bundle = "/nix/store/x"
store = "/p/auth"
expected_account = "acct-0123456789abcdef0123456789abcdef"
address = "127.0.0.1:1"
"#;
        let error = toml::from_str::<ProviderBackendConfig>(toml).unwrap_err();
        assert!(error.to_string().contains("address"), "{error}");
        let both = r#"
type = "agent-sdk"
[offline_mock]
bundle = "/nix/store/x"
address = "127.0.0.1:1"
ca_file = "/tmp/ca.pem"
[live]
bundle = "/nix/store/x"
store = "/p/auth"
expected_account = "acct-0123456789abcdef0123456789abcdef"
"#;
        let parsed: ProviderBackendConfig = toml::from_str(both).unwrap();
        assert!(
            parsed
                .problem(ProviderTypeConfig::AnthropicSubscription)
                .is_some(),
            "a mixed configuration is a configuration error"
        );
    }
}
