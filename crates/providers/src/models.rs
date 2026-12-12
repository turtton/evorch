//! Model discovery for OpenAI-compatible endpoints.

use crate::http::{build_http_client, map_request_error, map_response_error};
use crate::wire::openai::WireModelList;
use crate::{ProviderAuth, ProviderError};
use serde::{Deserialize, de::DeserializeOwned};

/// Verify authenticated catalog connectivity without issuing a completion.
///
/// # Errors
/// Returns the same transport, HTTP and decoding errors as [`list_models`].
pub async fn verify_connectivity(base_url: &str, auth: &ProviderAuth) -> Result<(), ProviderError> {
    list_models(base_url, auth).await.map(|_| ())
}

/// Fetch model identifiers from `{base_url}/models` using Bearer authentication.
///
/// Catalog requests have a ten-second whole-request timeout.
///
/// # Errors
/// Returns the shared HTTP/transport error or [`ProviderError::InvalidJson`]
/// when the response cannot be decoded as a model list.
pub async fn list_models(
    base_url: &str,
    auth: &ProviderAuth,
) -> Result<Vec<String>, ProviderError> {
    let request = build_http_client(Some(std::time::Duration::from_secs(10)))?
        .get(format!("{}/models", base_url.trim_end_matches('/')))
        .bearer_auth(&auth.api_key);
    let models: WireModelList = fetch_list(request).await?;
    Ok(models.data.into_iter().map(|model| model.id).collect())
}

#[derive(Deserialize)]
struct CodexModelList {
    models: Vec<CodexModel>,
}

/// 新しい能力フィールドは型が想定と違っても catalog 全体を拒否せず、既定値に倒す。
fn lenient<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

fn default_true() -> bool {
    true
}

/// `{"effort": "low", ...}` の preset と、素の文字列の双方から effort 名を取り出す。
#[derive(Deserialize)]
#[serde(untagged)]
enum ReasoningLevelEntry {
    Preset { effort: String },
    Name(String),
}

#[derive(Deserialize)]
struct CodexModel {
    slug: String,
    #[serde(default)]
    context_window: Option<u64>,
    #[serde(default, deserialize_with = "lenient")]
    max_context_window: Option<u64>,
    /// Entries are read one by one: anything that is not an object with a string `id` is
    /// not an advertisement. Kept raw so a missing or malformed list stays distinguishable
    /// from an advertised empty one.
    #[serde(default, deserialize_with = "lenient")]
    service_tiers: Option<serde_json::Value>,
    /// The catalog's display name; any other type is ignored.
    #[serde(default, deserialize_with = "lenient")]
    display_name: Option<String>,
    /// `{"cyber": ["standard", "daybreak_blue", ...]}`, caller-specific. Kept raw: see
    /// [`CodexModelInfo::daybreak_support`].
    #[serde(default, deserialize_with = "lenient")]
    available_access_programs: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "lenient")]
    use_responses_lite: bool,
    #[serde(default, deserialize_with = "lenient")]
    default_reasoning_level: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    supported_reasoning_levels: Vec<ReasoningLevelEntry>,
    #[serde(default = "default_true", deserialize_with = "lenient_true")]
    supports_reasoning_summary_parameter: bool,
    #[serde(default, deserialize_with = "lenient")]
    support_verbosity: bool,
    #[serde(default, deserialize_with = "lenient")]
    default_verbosity: Option<String>,
    /// `"list"` or absent: a model to offer. Any other value hides it from pickers only.
    #[serde(default, deserialize_with = "lenient")]
    visibility: Option<String>,
}

fn lenient_true<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value.as_bool().unwrap_or(true))
}

/// Codex catalog が広告するモデルごとの能力。要求形状の決定に使い、wire 変換は
/// これを参照して Responses Lite・reasoning・verbosity・service tier を切り替える。
/// [`Default`] は能力不明のモデルで、従来の（Lite でない）要求形状になる。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexModelCapabilities {
    /// Responses Lite 形式（additional_tools・tools 省略・並列 tool 無効）を要求するか。
    pub use_responses_lite: bool,
    /// effort 未指定時にモデルが使う既定の reasoning effort。
    pub default_reasoning_level: Option<String>,
    /// モデルが広告する reasoning effort の一覧。
    pub supported_reasoning_levels: Vec<String>,
    /// `reasoning.summary` を受け付けるか。広告が無いモデルは受け付けるとみなす。
    pub supports_reasoning_summary_parameter: bool,
    /// `text.verbosity` を受け付けるか。
    pub support_verbosity: bool,
    /// `support_verbosity` が真のモデルの既定 verbosity。
    pub default_verbosity: Option<String>,
}

impl Default for CodexModelCapabilities {
    fn default() -> Self {
        Self {
            use_responses_lite: false,
            default_reasoning_level: None,
            supported_reasoning_levels: Vec::new(),
            supports_reasoning_summary_parameter: true,
            support_verbosity: false,
            default_verbosity: None,
        }
    }
}

mod codex_catalog_cache;
pub use codex_catalog_cache::{CodexCatalogCache, default_codex_catalog_cache};

/// Codexカタログに広告されたモデルとfast対応情報。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexModelInfo {
    /// APIへ送信する実モデル識別子。
    pub slug: String,
    /// Context window advertised by this Codex backend, when available.
    pub context_window: Option<u64>,
    /// 要求形状を決める能力情報。
    pub capabilities: CodexModelCapabilities,
    /// The catalog's display name, when it gives a usable one.
    pub display_name: Option<String>,
    /// The tier ids of `service_tiers` (`priority`, `ultrafast`, ...).
    pub service_tiers: AdvertisedValues,
    /// The programs of `available_access_programs.cyber` for the calling account.
    pub cyber_programs: AdvertisedValues,
    /// The efforts to show a person: `capabilities.supported_reasoning_levels` without any
    /// entry that holds the credential this catalog was read with (a server that echoes the
    /// bearer back must not carry it into a screen). Requests keep using `capabilities`.
    pub display_reasoning_levels: Vec<String>,
    /// The default effort to show, under the same rule as `display_reasoning_levels`.
    pub display_default_reasoning_level: Option<String>,
    /// Whether pickers and candidate lists offer the model (`visibility` is `list` or absent).
    /// Wire capabilities are read for every model regardless.
    pub listed: bool,
}

/// Wire value of the Codex fast tier (`service_tier`).
pub const SERVICE_TIER_PRIORITY: &str = "priority";
/// Wire value of the Codex ultrafast tier (`service_tier`).
pub const SERVICE_TIER_ULTRAFAST: &str = "ultrafast";

/// Whether the catalog establishes that one value of an attribute can be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogSupport {
    /// The catalog advertises the value.
    Supported,
    /// A list that could be read completely does not hold the value.
    Unsupported,
    /// The catalog is silent, empty where emptiness proves nothing, or unreadable.
    Unknown,
}

/// What one list of a catalog entry advertises. A list that is missing or not a list
/// is [`Self::Unreadable`]; entries that are not readable make it [`Self::Partial`], so
/// that a value found in it still counts but a value absent from it proves nothing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AdvertisedValues {
    #[default]
    Unreadable,
    Partial(Vec<String>),
    Complete(Vec<String>),
}

impl AdvertisedValues {
    /// `entry_id` reads one entry; `None` marks an entry that is not an advertisement. An
    /// empty or blank id is no advertisement either, so it cannot make a list conclusive.
    fn read(
        list: Option<&serde_json::Value>,
        entry_id: impl Fn(&serde_json::Value) -> Option<String>,
    ) -> Self {
        let Some(serde_json::Value::Array(entries)) = list else {
            return Self::Unreadable;
        };
        let values: Vec<String> = entries
            .iter()
            .filter_map(&entry_id)
            .filter(|value| !value.trim().is_empty())
            .collect();
        if values.len() == entries.len() {
            Self::Complete(values)
        } else {
            Self::Partial(values)
        }
    }

    fn contains(&self, value: &str) -> bool {
        match self {
            Self::Unreadable => false,
            Self::Partial(values) | Self::Complete(values) => values.iter().any(|v| v == value),
        }
    }

    /// Support from a list in which an empty answer is a real answer.
    fn support(&self, value: &str) -> CatalogSupport {
        if self.contains(value) {
            CatalogSupport::Supported
        } else if matches!(self, Self::Complete(_)) {
            CatalogSupport::Unsupported
        } else {
            CatalogSupport::Unknown
        }
    }

    /// Whether the list establishes anything by what it lacks: an empty list does not.
    fn is_conclusive(&self) -> bool {
        matches!(self, Self::Complete(values) if !values.is_empty())
    }
}

/// A Daybreak program a request can name (`access_programs.cyber`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaybreakProgram {
    Blue,
    Red,
}

impl DaybreakProgram {
    /// The value in the catalog and on the wire.
    #[must_use]
    pub const fn wire_value(self) -> &'static str {
        match self {
            Self::Blue => "daybreak_blue",
            Self::Red => "daybreak_red",
        }
    }
}

impl CodexModelInfo {
    /// Why the catalog rules out the speed and Daybreak a request names, or `None` when
    /// both can be sent. Only a value the catalog establishes as unsupported refuses;
    /// an unknown one (missing, empty or unreadable list) is sent as asked. Standard speed
    /// and Daybreak Off are no attribute and are never judged.
    #[must_use]
    pub fn attribute_refusal(
        &self,
        tier: Option<event_bus::ServiceTier>,
        program: Option<DaybreakProgram>,
    ) -> Option<String> {
        if let Some(tier) = tier
            && self.service_tier_support(tier.as_str()) == CatalogSupport::Unsupported
        {
            return Some(format!(
                "the model's service_tiers do not list `{}`",
                tier.as_str()
            ));
        }
        if let Some(program) = program
            && self.daybreak_support(program) == CatalogSupport::Unsupported
        {
            return Some(format!(
                "the model's available_access_programs.cyber does not list `{}`",
                program.wire_value()
            ));
        }
        None
    }

    /// Whether this model's `service_tiers` establishes that `tier` can be requested. A list
    /// that was read completely and lacks the tier is [`CatalogSupport::Unsupported`], an empty
    /// one included; `additional_speed_tiers` and the model name are no evidence.
    #[must_use]
    pub fn service_tier_support(&self, tier: &str) -> CatalogSupport {
        self.service_tiers.support(tier)
    }

    /// Whether this model's `available_access_programs.cyber` establishes that `program` can
    /// be requested. Only a complete, nonempty list that lacks it is
    /// [`CatalogSupport::Unsupported`]; a missing, empty or unreadable list is
    /// [`CatalogSupport::Unknown`].
    #[must_use]
    pub fn daybreak_support(&self, program: DaybreakProgram) -> CatalogSupport {
        if self.cyber_programs.contains(program.wire_value()) {
            CatalogSupport::Supported
        } else if self.cyber_programs.is_conclusive() {
            CatalogSupport::Unsupported
        } else {
            CatalogSupport::Unknown
        }
    }
}

/// What the whole catalog says of `program` for the calling account:
/// [`CatalogSupport::Supported`] when any model advertises it, [`CatalogSupport::Unsupported`]
/// when the catalog is not empty and every model has a readable nonempty program list without
/// it, else [`CatalogSupport::Unknown`]. Call it on the complete catalog, before models are
/// hidden or cut.
#[must_use]
pub fn account_daybreak_support(
    models: &[CodexModelInfo],
    program: DaybreakProgram,
) -> CatalogSupport {
    if models
        .iter()
        .any(|model| model.daybreak_support(program) == CatalogSupport::Supported)
    {
        CatalogSupport::Supported
    } else if !models.is_empty()
        && models
            .iter()
            .all(|model| model.daybreak_support(program) == CatalogSupport::Unsupported)
    {
        CatalogSupport::Unsupported
    } else {
        CatalogSupport::Unknown
    }
}

/// OAuth の Bearer トークンで Codex のモデルカタログを取得する。`scope` は結果の cache を分ける
/// 登録の識別子で、送信されない。
///
/// # Errors
/// HTTP・通信エラー、または応答形式が不正な場合の JSON エラーを返す。
pub async fn list_codex_models(
    base_url: &str,
    auth: &ProviderAuth,
    scope: &str,
) -> Result<Vec<CodexModelInfo>, ProviderError> {
    list_codex_models_with_cache(&default_codex_catalog_cache(), base_url, auth, scope).await
}

/// Uses an explicitly scoped cache for isolated compositions.
/// # Errors
/// Returns the same HTTP, transport and format errors as [`list_codex_models`].
pub async fn list_codex_models_with_cache(
    cache: &CodexCatalogCache,
    base_url: &str,
    auth: &ProviderAuth,
    scope: &str,
) -> Result<Vec<CodexModelInfo>, ProviderError> {
    cache.fetch(base_url, auth, scope).await.0
}

async fn fetch_codex_models(
    url: &str,
    auth: &ProviderAuth,
    scope: &str,
) -> Result<Vec<CodexModelInfo>, ProviderError> {
    let request = build_http_client(Some(std::time::Duration::from_secs(10)))?
        .get(url)
        .header("originator", "evorch")
        .header(
            reqwest::header::USER_AGENT,
            concat!("evorch/", env!("CARGO_PKG_VERSION")),
        )
        .header("x-client-request-id", uuid::Uuid::new_v4().to_string())
        .bearer_auth(&auth.api_key);
    let models: CodexModelList = fetch_list(request).await?;
    // Text that reaches a screen must not hold what this request authenticated with.
    let secrets = [auth.api_key.as_str(), scope];
    Ok(models
        .models
        .into_iter()
        .map(|model| codex_model_info(model, &secrets))
        .collect())
}

/// `text` for a screen, unless it holds one of the non-empty `secrets`.
fn display_safe(text: &str, secrets: &[&str]) -> bool {
    !secrets
        .iter()
        .any(|secret| !secret.is_empty() && text.contains(secret))
}

fn codex_model_info(model: CodexModel, secrets: &[&str]) -> CodexModelInfo {
    let service_tiers = AdvertisedValues::read(model.service_tiers.as_ref(), |tier| {
        tier.get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    });
    let cyber_programs = AdvertisedValues::read(
        model
            .available_access_programs
            .as_ref()
            .and_then(|programs| programs.get("cyber")),
        |program| program.as_str().map(str::to_owned),
    );
    let display_reasoning_levels = model
        .supported_reasoning_levels
        .iter()
        .map(|entry| match entry {
            ReasoningLevelEntry::Preset { effort } | ReasoningLevelEntry::Name(effort) => effort,
        })
        .filter(|effort| display_safe(effort, secrets))
        .cloned()
        .collect();
    let display_default_reasoning_level = model
        .default_reasoning_level
        .clone()
        .filter(|level| !level.is_empty() && display_safe(level, secrets));
    let capabilities = CodexModelCapabilities {
        use_responses_lite: model.use_responses_lite,
        default_reasoning_level: model
            .default_reasoning_level
            .filter(|level| !level.is_empty()),
        supported_reasoning_levels: model
            .supported_reasoning_levels
            .into_iter()
            .map(|entry| match entry {
                ReasoningLevelEntry::Preset { effort } | ReasoningLevelEntry::Name(effort) => {
                    effort
                }
            })
            .collect(),
        supports_reasoning_summary_parameter: model.supports_reasoning_summary_parameter,
        support_verbosity: model.support_verbosity,
        default_verbosity: model.default_verbosity.filter(|level| !level.is_empty()),
    };
    CodexModelInfo {
        slug: model.slug,
        context_window: model
            .context_window
            .filter(|window| *window > 0)
            .or(model.max_context_window.filter(|window| *window > 0)),
        capabilities,
        display_name: model
            .display_name
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty() && display_safe(name, secrets)),
        service_tiers,
        cyber_programs,
        display_reasoning_levels,
        display_default_reasoning_level,
        listed: model
            .visibility
            .as_deref()
            .is_none_or(|value| value == "list"),
    }
}

pub(crate) async fn fetch_list<T: DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> Result<T, ProviderError> {
    let mut response = request.send().await.map_err(map_request_error)?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(map_request_error)? {
        if body.len().saturating_add(chunk.len()) > 1024 * 1024 {
            return Err(ProviderError::Request("model catalog exceeds 1 MiB".into()));
        }
        body.extend_from_slice(&chunk);
    }
    if !response.status().is_success() {
        let status = response.status().as_u16();
        if status == 429 {
            return Err(map_response_error(response).await);
        }
        return Err(ProviderError::Http {
            status,
            body: String::from_utf8_lossy(&body).into_owned(),
        });
    }
    serde_json::from_slice(&body).map_err(|error| ProviderError::InvalidJson {
        detail: error.to_string(),
    })
}
