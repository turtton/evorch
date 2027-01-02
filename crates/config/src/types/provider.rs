//! プロバイダプロファイルに関する設定型を定義します。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::edit_tool::{EditToolConfig, EditToolSelection, resolve_edit_tool};
pub use super::model_attributes::ModelSpeed;
use super::reasoning_replay::ReasoningReplay;
use crate::model_capabilities::{self, Capability, Overrides, Support};

/// Provider type (representation in the config file).
///
/// The serialized identifiers are kebab-case (e.g. `anthropic-subscription`).
/// The `OpenAi` variants serialize as identifiers that do not split words (`openai`, `openai-codex`,
/// `openai-compatible`), so they are renamed individually (ADR 0030).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderTypeConfig {
    /// Anthropic API (pay-as-you-go).
    #[default]
    Anthropic,
    /// Anthropic subscription (Claude Pro / Max).
    AnthropicSubscription,
    /// OpenAI API.
    #[serde(rename = "openai")]
    OpenAi,
    /// OpenAI Codex (ChatGPT subscription integration).
    #[serde(rename = "openai-codex")]
    OpenAiCodex,
    /// GitHub Copilot.
    GithubCopilot,
    /// OpenRouter.
    Openrouter,
    /// OpenAI-compatible API (generic placeholder).
    #[serde(rename = "openai-compatible")]
    OpenAiCompatible,
    /// Kimi subscription (Kimi For Coding).
    KimiSubscription,
    /// Cursor subscription through the native agent protocol.
    Cursor,
    /// OpenCode Go (gateway compatible with OpenAI Chat Completions).
    #[serde(rename = "opencode-go")]
    OpenCodeGo,
    /// Neuralwatt (OpenAI-compatible API).
    Neuralwatt,
}

impl ProviderTypeConfig {
    /// 設定ファイル上のシリアライズ識別子を返す。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::AnthropicSubscription => "anthropic-subscription",
            Self::OpenAi => "openai",
            Self::OpenAiCodex => "openai-codex",
            Self::GithubCopilot => "github-copilot",
            Self::Openrouter => "openrouter",
            Self::OpenAiCompatible => "openai-compatible",
            Self::KimiSubscription => "kimi-subscription",
            Self::Cursor => "cursor",
            Self::OpenCodeGo => "opencode-go",
            Self::Neuralwatt => "neuralwatt",
        }
    }

    /// 画像生成の API を持ち、`agents.roles.image_generator` のチェーンに置けるか (ADR 0038)。
    pub const fn supports_image_generation(self) -> bool {
        matches!(self, Self::OpenAi)
    }

    /// 残量 (quota) を取得できる種別か (Codex / Claude subscription / Cursor / Kimi /
    /// OpenCode Go / Neuralwatt / OpenRouter)。
    pub const fn quota_supported(self) -> bool {
        matches!(
            self,
            Self::OpenAiCodex
                | Self::AnthropicSubscription
                | Self::Cursor
                | Self::KimiSubscription
                | Self::OpenCodeGo
                | Self::Neuralwatt
                | Self::Openrouter
        )
    }

    /// Returns models.dev provider slugs to try in order during metadata resolution.
    /// An empty list means no known mapping; callers fall back to profile-name guessing,
    /// uniqueness, or limit-agreement resolution.
    pub const fn models_dev_provider_candidates(self) -> &'static [&'static str] {
        match self {
            Self::KimiSubscription => &["kimi-code-plan-global", "kimi-code-plan-cn"],
            Self::OpenAi | Self::OpenAiCodex => &["openai"],
            Self::Anthropic | Self::AnthropicSubscription => &["anthropic"],
            Self::Cursor => &["cursor"],
            Self::OpenCodeGo => &["opencode-go"],
            Self::Neuralwatt => &["neuralwatt"],
            Self::GithubCopilot | Self::Openrouter | Self::OpenAiCompatible => &[],
        }
    }
}

/// API protocol used to communicate with the model (representation in the config file).
///
/// The serialized identifiers are kebab-case (e.g. `anthropic-messages`).
/// Like [`ProviderTypeConfig`], the `OpenAi` variants serialize as identifiers that do not split words
/// (`openai-responses`, `openai-completions`, `openai-codex-responses`) (ADR 0030).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ApiProtocolConfig {
    /// Anthropic Messages API.
    #[default]
    AnthropicMessages,
    /// OpenAI Responses API.
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    /// OpenAI Chat Completions API.
    #[serde(rename = "openai-completions")]
    OpenAiCompletions,
    /// OpenAI Codex Responses API. The Codex subscription backend forces `store=false` and `stream=true`.
    #[serde(rename = "openai-codex-responses")]
    OpenAiCodexResponses,
    /// Cursor Connect agent protocol.
    CursorAgent,
}

impl ApiProtocolConfig {
    /// この方式のアダプタが `service_tier` を送れるか。fast の送信可否を決める唯一の判定で、
    /// 設定の検査・GUI の選択肢・送信前の検証が共有する。
    pub const fn sends_service_tier(self) -> bool {
        matches!(
            self,
            Self::OpenAiResponses | Self::OpenAiCompletions | Self::OpenAiCodexResponses
        )
    }

    /// Codex 専用の属性 (ultrafast と Daybreak) を送れるか。
    pub const fn sends_codex_attributes(self) -> bool {
        matches!(self, Self::OpenAiCodexResponses)
    }

    /// 属性が この方式に載らない理由。載る場合は `None`。
    pub fn attribute_problem(self, attributes: super::ModelAttributes) -> Option<String> {
        use super::model_attributes::{DaybreakAccess, ModelSpeed};
        let label = match self {
            Self::AnthropicMessages => "anthropic-messages",
            Self::OpenAiResponses => "openai-responses",
            Self::OpenAiCompletions => "openai-completions",
            Self::OpenAiCodexResponses => "openai-codex-responses",
            Self::CursorAgent => "cursor-agent",
        };
        match attributes.speed {
            ModelSpeed::Standard => {}
            ModelSpeed::Fast if self.sends_service_tier() => {}
            ModelSpeed::Fast => {
                return Some(format!("speed = \"fast\" cannot be sent over {label}"));
            }
            ModelSpeed::Ultrafast if self.sends_codex_attributes() => {}
            ModelSpeed::Ultrafast => {
                return Some(format!(
                    "speed = \"ultrafast\" is a Codex tier and cannot be sent over {label}"
                ));
            }
        }
        (attributes.daybreak != DaybreakAccess::Off && !self.sends_codex_attributes()).then(|| {
            format!(
                "daybreak = \"{}\" is a Codex program and cannot be sent over {label}",
                attributes.daybreak.as_str()
            )
        })
    }
}

/// How a credential is referenced.
///
/// It never holds the secret itself; it only describes where to obtain it (keyring service name and
/// account name, or an environment variable name). That this type contains no secret material is
/// a hard contract of this crate.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum CredentialRefConfig {
    /// Obtained from the OS keyring.
    Keyring {
        /// Keyring service name.
        service: String,
        /// Keyring account name.
        account: String,
    },
    /// Obtained from an environment variable.
    Env {
        /// Environment variable name.
        var: String,
    },
}

// serde は内部タグ付き enum で未知フィールドを拒否できないため、秘密素材を含まない
// ハードな契約を各 variant の厳格なミラー構造体で保証する。
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum CredentialRefDe {
    Keyring(KeyringRefDe),
    Env(EnvRefDe),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyringRefDe {
    service: String,
    account: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvRefDe {
    var: String,
}

impl From<CredentialRefDe> for CredentialRefConfig {
    fn from(value: CredentialRefDe) -> Self {
        match value {
            CredentialRefDe::Keyring(KeyringRefDe { service, account }) => {
                Self::Keyring { service, account }
            }
            CredentialRefDe::Env(EnvRefDe { var }) => Self::Env { var },
        }
    }
}

impl<'de> Deserialize<'de> for CredentialRefConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        CredentialRefDe::deserialize(deserializer).map(Into::into)
    }
}

impl Default for CredentialRefConfig {
    fn default() -> Self {
        Self::Env {
            var: "ANTHROPIC_API_KEY".to_string(),
        }
    }
}

/// Kind of model (ADR 0038): a model used for conversation or a model used for image generation.
///
/// Written in TOML as `chat` / `image_generation`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ModelKind {
    /// Model for conversation. Can be placed in the chains of ordinary roles, categories and the compactor.
    Chat,
    /// Model for image generation. Can be placed only in the chain of `agents.roles.image_generator`.
    ImageGeneration,
}

/// 種別を省略したモデルを画像生成用と推定する ID の接頭辞 (大文字小文字を区別しない)。
pub use crate::model_capabilities::IMAGE_GENERATION_PREFIXES as IMAGE_GENERATION_MODEL_PREFIXES;

impl ModelKind {
    /// すべての種別 (選択肢の表示順)。
    pub const ALL: [Self; 2] = [Self::Chat, Self::ImageGeneration];

    /// 設定ファイル上の表現。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::ImageGeneration => "image_generation",
        }
    }

    /// `kind` を省略したモデルの種別を ID から推定する。
    ///
    /// [`IMAGE_GENERATION_MODEL_PREFIXES`] のいずれかで始まる ID は画像生成用、それ以外は
    /// 会話用とする。判定は capability table ([`crate::model_capabilities`]) が行う。
    pub fn infer(model_id: &str) -> Self {
        Self::resolve(model_id, None)
    }

    fn resolve(model_id: &str, written: Option<Self>) -> Self {
        let overrides = Overrides {
            kind: written,
            ..Overrides::default()
        };
        let resolved =
            model_capabilities::resolve(Capability::ImageGeneration, model_id, None, &overrides);
        match resolved.support {
            Support::Supported => Self::ImageGeneration,
            Support::Unsupported | Support::Unknown => Self::Chat,
        }
    }
}

impl std::fmt::Display for ModelKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Settings for a model ID and its availability.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = model_entry_accepts_string)]
pub struct ModelEntryConfig {
    /// Model ID.
    pub id: String,
    /// Whether the model is available. Enabled when omitted.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Kind of model (ADR 0038). When omitted, it is inferred from the ID: `image_generation` if it starts with
    /// `gpt-image-` / `chatgpt-image-` / `dall-e-`, otherwise `chat`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ModelKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_source: Option<MetadataSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// USD per million tokens; omitted prices may be supplied by the catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_price: Option<f64>,
    /// Fast (priority) request prices; omitted prices may be supplied by the catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_price: Option<ModelPricing>,
    /// Input-size tiers; when present they replace the catalog's tiers entirely.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_tiers: Option<Vec<PriceTier>>,
    /// List of reasoning efforts selectable for this model. When omitted, the common default list is offered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_levels: Option<Vec<String>>,
    /// File-editing tool presented to this model. When omitted, the profile's `edit_tool` applies,
    /// and if that is also absent, the default rule applies (`gpt-<N>` (N≥5) on OpenAI / OpenAI Codex uses
    /// apply-patch, everything else uses edit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_tool: Option<EditToolConfig>,
    /// Chat Completions only. Whether reasoning this model generates is resent to the same model ID as
    /// `reasoning_content`; recorded when generated, so changing it affects only reasoning generated
    /// afterwards. Omitted: built-in rule by model ID (Kimi, Moonshot, DeepSeek). Reasoning generated by
    /// another model, or saved before this setting existed, follows the built-in rule and is resent only to
    /// Kimi/Moonshot models: a Kimi entry set to `omit` still receives DeepSeek-generated reasoning right
    /// after a switch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_replay: Option<ReasoningReplay>,
    /// Whether this model accepts image input, overriding models.dev. Currently shown by the Agent
    /// roles settings check for multimodal_looker and the worker `visual` category; how images in
    /// history are sent still follows models.dev.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_input: Option<bool>,
}

/// USD per million tokens. Each `None` is unknown, not zero/free.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ModelPricing {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

impl ModelPricing {
    /// Fills each unknown price from `fallback`.
    pub fn or(self, fallback: Self) -> Self {
        Self {
            input: self.input.or(fallback.input),
            output: self.output.or(fallback.output),
            cache_read: self.cache_read.or(fallback.cache_read),
            cache_write: self.cache_write.or(fallback.cache_write),
        }
    }

    fn is_unknown(&self) -> bool {
        *self == Self::default()
    }
}

/// Prices of a whole request whose input tokens exceed `above_input_tokens`.
/// Omitted prices keep the rate of the set the tier belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PriceTier {
    pub above_input_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
}

impl PriceTier {
    pub fn pricing(&self) -> ModelPricing {
        ModelPricing {
            input: self.input,
            output: self.output,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
        }
    }
}

/// Base prices and the input-size tiers that replace them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PriceSet {
    pub base: ModelPricing,
    pub tiers: Vec<PriceTier>,
}

impl PriceSet {
    /// The highest tier whose threshold `input_tokens` exceeds, otherwise the base prices.
    pub fn rates_for(&self, input_tokens: u64) -> ModelPricing {
        self.tiers
            .iter()
            .filter(|tier| input_tokens > tier.above_input_tokens)
            .max_by_key(|tier| tier.above_input_tokens)
            .map_or(self.base, |tier| tier.pricing().or(self.base))
    }

    fn is_unknown(&self) -> bool {
        self.base.is_unknown() && self.tiers.iter().all(|tier| tier.pricing().is_unknown())
    }
}

/// A model's resolved prices for standard and fast requests.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PriceSchedule {
    pub standard: PriceSet,
    pub fast: Option<PriceSet>,
}

impl PriceSchedule {
    /// Prices for one request. A fast request without known fast prices, and any fast
    /// price left unknown, uses the standard price, so its cost is a lower bound.
    pub fn rates_for(&self, input_tokens: u64, speed: ModelSpeed) -> ModelPricing {
        let standard = self.standard.rates_for(input_tokens);
        match (speed, &self.fast) {
            (ModelSpeed::Fast, Some(fast)) => fast.rates_for(input_tokens).or(standard),
            (ModelSpeed::Fast, None) | (ModelSpeed::Standard | ModelSpeed::Ultrafast, _) => {
                standard
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum MetadataSource {
    Manual,
    ModelsDev,
    ProviderDefault,
}

const fn default_true() -> bool {
    true
}

impl ModelEntryConfig {
    /// 有効なモデルエントリを作成する。
    pub fn enabled(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            enabled: true,
            kind: None,
            metadata_source: None,
            metadata_ref: None,
            preset: None,
            context_window: None,
            input_price: None,
            output_price: None,
            cache_read_price: None,
            cache_write_price: None,
            fast_price: None,
            price_tiers: None,
            effort_levels: None,
            edit_tool: None,
            reasoning_replay: None,
            image_input: None,
        }
    }

    /// 有効なモデルエントリを、ID から推定した種別を明示して作成する。
    ///
    /// GUI でモデルを追加するときに使い、推定した種別を設定に書き込む (ADR 0038)。
    pub fn enabled_with_inferred_kind(id: impl Into<String>) -> Self {
        let id = id.into();
        Self {
            kind: Some(ModelKind::infer(&id)),
            ..Self::enabled(id)
        }
    }

    /// 実効の種別。明示した `kind`、なければ ID からの推定。
    pub fn effective_kind(&self) -> ModelKind {
        ModelKind::resolve(&self.id, self.kind)
    }

    /// Resolves each price from static TOML first, then caller-selected catalog data.
    /// Static tiers replace catalog tiers as a whole. Returns `None` only when every
    /// price is unknown; no I/O is performed.
    pub fn pricing_for(&self, catalog: Option<PriceSchedule>) -> Option<PriceSchedule> {
        let catalog = catalog.unwrap_or_default();
        let base = ModelPricing {
            input: self.input_price,
            output: self.output_price,
            cache_read: self.cache_read_price,
            cache_write: self.cache_write_price,
        };
        let fast = match (self.fast_price, catalog.fast) {
            (None, fast) => fast,
            (Some(base), None) => Some(PriceSet {
                base,
                tiers: Vec::new(),
            }),
            (Some(base), Some(fast)) => Some(PriceSet {
                base: base.or(fast.base),
                tiers: fast.tiers,
            }),
        };
        let schedule = PriceSchedule {
            standard: PriceSet {
                base: base.or(catalog.standard.base),
                tiers: self.price_tiers.clone().unwrap_or(catalog.standard.tiers),
            },
            fast,
        };
        (!schedule.standard.is_unknown()
            || schedule
                .fast
                .as_ref()
                .is_some_and(|fast| !fast.is_unknown()))
        .then_some(schedule)
    }
}

// 旧文字列表現は enabled=true のエントリとだけ等価とする。
impl PartialEq<&str> for ModelEntryConfig {
    fn eq(&self, other: &&str) -> bool {
        self.enabled && self.id == *other
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelEntryDe {
    id: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    kind: Option<ModelKind>,
    #[serde(default)]
    metadata_source: Option<MetadataSource>,
    #[serde(default)]
    metadata_ref: Option<String>,
    #[serde(default)]
    preset: Option<String>,
    #[serde(default)]
    context_window: Option<u64>,
    #[serde(default)]
    input_price: Option<f64>,
    #[serde(default)]
    output_price: Option<f64>,
    #[serde(default)]
    cache_read_price: Option<f64>,
    #[serde(default)]
    cache_write_price: Option<f64>,
    #[serde(default)]
    fast_price: Option<ModelPricing>,
    #[serde(default)]
    price_tiers: Option<Vec<PriceTier>>,
    #[serde(default)]
    effort_levels: Option<Vec<String>>,
    #[serde(default)]
    edit_tool: Option<EditToolConfig>,
    #[serde(default)]
    reasoning_replay: Option<ReasoningReplay>,
    #[serde(default)]
    image_input: Option<bool>,
}

impl<'de> Deserialize<'de> for ModelEntryConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ModelEntryVisitor;

        impl<'de> serde::de::Visitor<'de> for ModelEntryVisitor {
            type Value = ModelEntryConfig;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a non-empty model ID string or a model entry table")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                let id = value.trim();
                if id.is_empty() {
                    return Err(E::custom("model ID must not be empty"));
                }
                Ok(ModelEntryConfig::enabled(id))
            }

            fn visit_map<M>(self, map: M) -> Result<Self::Value, M::Error>
            where
                M: serde::de::MapAccess<'de>,
            {
                let entry =
                    ModelEntryDe::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(ModelEntryConfig {
                    id: entry.id,
                    enabled: entry.enabled,
                    kind: entry.kind,
                    metadata_source: entry.metadata_source,
                    metadata_ref: entry.metadata_ref,
                    preset: entry.preset,
                    context_window: entry.context_window,
                    input_price: entry.input_price,
                    output_price: entry.output_price,
                    cache_read_price: entry.cache_read_price,
                    cache_write_price: entry.cache_write_price,
                    fast_price: entry.fast_price,
                    price_tiers: entry.price_tiers,
                    effort_levels: entry.effort_levels,
                    edit_tool: entry.edit_tool,
                    reasoning_replay: entry.reasoning_replay,
                    image_input: entry.image_input,
                })
            }
        }

        deserializer.deserialize_any(ModelEntryVisitor)
    }
}

fn model_entry_accepts_string(schema: &mut schemars::Schema) {
    let object = std::mem::take(schema);
    *schema = schemars::json_schema!({
        "anyOf": [
            { "type": "string", "minLength": 1, "pattern": "\\S" },
            object
        ]
    });
}

/// Settings for a single provider profile.
///
/// The key of the `providers` map in [`super::Config`] becomes the profile name.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(transform = add_sugar_properties)]
pub struct ProviderProfileConfig {
    /// Provider type.
    pub provider_type: ProviderTypeConfig,
    /// API protocol used for communication.
    pub api_protocol: ApiProtocolConfig,
    /// Base URL of the API.
    pub base_url: String,
    /// Credential reference.
    pub credential: CredentialRefConfig,
    /// List of model IDs and their availability.
    pub models: Vec<ModelEntryConfig>,
    /// List of model IDs to exclude.
    pub excluded_models: Vec<String>,
    /// Model ID used by default.
    pub default_model: String,
    /// File-editing tool presented to this profile's models. The `edit_tool` of a model entry
    /// takes precedence. When omitted, the default rule applies (`gpt-<N>` (N≥5) on OpenAI / OpenAI Codex
    /// uses apply-patch, everything else uses edit).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edit_tool: Option<EditToolConfig>,
    /// Whether to show the remaining quota in the footer. When omitted, it is on for the types whose quota can be
    /// retrieved (Codex / Claude subscription / Cursor / Kimi / OpenCode Go / Neuralwatt / OpenRouter)
    /// and off for the rest.
    /// For types whose quota cannot be retrieved, it is never shown regardless of the value. The decision to show and to
    /// retrieve is made only by [`Self::show_quota_enabled`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_quota: Option<bool>,
    /// Inference backend (`anthropic-subscription` only. ADR 0048). When omitted, the default for new runs applies
    /// (`agent-sdk`; it can start only when the startup material of a dedicated profile, such as `sdk_live`, is complete).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<super::ProviderBackendConfig>,
    /// Provides the live startup material for `agent-sdk` (bundle, dedicated store, expected account) while
    /// `backend` is omitted (`anthropic-subscription` only). Combining it with an explicit `backend = { type = "agent-sdk" }`
    /// that carries its own `live` or `offline_mock` is a configuration error; one that carries neither (only
    /// `max_resident_sessions`) is accepted and takes its launch material from here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdk_live: Option<super::AgentSdkLive>,
    /// Where this profile sends what the Claude Agent SDK cannot do (`anthropic-subscription` only).
    /// Nothing is sent anywhere that is not named here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdk_fallback: Option<super::SdkFallbackConfig>,
    /// Maximum number of inference requests that can be sent to this profile concurrently (1 or more). Unlimited when omitted.
    /// The key is the profile name, and the count is summed across projects, roles and models of the same core.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_concurrent_requests: Option<std::num::NonZeroU32>,
    /// While the quota usage is at or above this value (% in 1..=100), this profile is avoided at the first selection of a new run.
    /// When omitted, usage never stops it. Only windows whose period and range can be determined structurally are considered. It does not stop
    /// when usage cannot be obtained or judged. Only settings the runtime has applied take effect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_at_quota_used_percent: Option<u8>,
    /// While the balance (whole dollars) is below this value, this profile is avoided at the first selection of a new run.
    /// 0 can also be specified (stops on a negative balance). When omitted, the balance never stops it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_below_balance_usd: Option<u32>,
    /// Reference to the OpenRouter Management key (`openrouter` only). If present, the account balance is read only through the official
    /// `/credits` endpoint (it is not sent to the inference destination or `base_url`). When omitted, the remaining limit is read from
    /// `{base_url}/key` with the normal key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub management_credential: Option<CredentialRefConfig>,
    /// Whether this `openai-compatible` endpoint accepts the `service_tier` that `speed = "fast"` sends.
    /// When false the settings screen does not offer Fast; a saved `speed = "fast"` still loads and is still
    /// sent. Other types ignore it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub supports_fast: bool,
}

impl ProviderProfileConfig {
    /// quota による停止のルールを 1 つでも持つか。
    pub fn has_stop_rule(&self) -> bool {
        self.stop_at_quota_used_percent.is_some() || self.stop_below_balance_usd.is_some()
    }

    /// Whether this profile has the Agent SDK client (`anthropic-subscription` with
    /// `anthropic-messages`). It does not depend on the backend a new run picks.
    pub fn has_subscription_clients(&self) -> bool {
        self.provider_type == ProviderTypeConfig::AnthropicSubscription
            && self.api_protocol == ApiProtocolConfig::AnthropicMessages
    }

    /// この profile の quota を取得できるか。種別が対応していても、新規 run が `agent-sdk` の
    /// profile (明示、または `backend` 省略の既定) は取得しない (取得は OAuth の認証・refresh で
    /// 実サービスへ接続するため。ADR 0048: SDK の profile はその認証を起動しない)。
    pub fn quota_supported(&self) -> bool {
        self.provider_type.quota_supported()
            && self.new_run_backend() != Some(super::SubscriptionBackend::AgentSdk)
    }

    /// 新規・空の run がこの profile で使う subscription backend。`anthropic-subscription` 以外は
    /// `None`。常に `agent-sdk` (ADR 0048)。
    /// 既存の run はこの値ではなく、開始時に保存した選択に従う。
    pub fn new_run_backend(&self) -> Option<super::SubscriptionBackend> {
        if self.provider_type != ProviderTypeConfig::AnthropicSubscription {
            return None;
        }
        Some(super::SubscriptionBackend::AgentSdk)
    }

    /// `backend` が backend の選択として明示されているか。起動材料を持たない
    /// `agent-sdk` (`max_resident_sessions` だけを書いたもの) は上限の置き場であって選択ではなく、
    /// 省略時と同じく明示とは数えない: 既存 run の backend 判定を変えてはならない。
    pub fn backend_is_explicit(&self) -> bool {
        match &self.backend {
            None => false,
            Some(super::ProviderBackendConfig::AgentSdk {
                offline_mock: None,
                live: None,
                ..
            }) => false,
            Some(_) => true,
        }
    }

    /// この profile が `agent-sdk` を起動するための材料。明示の `backend = agent-sdk` の
    /// `offline_mock` / `live` か、`sdk_live`。どちらも無ければ `None` (SDK は起動できない。
    /// 材料を持たない明示 `agent-sdk` も、省略時と同じく `sdk_live` かサインインから得る)。
    pub fn sdk_setup(&self) -> Option<super::AgentSdkSetup> {
        match &self.backend {
            Some(super::ProviderBackendConfig::AgentSdk {
                offline_mock: Some(mock),
                ..
            }) => Some(super::AgentSdkSetup::OfflineMock(mock.clone())),
            Some(super::ProviderBackendConfig::AgentSdk {
                live: Some(live), ..
            }) => Some(super::AgentSdkSetup::Live(live.clone())),
            _ => self.sdk_live.clone().map(super::AgentSdkSetup::Live),
        }
    }

    /// フッターに quota を表示するか (明示値、なければ種別の既定。取得できない種別は常に false)。
    pub fn show_quota_enabled(&self) -> bool {
        self.quota_supported() && self.show_quota.unwrap_or(true)
    }

    /// 有効なモデル ID を設定順で返す。
    pub fn enabled_model_ids(&self) -> Vec<String> {
        self.models
            .iter()
            .filter(|entry| entry.enabled)
            .map(|entry| entry.id.clone())
            .collect()
    }

    /// `effort_levels` を明示したモデルの推論強度一覧をモデル ID ごとに返す。
    pub fn effort_levels_by_model(&self) -> std::collections::BTreeMap<String, Vec<String>> {
        self.models
            .iter()
            .filter_map(|entry| Some((entry.id.clone(), entry.effort_levels.clone()?)))
            .collect()
    }

    /// 利用可否によらずすべてのモデル ID を設定順で返す。
    pub fn model_ids(&self) -> impl Iterator<Item = &str> {
        self.models.iter().map(|entry| entry.id.as_str())
    }

    /// このプロファイルで `model_id` を使うときの実効の種別 (ADR 0038)。
    ///
    /// 同じ ID の登録があればその実効の種別、なければ ID からの推定。
    pub fn model_kind(&self, model_id: &str) -> ModelKind {
        self.models
            .iter()
            .find(|entry| entry.id == model_id)
            .map_or_else(
                || ModelKind::infer(model_id),
                ModelEntryConfig::effective_kind,
            )
    }

    /// `model_id` (プロファイル名を除いたモデル ID) に提示する編集ツールを返す。
    ///
    /// model entry > プロファイル > 既定判定の順に解決する。
    pub fn edit_tool_for(&self, model_id: &str) -> EditToolConfig {
        resolve_edit_tool(self.provider_type, self.edit_tool, model_id, |id| {
            self.models
                .iter()
                .filter(|entry| entry.id == id)
                .find_map(|entry| entry.edit_tool)
        })
    }

    /// routing へ渡す `reasoning_replay` の上書き (モデル ID ごと) を返す。
    ///
    /// 重複したエントリでは `edit_tool_for` と同じく、最初の未設定でない値を使う。
    pub fn reasoning_replay_overrides(
        &self,
    ) -> std::collections::BTreeMap<String, ReasoningReplay> {
        let mut overrides = std::collections::BTreeMap::new();
        for entry in &self.models {
            if let Some(mode) = entry.reasoning_replay {
                overrides.entry(entry.id.clone()).or_insert(mode);
            }
        }
        overrides
    }

    /// routing へ渡す編集ツールの上書き (プロファイルと model entry の指定) を返す。
    pub fn edit_tool_selection(&self) -> EditToolSelection {
        let mut models = std::collections::BTreeMap::new();
        for entry in &self.models {
            if let Some(tool) = entry.edit_tool {
                models.entry(entry.id.clone()).or_insert(tool);
            }
        }
        EditToolSelection {
            profile: self.edit_tool,
            models,
        }
    }
}

/// Codex CLI 同梱カタログの既定モデル一覧 (2026-09)。
pub const CODEX_DEFAULT_MODELS: &[&str] = &[
    "gpt-6-astra",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-5.5",
];

/// Codex プロファイルで既定選択するモデル。
pub const CODEX_DEFAULT_MODEL: &str = "gpt-6-astra";

/// OpenAI API (Responses) の既定ベース URL。
pub const OPENAI_DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

/// OpenAI API プロファイルの既定モデル一覧。
pub const OPENAI_DEFAULT_MODELS: &[&str] = &[
    "gpt-6-astra",
    "gpt-6.3-astra",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-5.5",
];

/// OpenAI API の credential 省略時に使う環境変数名。
pub const OPENAI_API_KEY_ENV: &str = "OPENAI_API_KEY";

/// OpenAI API プロファイルで既定選択するモデル。
pub const OPENAI_DEFAULT_MODEL: &str = "gpt-6-astra";

/// Kimi For Coding (サブスクリプション) の既定ベース URL。
pub const KIMI_DEFAULT_BASE_URL: &str = "https://api.kimi.com/coding/v1";

/// Kimi サブスクリプションの既定モデル一覧。
pub const KIMI_DEFAULT_MODELS: &[&str] = &["kimi-for-coding", "kimi-k2-thinking"];

/// Kimi サブスクリプションで既定選択するモデル。
pub const KIMI_DEFAULT_MODEL: &str = "kimi-for-coding";

/// OpenCode Go gateway の既定ベース URL (gateway ルート)。
///
/// Chat は `{base}/openai/v1/chat/completions`、モデル一覧は `{base}/v1/models`、
/// quota は `{base}/v1/usage` を使う。
pub const OPENCODE_GO_DEFAULT_BASE_URL: &str = "https://opencode.ai/inference/go";

/// OpenCode Go の初期モデル (保存時に有効な既定が必要なため一件だけ置く)。
pub const OPENCODE_GO_DEFAULT_MODEL: &str = "kimi-k3";

/// OpenCode Go の credential 省略時に使う環境変数名。
pub const OPENCODE_GO_API_KEY_ENV: &str = "OPENCODE_API_KEY";

/// Neuralwatt の既定ベース URL (v1 ルート)。
pub const NEURALWATT_DEFAULT_BASE_URL: &str = "https://api.neuralwatt.com/v1";

/// Neuralwatt の初期モデル (保存時に有効な既定が必要なため一件だけ置く)。
pub const NEURALWATT_DEFAULT_MODEL: &str = "nw-small";

/// Neuralwatt の credential 省略時に使う環境変数名。
pub const NEURALWATT_API_KEY_ENV: &str = "NEURALWATT_API_KEY";

/// OpenRouter の既定ベース URL (OpenAI 互換の v1 ルート)。
pub const OPENROUTER_DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// OpenRouter の初期モデル (Auto Router。保存時に有効な既定が必要なため一件だけ置く)。
pub const OPENROUTER_DEFAULT_MODEL: &str = "openrouter/auto";

/// OpenRouter の credential 省略時に使う環境変数名。
pub const OPENROUTER_API_KEY_ENV: &str = "OPENROUTER_API_KEY";

/// The start of the keychain accounts the settings screen stores an OpenRouter Management key
/// under. A provider's own `credential` must not name one, so the key is never sent to a
/// destination other than the one the balance is read from.
pub const MANAGEMENT_ACCOUNT_PREFIX: &str = "evorch-management-";

/// Whether `account` is one the settings screen stores a Management key under.
#[must_use]
pub fn is_management_account(account: &str) -> bool {
    account.starts_with(MANAGEMENT_ACCOUNT_PREFIX)
}

impl Default for ProviderProfileConfig {
    fn default() -> Self {
        Self {
            provider_type: ProviderTypeConfig::default(),
            api_protocol: ApiProtocolConfig::default(),
            base_url: "https://api.anthropic.com".to_string(),
            credential: CredentialRefConfig::default(),
            models: vec![ModelEntryConfig::enabled("claude-sonnet-4-5")],
            excluded_models: Vec::new(),
            default_model: "claude-sonnet-4-5".to_string(),
            edit_tool: None,
            show_quota: None,
            backend: None,
            sdk_live: None,
            sdk_fallback: None,
            max_concurrent_requests: None,
            stop_at_quota_used_percent: None,
            stop_below_balance_usd: None,
            management_credential: None,
            supports_fast: false,
        }
    }
}

// sugar 形式 (type エイリアスと api_key_env) を正規形へ畳み込む必要があるため、
// CredentialRefDe と同じミラー構造体パターンで deserialization を行う。
// deny_unknown_fields はミラー側で維持される。
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ProviderProfileDe {
    #[serde(alias = "type")]
    provider_type: ProviderTypeConfig,
    api_protocol: Option<ApiProtocolConfig>,
    base_url: Option<String>,
    credential: Option<CredentialRefConfig>,
    api_key_env: Option<String>,
    models: Vec<ModelEntryConfig>,
    excluded_models: Vec<String>,
    default_model: String,
    edit_tool: Option<EditToolConfig>,
    show_quota: Option<bool>,
    backend: Option<super::ProviderBackendConfig>,
    sdk_live: Option<super::AgentSdkLive>,
    sdk_fallback: Option<super::SdkFallbackConfig>,
    max_concurrent_requests: Option<std::num::NonZeroU32>,
    stop_at_quota_used_percent: Option<u8>,
    stop_below_balance_usd: Option<u32>,
    management_credential: Option<CredentialRefConfig>,
    supports_fast: bool,
}

// 省略フィールドは公開構造体の既定値で補完する (コンテナ serde(default) の契約)。
// モデルと認証・プロトコルの既定化は TryFrom 側でプロバイダ種別と sugar 規則を考慮する。
#[allow(clippy::derivable_impls)]
impl Default for ProviderProfileDe {
    fn default() -> Self {
        Self {
            provider_type: ProviderTypeConfig::default(),
            api_protocol: None,
            base_url: None,
            credential: None,
            api_key_env: None,
            models: Vec::new(),
            excluded_models: Vec::new(),
            default_model: String::new(),
            edit_tool: None,
            show_quota: None,
            backend: None,
            sdk_live: None,
            sdk_fallback: None,
            max_concurrent_requests: None,
            stop_at_quota_used_percent: None,
            stop_below_balance_usd: None,
            management_credential: None,
            supports_fast: false,
        }
    }
}

impl TryFrom<ProviderProfileDe> for ProviderProfileConfig {
    type Error = String;

    fn try_from(value: ProviderProfileDe) -> Result<Self, Self::Error> {
        if value.credential.is_some() && value.api_key_env.is_some() {
            return Err(
                "api_key_env and credential are mutually exclusive; use one or the other"
                    .to_string(),
            );
        }
        if value
            .api_key_env
            .as_ref()
            .is_some_and(|var| var.trim().is_empty())
        {
            return Err("api_key_env must not be empty".to_string());
        }
        if let Some(percent) = value.stop_at_quota_used_percent
            && !(1..=100).contains(&percent)
        {
            return Err(format!(
                "stop_at_quota_used_percent must be between 1 and 100, got {percent}"
            ));
        }
        if value.management_credential.is_some()
            && value.provider_type != ProviderTypeConfig::Openrouter
        {
            return Err(format!(
                "management_credential can only be set on an openrouter profile, not {}",
                value.provider_type.as_str()
            ));
        }
        if let Some(CredentialRefConfig::Keyring { account, .. }) = &value.management_credential
            && crate::is_cloud_account(account)
        {
            return Err(format!(
                "management_credential must not name a keychain account starting with {:?}; those hold cloud provider tokens",
                crate::CLOUD_ACCOUNT_PREFIX
            ));
        }
        if let Some(problem) = value
            .backend
            .as_ref()
            .and_then(|backend| backend.problem(value.provider_type))
        {
            return Err(problem);
        }
        if let Some(live) = &value.sdk_live {
            if value.provider_type != ProviderTypeConfig::AnthropicSubscription {
                return Err(format!(
                    "sdk_live can only be set on an anthropic-subscription profile, not {}",
                    value.provider_type.as_str()
                ));
            }
            // A backend that names no launch of its own (only `max_resident_sessions`) leaves
            // `sdk_live` as the single source of the launch material.
            if matches!(
                &value.backend,
                Some(super::ProviderBackendConfig::AgentSdk { live, offline_mock, .. })
                    if live.is_some() || offline_mock.is_some()
            ) {
                return Err(
                    "sdk_live and backend = agent-sdk both give the launch of the SDK; use one of them"
                        .to_owned(),
                );
            }
            if let Some(problem) = super::provider_backend::live_problem(live) {
                return Err(problem.replace("live.", "sdk_live."));
            }
        }
        if let Some(fallback) = &value.sdk_fallback {
            if value.provider_type != ProviderTypeConfig::AnthropicSubscription {
                return Err(format!(
                    "sdk_fallback can only be set on an anthropic-subscription profile, not {}",
                    value.provider_type.as_str()
                ));
            }
            for (key, named) in [
                ("structured_output", fallback.structured_output.as_ref()),
                ("web_search", fallback.web_search.as_ref()),
            ] {
                if named.is_some_and(|profile| profile.trim().is_empty()) {
                    return Err(format!("sdk_fallback.{key} must name a profile"));
                }
            }
        }
        let credential = match value.api_key_env {
            Some(var) => CredentialRefConfig::Env { var },
            None => value
                .credential
                .unwrap_or_else(|| match value.provider_type {
                    ProviderTypeConfig::OpenAi => CredentialRefConfig::Env {
                        var: OPENAI_API_KEY_ENV.to_owned(),
                    },
                    ProviderTypeConfig::OpenCodeGo => CredentialRefConfig::Env {
                        var: OPENCODE_GO_API_KEY_ENV.to_owned(),
                    },
                    ProviderTypeConfig::Neuralwatt => CredentialRefConfig::Env {
                        var: NEURALWATT_API_KEY_ENV.to_owned(),
                    },
                    ProviderTypeConfig::Openrouter => CredentialRefConfig::Env {
                        var: OPENROUTER_API_KEY_ENV.to_owned(),
                    },
                    _ => CredentialRefConfig::default(),
                }),
        };
        if let CredentialRefConfig::Keyring { account, .. } = &credential
            && is_management_account(account)
        {
            return Err(format!(
                "credential must not name a keychain account starting with {MANAGEMENT_ACCOUNT_PREFIX:?}; those hold Management keys"
            ));
        }
        if let CredentialRefConfig::Keyring { account, .. } = &credential
            && crate::is_cloud_account(account)
        {
            return Err(format!(
                "credential must not name a keychain account starting with {:?}; those hold cloud provider tokens",
                crate::CLOUD_ACCOUNT_PREFIX
            ));
        }
        // api_protocol が省略された場合のみ、種別ごとの既定プロトコルを適用する。
        // 明示指定は常に優先される。
        let api_protocol = value.api_protocol.unwrap_or(match value.provider_type {
            ProviderTypeConfig::OpenAi => ApiProtocolConfig::OpenAiResponses,
            ProviderTypeConfig::OpenAiCompatible
            | ProviderTypeConfig::KimiSubscription
            | ProviderTypeConfig::OpenCodeGo
            | ProviderTypeConfig::Neuralwatt
            | ProviderTypeConfig::Openrouter => ApiProtocolConfig::OpenAiCompletions,
            ProviderTypeConfig::Cursor => ApiProtocolConfig::CursorAgent,
            _ => ApiProtocolConfig::default(),
        });
        let (default_models, default_model): (&[&str], &str) = match value.provider_type {
            ProviderTypeConfig::OpenAi => (OPENAI_DEFAULT_MODELS, OPENAI_DEFAULT_MODEL),
            ProviderTypeConfig::OpenAiCodex => (CODEX_DEFAULT_MODELS, CODEX_DEFAULT_MODEL),
            ProviderTypeConfig::KimiSubscription => (KIMI_DEFAULT_MODELS, KIMI_DEFAULT_MODEL),
            ProviderTypeConfig::Cursor => (CURSOR_DEFAULT_MODELS, CURSOR_DEFAULT_MODEL),
            ProviderTypeConfig::OpenCodeGo => {
                (&[OPENCODE_GO_DEFAULT_MODEL], OPENCODE_GO_DEFAULT_MODEL)
            }
            ProviderTypeConfig::Neuralwatt => {
                (&[NEURALWATT_DEFAULT_MODEL], NEURALWATT_DEFAULT_MODEL)
            }
            ProviderTypeConfig::Openrouter => {
                (&[OPENROUTER_DEFAULT_MODEL], OPENROUTER_DEFAULT_MODEL)
            }
            ProviderTypeConfig::Anthropic
            | ProviderTypeConfig::AnthropicSubscription
            | ProviderTypeConfig::GithubCopilot
            | ProviderTypeConfig::OpenAiCompatible => (&["claude-sonnet-4-5"], "claude-sonnet-4-5"),
        };
        let models = if value.models.is_empty() {
            default_models
                .iter()
                .copied()
                .map(ModelEntryConfig::enabled)
                .collect()
        } else {
            value.models
        };
        let default_model = if value.default_model.is_empty() {
            default_model.to_owned()
        } else {
            value.default_model
        };
        let base_url = value.base_url.unwrap_or_else(|| match value.provider_type {
            ProviderTypeConfig::OpenAi => OPENAI_DEFAULT_BASE_URL.to_owned(),
            ProviderTypeConfig::KimiSubscription => KIMI_DEFAULT_BASE_URL.to_owned(),
            ProviderTypeConfig::Cursor => CURSOR_DEFAULT_BASE_URL.to_owned(),
            ProviderTypeConfig::OpenCodeGo => OPENCODE_GO_DEFAULT_BASE_URL.to_owned(),
            ProviderTypeConfig::Neuralwatt => NEURALWATT_DEFAULT_BASE_URL.to_owned(),
            ProviderTypeConfig::Openrouter => OPENROUTER_DEFAULT_BASE_URL.to_owned(),
            // A Codex profile has no address of its own: requests always go to the fixed endpoint.
            ProviderTypeConfig::OpenAiCodex => String::new(),
            _ => "https://api.anthropic.com".to_owned(),
        });
        Ok(Self {
            provider_type: value.provider_type,
            api_protocol,
            base_url,
            credential,
            models,
            excluded_models: value.excluded_models,
            default_model,
            edit_tool: value.edit_tool,
            show_quota: value.show_quota,
            backend: value.backend,
            sdk_live: value.sdk_live,
            sdk_fallback: value.sdk_fallback,
            max_concurrent_requests: value.max_concurrent_requests,
            stop_at_quota_used_percent: value.stop_at_quota_used_percent,
            stop_below_balance_usd: value.stop_below_balance_usd,
            management_credential: value.management_credential,
            supports_fast: value.supports_fast,
        })
    }
}

impl<'de> Deserialize<'de> for ProviderProfileConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        ProviderProfileConfig::try_from(ProviderProfileDe::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}

// 公開フィールドに加えて sugar 形式の type エイリアスと api_key_env を
// optional property として schema に載せる (deny_unknown_fields 対応のため
// additionalProperties は false のまま)。
fn add_sugar_properties(schema: &mut schemars::Schema) {
    let object = schema.ensure_object();
    let properties = object
        .entry("properties")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let Some(properties) = properties.as_object_mut() else {
        return;
    };
    properties.insert(
        "type".to_string(),
        serde_json::json!({
            "description": "Alias of `provider_type`.",
            "$ref": "#/$defs/ProviderTypeConfig"
        }),
    );
    properties.insert(
        "api_key_env".to_string(),
        serde_json::json!({
            "description": "Sugar for `credential = { type = \"env\", var = \"...\" }`. It cannot be combined with `credential`.",
            "type": "string",
            "minLength": 1
        }),
    );
}

/// Native Cursor defaults; authenticated discovery can supply additional models.
pub const CURSOR_DEFAULT_BASE_URL: &str = "https://api2.cursor.sh";
pub const CURSOR_DEFAULT_MODEL: &str = "default";
pub const CURSOR_DEFAULT_MODELS: &[&str] = &[CURSOR_DEFAULT_MODEL];
pub const CLAUDE_DEFAULT_BASE_URL: &str = "https://api.anthropic.com/v1";
pub const CLAUDE_DEFAULT_MODEL: &str = "claude-sonnet-5-5";
pub const CLAUDE_DEFAULT_MODELS: &[&str] =
    &["claude-sonnet-5-5", "claude-opus-5-5", "claude-haiku-4-5"];

#[cfg(test)]
mod tests {
    use super::*;

    // Given: Kimi サブスクリプションのプロバイダ種別 / When: models.dev 候補を取得する
    // Then: global を先に、cn を次に返す
    #[test]
    fn kimi_subscription_maps_to_models_dev_provider_candidates() {
        let candidates = ProviderTypeConfig::KimiSubscription.models_dev_provider_candidates();

        assert_eq!(candidates, ["kimi-code-plan-global", "kimi-code-plan-cn"]);
    }

    #[test]
    fn hosted_gateways_prefer_their_own_models_dev_slug() {
        assert_eq!(
            ProviderTypeConfig::OpenCodeGo.models_dev_provider_candidates(),
            ["opencode-go"]
        );
        assert_eq!(
            ProviderTypeConfig::Neuralwatt.models_dev_provider_candidates(),
            ["neuralwatt"]
        );
    }

    #[test]
    fn openai_provider_types_use_openai_catalog_metadata() {
        for provider_type in [ProviderTypeConfig::OpenAi, ProviderTypeConfig::OpenAiCodex] {
            assert_eq!(provider_type.models_dev_provider_candidates(), ["openai"]);
        }
    }

    #[test]
    fn anthropic_provider_types_use_anthropic_catalog_metadata() {
        for provider_type in [
            ProviderTypeConfig::Anthropic,
            ProviderTypeConfig::AnthropicSubscription,
        ] {
            assert_eq!(
                provider_type.models_dev_provider_candidates(),
                ["anthropic"]
            );
        }
    }

    // Given: 既知の対応がないプロバイダ種別 / When: models.dev 候補を取得する
    // Then: 既知の候補がなく空スライスを返す
    #[test]
    fn other_provider_types_have_no_models_dev_candidates() {
        let provider_types = [
            ProviderTypeConfig::GithubCopilot,
            ProviderTypeConfig::Openrouter,
            ProviderTypeConfig::OpenAiCompatible,
        ];

        for provider_type in provider_types {
            assert_eq!(
                provider_type.models_dev_provider_candidates(),
                &[] as &[&str],
                "unexpected models.dev candidate for {provider_type:?}"
            );
        }
    }

    #[test]
    fn models_legacy_string_list_parses_as_enabled_entries() {
        let profile: ProviderProfileConfig =
            toml::from_str(r#"models = [" a ", "b"]"#).expect("legacy models parse");
        assert_eq!(
            serde_json::to_value(&profile).expect("profile serializes")["models"],
            serde_json::json!([{"id": "a", "enabled": true}, {"id": "b", "enabled": true}])
        );
    }

    #[test]
    fn models_table_form_parses_enabled_flag() {
        let profile: ProviderProfileConfig =
            toml::from_str(r#"models = ["a", { id = "b", enabled = false }]"#)
                .expect("mixed models parse");
        assert_eq!(
            serde_json::to_value(&profile).expect("profile serializes")["models"],
            serde_json::json!([{"id": "a", "enabled": true}, {"id": "b", "enabled": false}])
        );
    }

    #[test]
    fn models_table_unknown_key_rejected() {
        let error =
            toml::from_str::<ProviderProfileConfig>(r#"models = [{ id = "a", enabld = false }]"#)
                .expect_err("unknown model key is rejected")
                .to_string();
        assert!(error.contains("enabld"), "{error}");
        assert!(error.contains("models"), "{error}");
        assert!(!error.contains("did not match any variant of untagged enum"));
    }

    #[test]
    fn models_empty_string_rejected() {
        for id in ["", "   ", "\t"] {
            let doc = format!("models = [{}]", serde_json::json!(id));
            assert!(toml::from_str::<ProviderProfileConfig>(&doc).is_err());
        }
    }

    #[test]
    fn models_table_defaults_enabled_true() {
        let profile: ProviderProfileConfig =
            toml::from_str(r#"models = [{ id = "a" }]"#).expect("model table parses");
        assert_eq!(
            serde_json::to_value(&profile).expect("profile serializes")["models"],
            serde_json::json!([{"id": "a", "enabled": true}])
        );
    }

    #[test]
    fn provider_profile_roundtrip_preserves_disabled_flag() {
        let profile: ProviderProfileConfig =
            toml::from_str(r#"models = ["a", { id = "b", enabled = false }]"#)
                .expect("mixed models parse");
        let toml = toml::to_string(&profile).expect("profile serializes to TOML");
        let json = serde_json::to_string(&profile).expect("profile serializes to JSON");
        assert_eq!(
            toml::from_str::<ProviderProfileConfig>(&toml).expect("TOML roundtrip"),
            profile
        );
        assert_eq!(
            serde_json::from_str::<ProviderProfileConfig>(&json).expect("JSON roundtrip"),
            profile
        );
        assert_eq!(
            serde_json::to_value(&profile).expect("profile serializes")["models"][1]["enabled"],
            false
        );
    }

    #[test]
    fn enabled_model_ids_filters_disabled() {
        let profile: ProviderProfileConfig =
            toml::from_str(r#"models = ["a", { id = "b", enabled = false }, "c"]"#)
                .expect("mixed models parse");
        assert_eq!(profile.enabled_model_ids(), ["a", "c"]);
        assert_eq!(profile.model_ids().collect::<Vec<_>>(), ["a", "b", "c"]);
    }

    #[test]
    fn model_entry_accepts_string() {
        let schema = schemars::schema_for!(ProviderProfileConfig);
        let json = serde_json::to_value(schema).expect("schema serializes");
        let entry = &json["$defs"]["ModelEntryConfig"];
        let branches = entry["anyOf"].as_array().expect("model entry has anyOf");
        assert_eq!(branches.len(), 2);
        assert!(branches.iter().any(|branch| branch["type"] == "string"));
        let object = branches
            .iter()
            .find(|branch| branch["type"] == "object")
            .expect("model entry accepts object");
        assert_eq!(object["additionalProperties"], false);
        assert_eq!(object["required"], serde_json::json!(["id"]));
        assert_eq!(object["properties"]["enabled"]["default"], true);
        let standalone = serde_json::to_value(schemars::schema_for!(ModelEntryConfig))
            .expect("standalone entry schema serializes");
        let validator = jsonschema::validator_for(&standalone).expect("entry schema compiles");
        for value in [
            serde_json::json!("a"),
            serde_json::json!({"id": "b", "enabled": false}),
            serde_json::json!({"id": "c"}),
            serde_json::json!({"id": "d", "metadata_source": "models-dev", "metadata_ref": "deepseek/d", "preset": "deepseek-v4", "context_window": 128000}),
            serde_json::json!({"id": "e", "edit_tool": "apply-patch"}),
            serde_json::json!({"id": "f", "edit_tool": "edit"}),
        ] {
            assert!(validator.is_valid(&value), "{value}");
        }
        assert!(!validator.is_valid(&serde_json::json!({"id": "a", "enabld": false})));
        assert!(!validator.is_valid(&serde_json::json!({"id": "a", "edit_tool": "patch"})));
    }

    // Given: keyring 参照と env 参照の 2 変異 / When: TOML に直列化して読み戻す
    // Then: type タグを保ったまま往復する
    #[test]
    fn credential_ref_keyring_and_env_roundtrip() {
        let keyring = CredentialRefConfig::Keyring {
            service: "evorch".to_string(),
            account: "anthropic-main".to_string(),
        };
        let keyring_toml = toml::to_string(&keyring).expect("keyring 参照を直列化できる");
        assert!(
            keyring_toml.contains("type = \"keyring\""),
            "type タグが keyring である: {keyring_toml}"
        );
        let keyring_parsed: CredentialRefConfig =
            toml::from_str(&keyring_toml).expect("keyring 参照を解析できる");
        assert_eq!(keyring_parsed, keyring);

        let env = CredentialRefConfig::Env {
            var: "OPENROUTER_API_KEY".to_string(),
        };
        let env_toml = toml::to_string(&env).expect("env 参照を直列化できる");
        assert!(
            env_toml.contains("type = \"env\""),
            "type タグが env である: {env_toml}"
        );
        let env_parsed: CredentialRefConfig =
            toml::from_str(&env_toml).expect("env 参照を解析できる");
        assert_eq!(env_parsed, env);
    }

    // Given: keyring 参照に不明な value フィールドを含む TOML / When: CredentialRefConfig にパースする
    // Then: エラーとして拒否される
    #[test]
    fn credential_keyring_extra_field_rejected() {
        let doc = "type = \"keyring\"\nservice = \"evorch\"\naccount = \"a\"\nvalue = \"x\"";

        let result = toml::from_str::<CredentialRefConfig>(doc);

        assert!(
            result.is_err(),
            "keyring の不明なフィールドは拒否される: {result:?}"
        );
    }

    // Given: env 参照に不明な api_key フィールドを含む TOML / When: CredentialRefConfig にパースする
    // Then: エラーとして拒否される
    #[test]
    fn credential_env_extra_field_rejected() {
        let doc = "type = \"env\"\nvar = \"V\"\napi_key = \"x\"";

        let result = toml::from_str::<CredentialRefConfig>(doc);

        assert!(
            result.is_err(),
            "env の不明なフィールドは拒否される: {result:?}"
        );
    }

    // Given: 不明なフィールドを含む完全なプロバイダプロファイル TOML / When: パースする
    // Then: エラーとして拒否される
    #[test]
    fn provider_profile_unknown_field_rejected() {
        let doc = r#"
provider_type = "anthropic"
api_protocol = "anthropic-messages"
base_url = "https://api.anthropic.com"
credential = { type = "env", var = "ANTHROPIC_API_KEY" }
models = ["claude-sonnet-4-5"]
default_model = "claude-sonnet-4-5"
unknown_extra = true
"#;

        let result = toml::from_str::<ProviderProfileConfig>(doc);

        assert!(
            result.is_err(),
            "プロファイルの不明なフィールドは拒否される: {result:?}"
        );
    }

    // Given: Codex Responses を指定するプロバイダプロファイル / When: TOML と JSON を往復する
    // Then: api_protocol の識別子と variant が保持される
    #[test]
    fn provider_profile_codex_responses_protocol_roundtrip() {
        let toml = r#"
provider_type = "openai-codex"
api_protocol = "openai-codex-responses"
base_url = "https://chatgpt.com/backend-api/codex"
credential = { type = "env", var = "CODEX_API_KEY" }
models = ["gpt-5.3-codex"]
default_model = "gpt-5.3-codex"
"#;

        let toml_profile: ProviderProfileConfig =
            toml::from_str(toml).expect("Codex Responses の TOML を解析できる");
        assert_eq!(
            toml_profile.api_protocol,
            ApiProtocolConfig::OpenAiCodexResponses
        );
        assert!(
            toml::to_string(&toml_profile)
                .expect("Codex Responses の TOML を直列化できる")
                .contains("api_protocol = \"openai-codex-responses\"")
        );

        let json = r#"{
            "provider_type": "openai-codex",
            "api_protocol": "openai-codex-responses",
            "base_url": "https://chatgpt.com/backend-api/codex",
            "credential": { "type": "env", "var": "CODEX_API_KEY" },
            "models": ["gpt-5.3-codex"],
            "default_model": "gpt-5.3-codex"
        }"#;

        let json_profile: ProviderProfileConfig =
            serde_json::from_str(json).expect("Codex Responses の JSON を解析できる");
        assert_eq!(
            json_profile.api_protocol,
            ApiProtocolConfig::OpenAiCodexResponses
        );
        assert_eq!(
            serde_json::to_value(&json_profile).expect("Codex Responses の JSON を直列化できる")["api_protocol"],
            "openai-codex-responses"
        );
    }

    // Given: openai-compatible の sugar 形式 (type エイリアス + api_key_env) / When: TOML をパースする
    // Then: type エイリアスが解決され、api_key_env が env credential へ正規化され、
    //       api_protocol は openai-completions へ自動既定化される
    #[test]
    fn provider_profile_openai_compatible_sugar_parses() {
        let doc = r#"
type = "openai-compatible"
base_url = "http://127.0.0.1:8080/v1"
api_key_env = "LOCAL_API_KEY"
models = ["local-model"]
default_model = "local-model"
"#;

        let profile: ProviderProfileConfig =
            toml::from_str(doc).expect("openai-compatible の sugar 形式を解析できる");

        assert_eq!(profile.provider_type, ProviderTypeConfig::OpenAiCompatible);
        assert_eq!(
            profile.credential,
            CredentialRefConfig::Env {
                var: "LOCAL_API_KEY".to_string()
            }
        );
        assert_eq!(profile.api_protocol, ApiProtocolConfig::OpenAiCompletions);
        assert_eq!(profile.base_url, "http://127.0.0.1:8080/v1");
        assert_eq!(profile.models, ["local-model"]);
        assert_eq!(profile.default_model, "local-model");
    }

    // Given: 正式キー provider_type = "openai-compatible" で api_protocol 省略 / When: パースする
    // Then: openai-completions へ自動既定化される (type は provider_type のエイリアスのため)
    #[test]
    fn provider_profile_openai_compatible_canonical_key_auto_protocol_default() {
        let doc = r#"
provider_type = "openai-compatible"
base_url = "http://127.0.0.1:8080/v1"
api_key_env = "LOCAL_API_KEY"
models = ["local-model"]
default_model = "local-model"
"#;

        let profile: ProviderProfileConfig =
            toml::from_str(doc).expect("正式キーの openai-compatible を解析できる");

        assert_eq!(profile.api_protocol, ApiProtocolConfig::OpenAiCompletions);
    }

    // Given: openai-compatible と openrouter 以外で api_protocol 省略 / When: パースする
    // Then: 従来どおり anthropic-messages が既定になる
    #[test]
    fn provider_profile_non_compatible_keeps_default_protocol() {
        let doc = r#"
provider_type = "anthropic"
base_url = "https://api.anthropic.com"
api_key_env = "ANTHROPIC_API_KEY"
models = ["model-a"]
default_model = "model-a"
"#;

        let profile: ProviderProfileConfig =
            toml::from_str(doc).expect("anthropic の sugar 形式を解析できる");

        assert_eq!(profile.api_protocol, ApiProtocolConfig::AnthropicMessages);
        assert_eq!(
            profile.credential,
            CredentialRefConfig::Env {
                var: "ANTHROPIC_API_KEY".to_string()
            }
        );
    }

    // Given: 最小構成の openrouter / When: パースする
    // Then: Chat Completions・公式の v1 ルート・OPENROUTER_API_KEY・Auto Router が既定になる
    #[test]
    fn provider_profile_openrouter_defaults() {
        let profile: ProviderProfileConfig =
            toml::from_str(r#"type = "openrouter""#).expect("最小構成を解析できる");

        assert_eq!(profile.api_protocol, ApiProtocolConfig::OpenAiCompletions);
        assert_eq!(profile.base_url, OPENROUTER_DEFAULT_BASE_URL);
        assert_eq!(
            profile.credential,
            CredentialRefConfig::Env {
                var: OPENROUTER_API_KEY_ENV.to_owned()
            }
        );
        assert_eq!(profile.default_model, OPENROUTER_DEFAULT_MODEL);
        assert_eq!(profile.enabled_model_ids(), [OPENROUTER_DEFAULT_MODEL]);
        assert_eq!(profile.management_credential, None);
        assert!(profile.quota_supported() && profile.show_quota_enabled());
    }

    // Given: an openai-compatible profile with `supports_fast` omitted, or true / When: parsed and serialized
    // Then: omitted is false and writes no key; true reads back
    #[test]
    fn supports_fast_is_off_unless_written() {
        let omitted: ProviderProfileConfig =
            toml::from_str(r#"type = "openai-compatible""#).expect("最小構成を解析できる");
        assert!(!omitted.supports_fast);
        let written = toml::to_string(&omitted).expect("直列化できる");
        assert!(!written.contains("supports_fast"), "{written}");

        let on: ProviderProfileConfig =
            toml::from_str("type = \"openai-compatible\"\nsupports_fast = true\n")
                .expect("true を解析できる");
        assert!(on.supports_fast);
        let written = toml::to_string(&on).expect("直列化できる");
        let again: ProviderProfileConfig = toml::from_str(&written).expect("読み戻せる");
        assert!(again.supports_fast, "{written}");
    }

    // Given: management_credential の指定 / When: パースする
    // Then: openrouter だけが受け付け、他の種別は理由つきで拒否し、保存し直しでも保たれる
    #[test]
    fn management_credential_is_for_openrouter_only() {
        let doc = "type = \"openrouter\"\nmanagement_credential = { type = \"env\", var = \"OR_MANAGEMENT_REF\" }\n";
        let profile: ProviderProfileConfig = toml::from_str(doc).expect("openrouter で解析できる");
        let reference = CredentialRefConfig::Env {
            var: "OR_MANAGEMENT_REF".to_owned(),
        };
        assert_eq!(profile.management_credential.as_ref(), Some(&reference));
        let again: ProviderProfileConfig =
            toml::from_str(&toml::to_string(&profile).unwrap()).unwrap();
        assert_eq!(again, profile);
        // The key is also what the management reference does not replace.
        assert_eq!(
            profile.credential,
            CredentialRefConfig::Env {
                var: OPENROUTER_API_KEY_ENV.to_owned()
            }
        );
        for kind in ["anthropic", "openai", "neuralwatt", "openai-compatible"] {
            let doc = format!(
                "type = \"{kind}\"\nmanagement_credential = {{ type = \"env\", var = \"OR_MANAGEMENT_REF\" }}\n"
            );
            let error = toml::from_str::<ProviderProfileConfig>(&doc)
                .expect_err(kind)
                .to_string();
            assert!(error.contains("management_credential"), "{kind}: {error}");
            assert!(error.contains("openrouter"), "{kind}: {error}");
        }
    }

    // Given: a provider whose own credential names a keychain account of the Management keys
    // When: it is parsed
    // Then: it is refused, so no provider sends that key anywhere but the balance read
    #[test]
    fn a_provider_credential_cannot_name_a_management_key_account() {
        let account = format!("{MANAGEMENT_ACCOUNT_PREFIX}00000000000000000000000000000001");
        let doc = format!(
            "type = \"openai-compatible\"\nbase_url = \"https://x.test/v1\"\ncredential = {{ type = \"keyring\", service = \"evorch\", account = \"{account}\" }}\nmodels = [\"m\"]\ndefault_model = \"m\"\n"
        );
        let error = toml::from_str::<ProviderProfileConfig>(&doc)
            .expect_err("refused")
            .to_string();
        assert!(error.contains("Management keys"), "{error}");
        let ordinary = doc.replace(MANAGEMENT_ACCOUNT_PREFIX, "evorch-");
        assert!(toml::from_str::<ProviderProfileConfig>(&ordinary).is_ok());
    }

    // Given: openai-compatible で明示的な api_protocol / When: パースする
    // Then: 自動既定化より明示指定が優先される
    #[test]
    fn provider_profile_explicit_api_protocol_wins_over_sugar_default() {
        let doc = r#"
type = "openai-compatible"
api_protocol = "openai-responses"
base_url = "http://127.0.0.1:8080/v1"
api_key_env = "LOCAL_API_KEY"
models = ["local-model"]
default_model = "local-model"
"#;

        let profile: ProviderProfileConfig =
            toml::from_str(doc).expect("明示 protocol 付き sugar 形式を解析できる");

        assert_eq!(profile.api_protocol, ApiProtocolConfig::OpenAiResponses);
    }

    // Given: openai の sugar 形式 (type + api_key_env) で他フィールド省略 / When: パースする
    // Then: Responses protocol・公式 base URL・OpenAI 既定モデルが補完され、
    //       api_key_env が env credential へ正規化される
    #[test]
    fn provider_profile_openai_sugar_applies_responses_defaults() {
        let doc = r#"
type = "openai"
api_key_env = "OPENAI_API_KEY"
"#;

        let profile: ProviderProfileConfig =
            toml::from_str(doc).expect("openai の sugar 形式を解析できる");

        assert_eq!(profile.provider_type, ProviderTypeConfig::OpenAi);
        assert_eq!(profile.api_protocol, ApiProtocolConfig::OpenAiResponses);
        assert_eq!(profile.base_url, "https://api.openai.com/v1");
        assert_eq!(profile.base_url, OPENAI_DEFAULT_BASE_URL);
        assert_eq!(
            profile.credential,
            CredentialRefConfig::Env {
                var: "OPENAI_API_KEY".to_string()
            }
        );
        assert_eq!(
            profile.models,
            OPENAI_DEFAULT_MODELS
                .iter()
                .copied()
                .map(ModelEntryConfig::enabled)
                .collect::<Vec<_>>()
        );
        assert_eq!(profile.default_model, OPENAI_DEFAULT_MODEL);
    }

    // Given: openai で credential と api_key_env を両方省略 / When: パースする
    // Then: OPENAI_API_KEY 環境変数参照が既定になる (ANTHROPIC_API_KEY ではない)
    #[test]
    fn provider_profile_openai_without_credential_defaults_to_openai_api_key_env() {
        let profile: ProviderProfileConfig =
            toml::from_str("type = \"openai\"").expect("openai の最小構成を解析できる");

        assert_eq!(
            profile.credential,
            CredentialRefConfig::Env {
                var: "OPENAI_API_KEY".to_string()
            }
        );
    }

    // Given: OpenCode Go / Neuralwatt で credential と api_key_env を両方省略 / When: パースする
    // Then: 専用の環境変数・接続先・protocol・初期モデルが補完され、他社 (ANTHROPIC_API_KEY) の値を継承しない
    #[test]
    fn hosted_gateway_minimal_profiles_use_their_own_defaults() {
        for (kind, name, env, base_url, model) in [
            (
                ProviderTypeConfig::OpenCodeGo,
                "opencode-go",
                "OPENCODE_API_KEY",
                "https://opencode.ai/inference/go",
                "kimi-k3",
            ),
            (
                ProviderTypeConfig::Neuralwatt,
                "neuralwatt",
                "NEURALWATT_API_KEY",
                "https://api.neuralwatt.com/v1",
                "nw-small",
            ),
        ] {
            assert_eq!(kind.as_str(), name);
            let profile: ProviderProfileConfig =
                toml::from_str(&format!("type = \"{name}\"")).expect("最小構成を解析できる");

            assert_eq!(profile.provider_type, kind);
            assert_eq!(
                profile.credential,
                CredentialRefConfig::Env { var: env.into() }
            );
            assert_eq!(profile.api_protocol, ApiProtocolConfig::OpenAiCompletions);
            assert_eq!(profile.base_url, base_url);
            assert_eq!(profile.models, [model]);
            assert_eq!(profile.default_model, model);
            assert!(profile.quota_supported());
            assert!(profile.show_quota_enabled());
            assert_eq!(
                serde_json::to_value(kind).expect("serializes"),
                serde_json::json!(name)
            );
        }
    }

    // Given: 明示した credential / api_key_env / base_url / show_quota / When: パースする
    // Then: 種別既定より明示指定が優先され、show_quota=false は取得も表示も止める
    #[test]
    fn hosted_gateway_explicit_fields_win_over_defaults() {
        let profile: ProviderProfileConfig = toml::from_str(
            r#"
type = "neuralwatt"
credential = { type = "keyring", service = "evorch", account = "nw-main" }
base_url = "https://proxy.example.test/v1"
show_quota = false
"#,
        )
        .expect("解析できる");
        assert_eq!(
            profile.credential,
            CredentialRefConfig::Keyring {
                service: "evorch".into(),
                account: "nw-main".into()
            }
        );
        assert_eq!(profile.base_url, "https://proxy.example.test/v1");
        assert!(!profile.show_quota_enabled());

        let profile: ProviderProfileConfig =
            toml::from_str("type = \"opencode-go\"\napi_key_env = \"MY_GO_KEY\"")
                .expect("解析できる");
        assert_eq!(
            profile.credential,
            CredentialRefConfig::Env {
                var: "MY_GO_KEY".into()
            }
        );
    }

    // Given: openai で api_protocol・base_url・credential・models を明示 / When: パースする
    // Then: 種別既定より明示指定が優先される
    #[test]
    fn provider_profile_openai_explicit_fields_win_over_defaults() {
        let doc = r#"
type = "openai"
api_protocol = "openai-completions"
base_url = "https://proxy.example.test/v1"
credential = { type = "keyring", service = "evorch", account = "openai-main" }
models = ["custom-model"]
default_model = "custom-model"
"#;

        let profile: ProviderProfileConfig =
            toml::from_str(doc).expect("明示指定付き openai を解析できる");

        assert_eq!(profile.api_protocol, ApiProtocolConfig::OpenAiCompletions);
        assert_eq!(profile.base_url, "https://proxy.example.test/v1");
        assert_eq!(
            profile.credential,
            CredentialRefConfig::Keyring {
                service: "evorch".to_string(),
                account: "openai-main".to_string()
            }
        );
        assert_eq!(profile.models, ["custom-model"]);
        assert_eq!(profile.default_model, "custom-model");
    }

    // Given: openai・opencode-go・neuralwatt・openrouter 以外の種別で credential 省略 / When: パースする
    // Then: 従来どおり ANTHROPIC_API_KEY 環境変数参照が既定のまま
    #[test]
    fn provider_profile_non_openai_keeps_default_credential() {
        for provider_type in ["anthropic", "openai-compatible"] {
            let doc = format!("type = \"{provider_type}\"");

            let profile: ProviderProfileConfig =
                toml::from_str(&doc).expect("最小構成を解析できる");

            assert_eq!(
                profile.credential,
                CredentialRefConfig::default(),
                "{provider_type} の既定 credential は変わらない"
            );
        }
    }

    // Given: api_key_env と credential の併用 / When: パースする
    // Then: エラーとして拒否される
    #[test]
    fn provider_profile_api_key_env_and_credential_mutually_exclusive() {
        let doc = r#"
type = "openai-compatible"
base_url = "http://127.0.0.1:8080/v1"
api_key_env = "LOCAL_API_KEY"
credential = { type = "env", var = "OTHER_KEY" }
models = ["local-model"]
default_model = "local-model"
"#;

        let result = toml::from_str::<ProviderProfileConfig>(doc);

        let err = result.expect_err("api_key_env と credential の併用は拒否される");
        assert!(
            err.to_string().contains("mutually exclusive"),
            "併用エラーであることを示す: {err}"
        );
    }

    // Given: 空文字列または空白のみの api_key_env / When: パースする
    // Then: エラーとして拒否される
    #[test]
    fn provider_profile_api_key_env_empty_rejected() {
        for var in ["", "   "] {
            let doc = format!(
                r#"
type = "openai-compatible"
base_url = "http://127.0.0.1:8080/v1"
api_key_env = "{var}"
models = ["local-model"]
default_model = "local-model"
"#
            );

            let result = toml::from_str::<ProviderProfileConfig>(&doc);

            assert!(
                result.is_err(),
                "空の api_key_env ({var:?}) は拒否される: {result:?}"
            );
        }
    }

    // Given: sugar 形式でパースしたプロファイル / When: TOML へ直列化する
    // Then: 正規形 (provider_type / credential) のみが出力され、sugar は現れず、
    //       正規形として再パースできる
    #[test]
    fn provider_profile_sugar_serializes_to_canonical_form() {
        let doc = r#"
type = "openai-compatible"
base_url = "http://127.0.0.1:8080/v1"
api_key_env = "LOCAL_API_KEY"
models = ["local-model"]
default_model = "local-model"
"#;
        let profile: ProviderProfileConfig = toml::from_str(doc).expect("sugar 形式を解析できる");

        let serialized = toml::to_string(&profile).expect("正規形へ直列化できる");
        assert!(
            serialized.contains("provider_type = \"openai-compatible\""),
            "provider_type を出力する: {serialized}"
        );
        assert!(
            serialized.contains("type = \"env\""),
            "credential の type タグを出力する: {serialized}"
        );
        assert!(
            !serialized.contains("api_key_env"),
            "sugar を出力しない: {serialized}"
        );

        let reparsed: ProviderProfileConfig =
            toml::from_str(&serialized).expect("正規形として再パースできる");
        assert_eq!(reparsed, profile);
    }

    // Given: sugar 形式に未知キーを混在させる / When: パースする
    // Then: 未知キーは deny_unknown_fields により拒否される
    #[test]
    fn provider_profile_unknown_field_rejected_alongside_sugar() {
        let doc = r#"
type = "openai-compatible"
api_key_env = "LOCAL_API_KEY"
base_url = "http://127.0.0.1:8080/v1"
models = ["local-model"]
default_model = "local-model"
typo_field = true
"#;

        let result = toml::from_str::<ProviderProfileConfig>(doc);

        assert!(
            result.is_err(),
            "sugar 形式でも未知フィールドは拒否される: {result:?}"
        );
    }

    // Given: 不正な type エイリアス値 / When: パースする
    // Then: ProviderTypeConfig の variant でないため拒否される
    #[test]
    fn provider_profile_invalid_type_alias_rejected() {
        let result = toml::from_str::<ProviderProfileConfig>(
            "type = \"not-a-provider\"\nbase_url = \"https://x\"\n",
        );

        assert!(result.is_err(), "不正な type 値は拒否される: {result:?}");
    }

    // Given: ProviderProfileConfig の生成 JSON Schema / When: properties を確認する
    // Then: sugar 形式の type エイリアスと api_key_env が optional property として含まれる
    #[test]
    fn provider_profile_schema_includes_sugar_properties() {
        let schema = schemars::schema_for!(ProviderProfileConfig);
        let json = serde_json::to_value(&schema).expect("schema を JSON 化できる");

        let properties = json["properties"]
            .as_object()
            .expect("schema は object properties を持つ");
        assert!(
            properties.contains_key("type"),
            "type エイリアスを schema に含める"
        );
        assert!(
            properties.contains_key("api_key_env"),
            "api_key_env を schema に含める"
        );
        assert!(
            !json["required"]
                .as_array()
                .map(|required| required
                    .iter()
                    .any(|name| name == "type" || name == "api_key_env"))
                .unwrap_or(false),
            "sugar property は必須にしない"
        );
    }

    // Given: kind を省略した要素・明示した要素・文字列だけの要素 / When: 読み込む
    // Then: 省略と文字列は None のまま、明示は値を保ち、直列化は明示した kind だけを書く
    #[test]
    fn model_entry_kind_is_optional_and_roundtrips() {
        let profile: ProviderProfileConfig = toml::from_str(
            r#"models = ["gpt-5", { id = "gpt-image-1" }, { id = "custom-draw", kind = "image_generation" }, { id = "gpt-image-preview", kind = "chat" }]"#,
        )
        .expect("models with optional kind parse");

        let kinds: Vec<_> = profile.models.iter().map(|entry| entry.kind).collect();
        assert_eq!(
            kinds,
            [
                None,
                None,
                Some(ModelKind::ImageGeneration),
                Some(ModelKind::Chat)
            ]
        );
        assert_eq!(
            serde_json::to_value(&profile).expect("profile serializes")["models"],
            serde_json::json!([
                {"id": "gpt-5", "enabled": true},
                {"id": "gpt-image-1", "enabled": true},
                {"id": "custom-draw", "enabled": true, "kind": "image_generation"},
                {"id": "gpt-image-preview", "enabled": true, "kind": "chat"},
            ])
        );
        let toml = toml::to_string(&profile).expect("profile serializes to TOML");
        assert_eq!(
            toml::from_str::<ProviderProfileConfig>(&toml).expect("TOML roundtrip"),
            profile
        );
        assert!(
            toml::from_str::<ProviderProfileConfig>(r#"models = [{ id = "a", kind = "video" }]"#)
                .is_err(),
            "unknown kinds are rejected"
        );
    }

    // Given: 画像生成の接頭辞を持つ ID と境界の例 / When: 種別を推定する
    // Then: 接頭辞 (大文字小文字を区別しない) で始まる ID だけが image_generation になる
    #[test]
    fn model_kind_is_inferred_from_fixed_prefixes() {
        for (id, kind) in [
            ("gpt-image-1", ModelKind::ImageGeneration),
            ("gpt-image-1-mini", ModelKind::ImageGeneration),
            ("gpt-image-2.5-preview", ModelKind::ImageGeneration),
            ("GPT-Image-2", ModelKind::ImageGeneration),
            ("chatgpt-image-latest", ModelKind::ImageGeneration),
            ("dall-e-3", ModelKind::ImageGeneration),
            ("DALL-E-2", ModelKind::ImageGeneration),
            (" gpt-image-1 ", ModelKind::ImageGeneration),
            ("gpt-image", ModelKind::Chat),
            ("gpt-4o-image", ModelKind::Chat),
            ("gpt-5-image-mini", ModelKind::Chat),
            ("openai/gpt-image-1", ModelKind::Chat),
            ("chatgpt-4o-latest", ModelKind::Chat),
            ("dall-e", ModelKind::Chat),
            ("gpt-6-astra", ModelKind::Chat),
            ("", ModelKind::Chat),
            ("画像", ModelKind::Chat),
        ] {
            assert_eq!(ModelKind::infer(id), kind, "{id:?}");
        }
    }

    // Given: 明示の kind と推定が食い違うエントリ / When: 実効の種別を求める
    // Then: 明示の kind が推定より優先し、プロファイルは登録のない ID を推定で判定する
    #[test]
    fn explicit_kind_wins_and_profiles_fall_back_to_inference() {
        let profile: ProviderProfileConfig = toml::from_str(
            r#"
models = ["gpt-5", { id = "gpt-image-1", enabled = false, kind = "chat" }, { id = "house-painter", kind = "image_generation" }]
default_model = "gpt-5"
"#,
        )
        .expect("profile parses");

        assert_eq!(profile.model_kind("gpt-5"), ModelKind::Chat);
        assert_eq!(profile.model_kind("gpt-image-1"), ModelKind::Chat);
        assert_eq!(
            profile.model_kind("house-painter"),
            ModelKind::ImageGeneration
        );
        assert_eq!(profile.model_kind("dall-e-3"), ModelKind::ImageGeneration);
        assert_eq!(profile.model_kind("unlisted"), ModelKind::Chat);
        assert_eq!(
            ModelEntryConfig::enabled_with_inferred_kind("gpt-image-2").kind,
            Some(ModelKind::ImageGeneration)
        );
        assert_eq!(
            ModelEntryConfig::enabled_with_inferred_kind("gpt-5").kind,
            Some(ModelKind::Chat)
        );
        assert_eq!(ModelEntryConfig::enabled("gpt-image-2").kind, None);
        assert_eq!(
            ModelEntryConfig::enabled("gpt-image-2").effective_kind(),
            ModelKind::ImageGeneration
        );
    }

    #[test]
    fn only_an_anthropic_messages_subscription_has_both_subscription_clients() {
        let provider_types = [
            ProviderTypeConfig::Anthropic,
            ProviderTypeConfig::AnthropicSubscription,
            ProviderTypeConfig::OpenAi,
            ProviderTypeConfig::OpenAiCodex,
            ProviderTypeConfig::GithubCopilot,
            ProviderTypeConfig::Openrouter,
            ProviderTypeConfig::OpenAiCompatible,
            ProviderTypeConfig::KimiSubscription,
            ProviderTypeConfig::Cursor,
            ProviderTypeConfig::OpenCodeGo,
            ProviderTypeConfig::Neuralwatt,
        ];
        let protocols = [
            ApiProtocolConfig::AnthropicMessages,
            ApiProtocolConfig::OpenAiResponses,
            ApiProtocolConfig::OpenAiCompletions,
            ApiProtocolConfig::OpenAiCodexResponses,
            ApiProtocolConfig::CursorAgent,
        ];
        for provider_type in provider_types {
            for api_protocol in protocols {
                let profile = ProviderProfileConfig {
                    provider_type,
                    api_protocol,
                    ..Default::default()
                };
                assert_eq!(
                    profile.has_subscription_clients(),
                    provider_type == ProviderTypeConfig::AnthropicSubscription
                        && api_protocol == ApiProtocolConfig::AnthropicMessages,
                    "{provider_type:?} over {api_protocol:?}"
                );
            }
        }
    }

    #[test]
    fn only_openai_generates_images() {
        for provider_type in [
            ProviderTypeConfig::Anthropic,
            ProviderTypeConfig::AnthropicSubscription,
            ProviderTypeConfig::OpenAi,
            ProviderTypeConfig::OpenAiCodex,
            ProviderTypeConfig::GithubCopilot,
            ProviderTypeConfig::Openrouter,
            ProviderTypeConfig::OpenAiCompatible,
            ProviderTypeConfig::KimiSubscription,
            ProviderTypeConfig::Cursor,
        ] {
            assert_eq!(
                provider_type.supports_image_generation(),
                provider_type == ProviderTypeConfig::OpenAi,
                "{provider_type:?}"
            );
        }
    }
}
