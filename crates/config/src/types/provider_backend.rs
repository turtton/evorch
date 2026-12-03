//! `anthropic-subscription` プロファイルの推論 backend 選択 (ADR 0048)。
//!
//! 指定がなければ native。`agent-sdk` は offline の loopback mock を必ず併記した
//! ときだけ書ける。実サービスへ到達する設定は、認証と提供条件が確定するまで
//! 表現そのものを持たない。

use std::net::SocketAddr;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::provider::ProviderTypeConfig;

/// Claude Agent SDK を offline の mock に向ける指定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentSdkOfflineMock {
    /// 固定済みの bridge bundle (Nix store の出力ディレクトリ)。
    pub bundle: PathBuf,
    /// 上流の代わりに接続する loopback の TLS mock (`127.0.0.1:PORT` など)。
    pub address: SocketAddr,
    /// mock の証明書を信頼させる CA の PEM。
    pub ca_file: PathBuf,
}

/// プロファイルの推論 backend。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ProviderBackendConfig {
    /// 従来の自前 OAuth Messages 通信。
    Native,
    /// 常駐する Claude Agent SDK。offline の mock 指定が必須。
    AgentSdk { offline_mock: AgentSdkOfflineMock },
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
        let Self::AgentSdk { offline_mock } = self else {
            return None;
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sdk(address: &str, bundle: &str) -> ProviderBackendConfig {
        ProviderBackendConfig::AgentSdk {
            offline_mock: AgentSdkOfflineMock {
                bundle: bundle.into(),
                address: address.parse().unwrap(),
                ca_file: "/tmp/ca.pem".into(),
            },
        }
    }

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
}
