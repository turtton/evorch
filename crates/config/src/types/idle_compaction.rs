//! 入力待ち (idle) 中の自動圧縮 (`[compaction.idle]`) の設定型と、有効時間の解決を行います。
//!
//! 有効時間は「最後に成功した通常リクエストの送信から、prompt cache が切れる前に
//! 圧縮を始めるまでの分数」です。既定表・解決順・遅延の許容は、GUI と runtime が
//! 同じ値を使うようここだけに置きます。

use std::collections::BTreeMap;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{ConfigError, ProviderTypeConfig};

/// 遅延の下限 (分)。0 は Off と兼用しないため認めない。
pub const IDLE_DELAY_MIN_MINUTES: u32 = 1;
/// 遅延の上限 (分)。
pub const IDLE_DELAY_MAX_MINUTES: u32 = 1440;
/// 発火閾値 (コンテキスト使用率の %) の既定値。
pub const IDLE_THRESHOLD_PERCENT_DEFAULT: u32 = 40;
/// 発火閾値の下限。
pub const IDLE_THRESHOLD_PERCENT_MIN: u32 = 1;
/// 発火閾値の上限。通常の自動圧縮 threshold の既定 (75%) より低く保つための編集範囲。
pub const IDLE_THRESHOLD_PERCENT_MAX: u32 = 70;
/// 期限前に予約した timer が OS の suspend などで遅れて起きたとき、有効時間を
/// これだけ超えていたら送らない。既定表の最小余裕 (1 分) より短く、設定項目にはしない。
pub const IDLE_LATE_TOLERANCE_SECS: u64 = 30;

/// 時間 (分) の指定。TOML では省略 = 継承、正の整数 = Custom、`"off"` = Off、`"inherit"` = 継承。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IdleDelay {
    /// 一段上の指定 (モデルならプロバイダ、プロバイダなら種別の既定) を使う。
    #[default]
    Inherit,
    /// 指定した分数。
    Minutes(u32),
    /// この範囲では idle 圧縮をしない。
    Off,
}

impl Serialize for IdleDelay {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Inherit => serializer.serialize_str("inherit"),
            Self::Minutes(minutes) => serializer.serialize_u32(*minutes),
            Self::Off => serializer.serialize_str("off"),
        }
    }
}

impl<'de> Deserialize<'de> for IdleDelay {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DelayVisitor;

        impl Visitor<'_> for DelayVisitor {
            type Value = IdleDelay;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a positive integer of minutes, \"off\" or \"inherit\"")
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<IdleDelay, E> {
                u32::try_from(value)
                    .map(IdleDelay::Minutes)
                    .map_err(|_| E::custom("idle delay minutes are out of range"))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<IdleDelay, E> {
                u64::try_from(value)
                    .map_err(|_| E::custom("idle delay minutes must not be negative"))
                    .and_then(|value| self.visit_u64(value))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<IdleDelay, E> {
                match value {
                    "off" => Ok(IdleDelay::Off),
                    "inherit" => Ok(IdleDelay::Inherit),
                    other => Err(E::custom(format!(
                        "unknown idle delay `{other}`; expected minutes, \"off\" or \"inherit\""
                    ))),
                }
            }
        }

        deserializer.deserialize_any(DelayVisitor)
    }
}

impl JsonSchema for IdleDelay {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "IdleDelay".into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "Minutes from the last successful request, \"off\", or \"inherit\" (omit the key to inherit).",
            "anyOf": [
                {"type": "integer", "minimum": IDLE_DELAY_MIN_MINUTES, "maximum": IDLE_DELAY_MAX_MINUTES},
                {"type": "string", "enum": ["off", "inherit"]}
            ]
        })
    }
}

fn is_inherit(delay: &IdleDelay) -> bool {
    *delay == IdleDelay::Inherit
}

/// Timing for a single provider profile (the configured profile name).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct IdleProviderConfig {
    /// Timing for the whole profile. Omitted = inherit the default of the provider type.
    #[serde(skip_serializing_if = "is_inherit")]
    pub delay: IdleDelay,
    /// Timing per actual model ID. No key = inherit.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, IdleDelay>,
}

/// Settings for compacting ahead of time, during idle input wait, before the prompt cache expires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct IdleCompactionConfig {
    /// Switch for the whole feature. Default Off. `compaction.enabled = false` always takes precedence.
    pub enabled: bool,
    /// Context usage ratio that triggers it (%, integer, inclusive).
    #[schemars(range(min = 1, max = 70))]
    pub threshold_percent: u32,
    /// Timing per profile name.
    pub providers: BTreeMap<String, IdleProviderConfig>,
}

impl Default for IdleCompactionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            threshold_percent: IDLE_THRESHOLD_PERCENT_DEFAULT,
            providers: BTreeMap::new(),
        }
    }
}

/// プロバイダ種別の既定の時間 (分)。`None` は根拠がないため Off。
///
/// 値は prompt cache の寿命から 1 分ほど余裕を引いたもので、保証 TTL ではない。
#[must_use]
pub fn idle_default_delay_minutes(provider_type: ProviderTypeConfig) -> Option<u32> {
    match provider_type {
        // 購読の cache marker は 1 時間 TTL で送る。
        ProviderTypeConfig::AnthropicSubscription => Some(55),
        // 通常の ephemeral cache は 5 分。
        ProviderTypeConfig::Anthropic => Some(4),
        // 無操作時の目安 (5〜10 分) の短い側 / 下流が 5 分と仮定する。
        ProviderTypeConfig::OpenAi | ProviderTypeConfig::Openrouter => Some(4),
        ProviderTypeConfig::OpenAiCodex
        | ProviderTypeConfig::GithubCopilot
        | ProviderTypeConfig::OpenAiCompatible
        | ProviderTypeConfig::KimiSubscription
        | ProviderTypeConfig::Cursor
        | ProviderTypeConfig::OpenCodeGo
        | ProviderTypeConfig::Neuralwatt => None,
    }
}

impl IdleCompactionConfig {
    /// 実際に使われたプロファイルとモデルでの有効な時間 (分)。`None` は Off。
    ///
    /// 解決順はモデル指定、プロファイル指定、種別の既定。プロファイルが Off でも
    /// モデルの明示 Custom は有効。全体スイッチと `compaction.enabled` はここでは見ない。
    /// `provider_type` が `None` (設定にないプロファイル) では既定を使わない。
    #[must_use]
    pub fn effective_delay_minutes(
        &self,
        profile: &str,
        provider_type: Option<ProviderTypeConfig>,
        model_id: &str,
    ) -> Option<u32> {
        let entry = self.providers.get(profile);
        match entry.and_then(|entry| entry.models.get(model_id)).copied() {
            Some(IdleDelay::Minutes(minutes)) => return Some(minutes),
            Some(IdleDelay::Off) => return None,
            Some(IdleDelay::Inherit) | None => {}
        }
        match entry.map_or(IdleDelay::Inherit, |entry| entry.delay) {
            IdleDelay::Minutes(minutes) => Some(minutes),
            IdleDelay::Off => None,
            IdleDelay::Inherit => provider_type.and_then(idle_default_delay_minutes),
        }
    }

    /// 範囲を検証する。型の誤りは読み込み時の型検査で拒否済み。
    ///
    /// # Errors
    /// 範囲外の閾値・分数は完全な設定パス付きの [`ConfigError::InvalidField`]。
    pub fn validate(&self) -> Result<(), ConfigError> {
        let threshold = IDLE_THRESHOLD_PERCENT_MIN..=IDLE_THRESHOLD_PERCENT_MAX;
        if !threshold.contains(&self.threshold_percent) {
            return Err(ConfigError::InvalidField {
                path: "compaction.idle.threshold_percent".to_owned(),
                message: format!(
                    "must be an integer in {IDLE_THRESHOLD_PERCENT_MIN}..={IDLE_THRESHOLD_PERCENT_MAX}"
                ),
            });
        }
        let minutes = IDLE_DELAY_MIN_MINUTES..=IDLE_DELAY_MAX_MINUTES;
        for (profile, entry) in &self.providers {
            let check = |path: String, delay: IdleDelay| match delay {
                IdleDelay::Minutes(value) if !minutes.contains(&value) => {
                    Err(ConfigError::InvalidField {
                        path,
                        message: format!(
                            "must be in {IDLE_DELAY_MIN_MINUTES}..={IDLE_DELAY_MAX_MINUTES} minutes; use \"off\" to disable"
                        ),
                    })
                }
                _ => Ok(()),
            };
            check(
                format!("compaction.idle.providers.{profile}.delay"),
                entry.delay,
            )?;
            for (model, delay) in &entry.models {
                check(
                    format!("compaction.idle.providers.{profile}.models.{model}"),
                    *delay,
                )?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    fn parse(text: &str) -> Result<Config, toml::de::Error> {
        toml::from_str(text)
    }

    // Given: 既定の設定 / When: idle 設定を見る / Then: 全体 Off、閾値 40%、指定なし
    #[test]
    fn defaults_are_off_with_a_forty_percent_threshold() {
        let idle = Config::default().compaction.idle;

        assert!(!idle.enabled);
        assert_eq!(idle.threshold_percent, 40);
        assert!(idle.providers.is_empty());
        idle.validate().unwrap();
    }

    // Given: 種別 / When: 既定表を引く / Then: 根拠のある種別だけが分数を持つ
    #[test]
    fn provider_type_defaults_follow_the_documented_table() {
        let expected = [
            (ProviderTypeConfig::AnthropicSubscription, Some(55)),
            (ProviderTypeConfig::Anthropic, Some(4)),
            (ProviderTypeConfig::OpenAi, Some(4)),
            (ProviderTypeConfig::Openrouter, Some(4)),
            (ProviderTypeConfig::OpenAiCodex, None),
            (ProviderTypeConfig::OpenAiCompatible, None),
            (ProviderTypeConfig::Cursor, None),
            (ProviderTypeConfig::GithubCopilot, None),
            (ProviderTypeConfig::KimiSubscription, None),
            (ProviderTypeConfig::OpenCodeGo, None),
            (ProviderTypeConfig::Neuralwatt, None),
        ];
        for (kind, minutes) in expected {
            assert_eq!(idle_default_delay_minutes(kind), minutes, "{kind:?}");
        }
    }

    // Given: 3 択と階層を持つ設定 / When: 解決する
    // Then: モデル → プロファイル → 種別の順で、プロファイル Off でもモデル Custom は有効
    #[test]
    fn resolution_prefers_model_then_profile_then_kind() {
        let config = parse(
            r#"
[compaction.idle]
enabled = true
threshold_percent = 40

[compaction.idle.providers."work-claude"]
delay = 4

[compaction.idle.providers."work-claude".models]
"claude-opus-4-7" = 55
"claude-haiku-4-5" = "off"
"claude-sonnet-4-6" = "inherit"

[compaction.idle.providers."quiet"]
delay = "off"

[compaction.idle.providers."quiet".models]
"model-x" = 9

[compaction.idle.providers."same-name"]
delay = 12
"#,
        )
        .unwrap();
        let idle = &config.compaction.idle;
        let sub = Some(ProviderTypeConfig::AnthropicSubscription);
        let resolve =
            |profile: &str, kind, model: &str| idle.effective_delay_minutes(profile, kind, model);

        assert_eq!(resolve("work-claude", sub, "claude-opus-4-7"), Some(55));
        assert_eq!(resolve("work-claude", sub, "claude-haiku-4-5"), None);
        assert_eq!(resolve("work-claude", sub, "claude-sonnet-4-6"), Some(4));
        assert_eq!(resolve("work-claude", sub, "unlisted"), Some(4));
        assert_eq!(resolve("quiet", sub, "model-x"), Some(9));
        assert_eq!(resolve("quiet", sub, "model-y"), None);
        // 同名モデルでも別プロファイルの指定は流用しない。
        assert_eq!(resolve("other", sub, "claude-opus-4-7"), Some(55));
        assert_eq!(resolve("same-name", sub, "claude-opus-4-7"), Some(12));
        // プロファイル指定がなければ種別の既定、根拠のない種別と未設定プロファイルは Off。
        assert_eq!(
            resolve("none", Some(ProviderTypeConfig::Anthropic), "m"),
            Some(4)
        );
        assert_eq!(
            resolve("none", Some(ProviderTypeConfig::OpenAiCodex), "m"),
            None
        );
        assert_eq!(resolve("none", None, "m"), None);
        // 明示 Custom はどの種別でも有効。
        assert_eq!(
            resolve("same-name", Some(ProviderTypeConfig::OpenAiCodex), "m"),
            Some(12)
        );
        // モデル ID の `/` と `.` は区切りとして読み替えない。
        assert_eq!(
            resolve("work-claude", sub, "vendor/claude-opus-4-7"),
            Some(4)
        );
    }

    // Given: 範囲外・型違い・負数 / When: 読み込む / Then: 拒否される (0 は Off ではない)
    #[test]
    fn rejects_out_of_range_and_mistyped_values() {
        let invalid_values = [
            "threshold_percent = 0",
            "threshold_percent = 71",
            "threshold_percent = 40.5",
            "threshold_percent = \"40\"",
            "providers.p.delay = 0",
            "providers.p.delay = 1441",
            "providers.p.delay = -3",
            "providers.p.delay = 2.5",
            "providers.p.delay = \"soon\"",
            "providers.p.delay = true",
            "providers.p.models.m = 0",
            "providers.p.models.m = 1441",
            "providers.p.models.m = \"OFF\"",
            "providers.p.unknown = 1",
        ];
        for body in invalid_values {
            let text = format!("[compaction.idle]\n{body}\n");
            let result = parse(&text)
                .map_err(|error| error.to_string())
                .and_then(|config| {
                    config
                        .compaction
                        .idle
                        .validate()
                        .map_err(|error| error.to_string())
                });
            assert!(result.is_err(), "{body} must be rejected");
        }
        for body in [
            "threshold_percent = 1",
            "threshold_percent = 70",
            "providers.p.delay = 1440",
            "providers.p.models.m = 1",
        ] {
            let text = format!("[compaction.idle]\n{body}\n");
            parse(&text).unwrap().compaction.idle.validate().unwrap();
        }
    }

    // Given: 3 択を含む設定 / When: 直列化して再読み込みする / Then: 継承は省略され、値は保たれる
    #[test]
    fn serialization_omits_inherited_provider_delay_and_round_trips() {
        let idle = IdleCompactionConfig {
            enabled: true,
            threshold_percent: 33,
            providers: BTreeMap::from([(
                "p".to_owned(),
                IdleProviderConfig {
                    delay: IdleDelay::Inherit,
                    models: BTreeMap::from([
                        ("a".to_owned(), IdleDelay::Off),
                        ("b".to_owned(), IdleDelay::Minutes(7)),
                        ("c".to_owned(), IdleDelay::Inherit),
                    ]),
                },
            )]),
        };

        let text = toml::to_string(&idle).unwrap();

        assert!(!text.contains("delay"), "{text}");
        assert_eq!(toml::from_str::<IdleCompactionConfig>(&text).unwrap(), idle);
    }
}
