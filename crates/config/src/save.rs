//! プロバイダ設定の安全な書き戻し。

use std::io::{ErrorKind, Write};
use std::path::Path;

use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, value};

use crate::save_context::SaveScope;
use crate::types::provider::{ModelEntryConfig, ModelPricing};
use crate::{CURRENT_VERSION, Config, ConfigError};

/// 秘密値ではなく資格情報の参照先。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderCredentialInput {
    Env { var: String },
    Keyring { service: String, account: String },
}

/// OpenAI 互換プロバイダの保存入力。
pub struct OpenAiCompatibleProviderInput {
    /// 保存先のプロファイル名。
    pub name: String,
    /// 保存するプロバイダ種別。`openai-compatible`・`kimi-subscription`・`opencode-go`・`neuralwatt`・`anthropic` (API キー) のいずれか。
    pub provider_type: crate::types::provider::ProviderTypeConfig,
    /// HTTP または HTTPS のベース URL (前後の空白は除去する)。
    pub base_url: String,
    /// 秘密値ではなく、その参照先の環境変数名。
    pub credential: ProviderCredentialInput,
    /// モデル ID 一覧 (空白・空要素・重複は除去する)。
    pub models: Vec<ModelEntryConfig>,
    /// 除外するモデル ID の一覧 (空白・空要素・重複は除去する)。
    pub excluded_models: Vec<String>,
    /// 正規化済みモデル一覧に含まれる既定モデル ID。
    pub default_model: String,
}

/// 資格情報の参照先 (環境変数名、キーリングのサービスとアカウント) を検証する。
/// `env_field` と `keyring_field` は、エラーに出すフィールド名。
fn validate_credential_input(
    credential: &ProviderCredentialInput,
    env_field: &str,
    keyring_field: &str,
    invalid: &dyn Fn(&str, &str) -> ConfigError,
) -> Result<(), ConfigError> {
    match credential {
        ProviderCredentialInput::Env { var } => {
            let mut bytes = var.bytes();
            if !bytes
                .next()
                .is_some_and(|byte| byte.is_ascii_uppercase() || byte == b'_')
                || !bytes
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
            {
                return Err(invalid(
                    env_field,
                    &format!(
                        "{env_field} must be an environment variable NAME matching ^[A-Z_][A-Z0-9_]*$ (never the API key itself; plaintext credentials are rejected per ADR 0008)"
                    ),
                ));
            }
        }
        ProviderCredentialInput::Keyring { service, account } => {
            if service.trim().is_empty() {
                return Err(invalid(
                    &format!("{keyring_field}.service"),
                    "keyring service must not be empty",
                ));
            }
            if account.trim().is_empty() {
                return Err(invalid(
                    &format!("{keyring_field}.account"),
                    "keyring account must not be empty",
                ));
            }
        }
    }
    Ok(())
}

/// 保存入力を I/O なしで、名前・URL・認証参照・モデルの順に検証する。
///
/// # Errors
/// 最初の不正フィールドを [`ConfigError::InvalidField`] として返す。
pub fn validate_openai_compatible_provider_input(
    input: &OpenAiCompatibleProviderInput,
) -> Result<(), ConfigError> {
    let invalid = |field: &str, message: &str| {
        invalid_field(&format!("providers.{}.{field}", input.name), message)
    };
    if input.name.is_empty()
        || !input
            .name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(invalid("name", "name must match ^[A-Za-z0-9_-]+$"));
    }
    let base_url = input.base_url.trim();
    if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        return Err(invalid(
            "base_url",
            "base_url must start with http:// or https://",
        ));
    }
    validate_credential_input(&input.credential, "api_key_env", "credential", &invalid)?;
    let models = normalized_models(&input.models);
    if !models.iter().any(|model| model.enabled) {
        return Err(invalid(
            "models",
            "models must contain at least one enabled non-empty model ID",
        ));
    }
    if !models
        .iter()
        .any(|model| model.enabled && model.id == input.default_model)
    {
        return Err(invalid(
            "default_model",
            "default_model must be a member of enabled models",
        ));
    }
    if models.iter().any(|model| {
        model.id == input.default_model
            && model.effective_kind() == crate::ModelKind::ImageGeneration
    }) {
        return Err(invalid("default_model", DEFAULT_MODEL_KIND_MESSAGE));
    }
    Ok(())
}

/// 保存時に `default_model` が画像生成のモデルだったときの説明 (ADR 0038)。
pub(crate) const DEFAULT_MODEL_KIND_MESSAGE: &str =
    "default_model must be a chat model; route candidates without a model send conversations to it";

/// 対象プロファイルだけを sugar 形式で全置換し、検証後に原子的に保存する。
///
/// 既存ファイルは v2 のみ受理し、バージョン省略時は v2 を追記する。
/// 同一パスへの並行保存は呼び出し側で直列化する。
///
/// # Errors
/// 入力・TOML・設定の不正、非対応バージョン、入出力失敗を返す。
/// 保存前の検証に失敗した場合は既存ファイルに触れない。
pub fn save_openai_compatible_provider(
    path: &Path,
    input: &OpenAiCompatibleProviderInput,
) -> Result<(), ConfigError> {
    save_openai_compatible_provider_edit(path, input, None)
}

/// Save a profile, replacing its original name in the same atomic write.
///
/// # Errors
/// Returns invalid input, invalid configuration, or I/O errors.
pub fn save_openai_compatible_provider_edit(
    path: &Path,
    input: &OpenAiCompatibleProviderInput,
    original_name: Option<&str>,
) -> Result<(), ConfigError> {
    save_openai_compatible_provider_edit_inner(
        path,
        input,
        original_name,
        SaveScope::Standalone,
        ProfileKeyEdits::default(),
    )
}

/// Save after validating the candidate file in the caller's layered configuration.
///
/// # Errors
/// Rejects invalid input or effective model kinds before writing anything.
pub fn save_openai_compatible_provider_edit_with_options(
    path: &Path,
    input: &OpenAiCompatibleProviderInput,
    original_name: Option<&str>,
    options: &crate::LoadOptions,
) -> Result<(), ConfigError> {
    save_openai_compatible_provider_edit_inner(
        path,
        input,
        original_name,
        SaveScope::Layered(options),
        ProfileKeyEdits::default(),
    )
}

/// Keys of an Anthropic API profile whose value in the input is the effective value the caller
/// read already, so an edit of something else leaves them as the file has them (defaults the
/// file leaves out are not written out, and an untouched array keeps its spelling). A profile
/// that another layer also defines is refused before this matters.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UnchangedKeys {
    pub base_url: bool,
    pub credential: bool,
    pub models: bool,
    pub excluded_models: bool,
    pub default_model: bool,
}

pub(crate) fn save_openai_compatible_provider_edit_inner(
    path: &Path,
    input: &OpenAiCompatibleProviderInput,
    original_name: Option<&str>,
    scope: SaveScope<'_>,
    edits: ProfileKeyEdits,
) -> Result<(), ConfigError> {
    save_provider_edit_keeping(
        path,
        input,
        original_name,
        scope,
        edits,
        UnchangedKeys::default(),
    )
}

pub(crate) fn save_provider_edit_keeping(
    path: &Path,
    input: &OpenAiCompatibleProviderInput,
    original_name: Option<&str>,
    scope: SaveScope<'_>,
    edits: ProfileKeyEdits,
    unchanged: UnchangedKeys,
) -> Result<(), ConfigError> {
    validate_openai_compatible_provider_input(input)?;
    let mut doc = read_document(path)?;
    refuse_limit_defined_in_another_layer(
        path,
        &doc,
        original_name.unwrap_or(&input.name),
        edits,
        scope,
    )?;

    if edits_in_place(input.provider_type)
        && let Some(original) = original_name
    {
        refuse_when_defined_in_another_layer(path, &doc, original, scope)?;
    }

    // An Anthropic or OpenAI API profile that is already in this file keeps what the input
    // does not name (`api_protocol`, `edit_tool`, comments, ...): its table is edited, not
    // rebuilt.
    // Everything else (a new profile, one of another type, or one this file lacks) is
    // replaced as before, so nothing is carried over from a profile of another type.
    if edits_in_place(input.provider_type)
        && let Some(original) = original_name
        && update_anthropic_profile_in_place(&mut doc, input, original, edits, unchanged)?
    {
        remove_original_profile(&mut doc, original_name, &input.name);
        return write_provider_edit(
            path,
            &doc,
            scope,
            original_name.filter(|original| *original != input.name),
        );
    }

    let mut profile = Table::new();
    profile.insert("type", value(input.provider_type.as_str()));
    profile.insert("base_url", value(input.base_url.trim()));
    match &input.credential {
        ProviderCredentialInput::Env { var } => {
            profile.insert("api_key_env", value(var.as_str()));
        }
        ProviderCredentialInput::Keyring { service, account } => {
            let mut reference = InlineTable::new();
            reference.insert("type", "keyring".into());
            reference.insert("service", service.as_str().into());
            reference.insert("account", account.as_str().into());
            profile.insert("credential", value(reference));
        }
    }
    profile.insert("models", value(model_values(&input.models)?));
    let excluded_models = normalized_string_models(&input.excluded_models);
    if !excluded_models.is_empty() {
        profile.insert(
            "excluded_models",
            value(excluded_models.into_iter().collect::<Array>()),
        );
    }
    profile.insert("default_model", value(input.default_model.as_str()));
    insert_profile(&mut doc, &input.name, original_name, profile, edits)?;
    remove_original_profile(&mut doc, original_name, &input.name);
    write_provider_edit(
        path,
        &doc,
        scope,
        original_name.filter(|original| *original != input.name),
    )
}

/// Refuses to save over a profile that a layer other than this file also defines (an included
/// file, or an environment or command-line override). What the form holds is the merged
/// value of those layers; writing it into this file would copy another layer's values here,
/// replace what this file says, or (for a rename) leave the other definition behind. Whether
/// another layer defines it is decided on the merge of the layers with this file's table
/// removed (nothing is validated, so a reference to the profile elsewhere does not matter), not
/// on values, so a layer that repeats this file's values is found too. Nothing of the profile
/// (value or credential) is named in the reason.
fn refuse_when_defined_in_another_layer(
    path: &Path,
    doc: &DocumentMut,
    original: &str,
    scope: SaveScope<'_>,
) -> Result<(), ConfigError> {
    let mut without = doc.clone();
    if let Some(providers) = without
        .get_mut("providers")
        .and_then(Item::as_table_like_mut)
    {
        providers.remove(original);
    }
    if !scope.defines_provider(path, &without.to_string(), original)? {
        return Ok(());
    }
    let included = included_files_defining(scope, &without.to_string(), original, None);
    let places = if included.is_empty() {
        "another configuration layer (an environment or command-line override)".to_owned()
    } else {
        format!("the included file {}", included.join(", "))
    };
    Err(invalid_field(
        &format!("providers.{original}"),
        &format!(
            "this provider is also defined in {places}, so it cannot be saved from the settings screen without overwriting that definition; edit it by hand in {} and in the other place",
            path.file_name().map_or_else(
                || "the configuration file".into(),
                |name| name.to_string_lossy()
            ),
        ),
    ))
}

/// The files the main file `text` includes that have a `[providers.<name>]` table (names only).
fn included_files_defining(
    scope: SaveScope<'_>,
    text: &str,
    name: &str,
    key: Option<&str>,
) -> Vec<String> {
    let SaveScope::Layered(options) = scope else {
        return Vec::new();
    };
    let Ok(report) = crate::load::inspect_includes(options, Some(text)) else {
        return Vec::new();
    };
    report
        .files
        .iter()
        .filter(|file| {
            std::fs::read_to_string(file)
                .ok()
                .and_then(|text| text.parse::<toml::Table>().ok())
                .is_some_and(|table| {
                    table
                        .get("providers")
                        .and_then(toml::Value::as_table)
                        .and_then(|providers| providers.get(name))
                        .is_some_and(|provider| key.is_none_or(|key| provider.get(key).is_some()))
                })
        })
        .filter_map(|file| Some(file.file_name()?.to_string_lossy().into_owned()))
        .collect()
}

/// Refuses to change `max_concurrent_requests`, a stop rule or `supports_fast` of the provider
/// `name` when a layer other than this file also defines it (an included file, or an
/// environment or command-line override): the
/// effective value would not become what was asked for, and the other definition would stay.
/// Only an edit that sets the key is checked; whether the value changed is for the caller to
/// decide (an unchanged one is not written at all). Decided on the merge of the layers with this
/// file's key removed, so a layer that repeats this file's value is found too. No value is named.
pub(crate) fn refuse_limit_defined_in_another_layer(
    path: &Path,
    doc: &DocumentMut,
    name: &str,
    edits: ProfileKeyEdits,
    scope: SaveScope<'_>,
) -> Result<(), ConfigError> {
    let set_keys = [
        (
            LIMIT_KEY,
            matches!(edits.max_concurrent_requests, MaxConcurrentEdit::Set(_)),
        ),
        (
            STOP_PERCENT_KEY,
            matches!(edits.stop_at_quota_used_percent, StopRuleEdit::Set(_)),
        ),
        (
            STOP_BALANCE_KEY,
            matches!(edits.stop_below_balance_usd, StopRuleEdit::Set(_)),
        ),
        (
            SUPPORTS_FAST_KEY,
            matches!(edits.supports_fast, SupportsFastEdit::Set(_)),
        ),
    ];
    for (key, is_set) in set_keys {
        if is_set {
            refuse_key_defined_in_another_layer(path, doc, name, key, scope)?;
        }
    }
    Ok(())
}

fn refuse_key_defined_in_another_layer(
    path: &Path,
    doc: &DocumentMut,
    name: &str,
    key: &str,
    scope: SaveScope<'_>,
) -> Result<(), ConfigError> {
    let mut without = doc.clone();
    if let Some(profile) = without
        .get_mut("providers")
        .and_then(Item::as_table_like_mut)
        .and_then(|providers| providers.get_mut(name))
        .and_then(Item::as_table_like_mut)
    {
        profile.remove(key);
    }
    if !scope.defines_provider_key(path, &without.to_string(), name, key)? {
        return Ok(());
    }
    let included = included_files_defining(scope, &without.to_string(), name, Some(key));
    let places = if included.is_empty() {
        "another configuration layer (an environment or command-line override)".to_owned()
    } else {
        format!("the included file {}", included.join(", "))
    };
    let what = if key == LIMIT_KEY {
        "limit"
    } else if key == MANAGEMENT_KEY {
        "Management key reference"
    } else if key == SUPPORTS_FAST_KEY {
        "Fast setting"
    } else {
        "stop rule"
    };
    Err(invalid_field(
        &format!("providers.{name}.{key}"),
        &format!(
            "this {what} is also set in {places}, so it cannot be changed, removed or carried over to a new name from the settings screen without leaving that definition behind; edit it by hand in {} and in the other place",
            path.file_name().map_or_else(
                || "the configuration file".into(),
                |name| name.to_string_lossy()
            ),
        ),
    ))
}

/// Sets (or, with `None`, removes) `max_concurrent_requests` of the provider `name` in the file
/// and nothing else of it: the profile is edited in place, so every other key and comment stays.
/// The profile must be one this file itself defines, and no other layer may define the key.
pub(crate) fn save_provider_request_limit_in_scope(
    path: &Path,
    name: &str,
    limit: Option<std::num::NonZeroU32>,
    scope: SaveScope<'_>,
) -> Result<(), ConfigError> {
    let mut doc = read_document(path)?;
    let edits = ProfileKeyEdits {
        max_concurrent_requests: MaxConcurrentEdit::Set(limit),
        ..ProfileKeyEdits::default()
    };
    refuse_limit_defined_in_another_layer(path, &doc, name, edits, scope)?;
    let profile = doc
        .get_mut("providers")
        .and_then(Item::as_table_like_mut)
        .and_then(|providers| providers.get_mut(name))
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| {
            invalid_field(
                &format!("providers.{name}"),
                "this provider is not defined in the configuration file itself (another layer defines it), so its request limit cannot be saved from the settings screen; edit it where it is defined",
            )
        })?;
    edits.apply(profile);
    write_document_in_scope(path, &doc, scope)
}

/// Refuses when a layer other than the file also defines `management_credential` of the provider
/// `name` (see [`refuse_key_defined_in_another_layer`]); nothing is written.
pub(crate) fn refuse_management_credential_defined_in_another_layer(
    path: &Path,
    name: &str,
    scope: SaveScope<'_>,
) -> Result<(), ConfigError> {
    let doc = read_document(path)?;
    refuse_key_defined_in_another_layer(path, &doc, name, MANAGEMENT_KEY, scope)
}

/// Sets (or, with `None`, removes) `management_credential` of the provider `name` in the file and
/// nothing else of it. The profile must be one this file itself defines, and no other layer may
/// define the key.
pub(crate) fn save_provider_management_credential_in_scope(
    path: &Path,
    name: &str,
    credential: Option<&ProviderCredentialInput>,
    scope: SaveScope<'_>,
) -> Result<(), ConfigError> {
    let invalid =
        |field: &str, message: &str| invalid_field(&format!("providers.{name}.{field}"), message);
    if let Some(credential) = credential {
        validate_credential_input(
            credential,
            "management_credential.var",
            "management_credential",
            &invalid,
        )?;
    }
    let mut doc = read_document(path)?;
    refuse_key_defined_in_another_layer(path, &doc, name, MANAGEMENT_KEY, scope)?;
    let profile = doc
        .get_mut("providers")
        .and_then(Item::as_table_like_mut)
        .and_then(|providers| providers.get_mut(name))
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| {
            invalid_field(
                &format!("providers.{name}"),
                "this provider is not defined in the configuration file itself, so its management credential cannot be saved from the settings screen",
            )
        })?;
    profile.remove(MANAGEMENT_KEY);
    if let Some(credential) = credential {
        let mut reference = InlineTable::new();
        match credential {
            ProviderCredentialInput::Env { var } => {
                reference.insert("type", "env".into());
                reference.insert("var", var.as_str().into());
            }
            ProviderCredentialInput::Keyring { service, account } => {
                reference.insert("type", "keyring".into());
                reference.insert("service", service.as_str().into());
                reference.insert("account", account.as_str().into());
            }
        }
        profile.insert(MANAGEMENT_KEY, value(reference));
    }
    write_document_in_scope(path, &doc, scope)
}

/// The API-key kinds whose saved table is edited in place rather than rebuilt.
fn edits_in_place(kind: crate::types::provider::ProviderTypeConfig) -> bool {
    matches!(
        kind,
        crate::types::provider::ProviderTypeConfig::Anthropic
            | crate::types::provider::ProviderTypeConfig::OpenAi
    )
}

/// Updates the Anthropic or OpenAI API profile `original` of `doc` to `input` in place. Returns `false`,
/// leaving `doc` as it was, when the document has no such profile or it is of another type.
///
/// Only the keys the input owns are written (`base_url`, the credential reference, `models`,
/// `excluded_models`, `default_model`); the type spelling, `api_protocol`, `edit_tool`,
/// `backend`, unknown keys and their comments stay. `show_quota` is touched only for an
/// explicit [`ShowQuotaEdit::Set`]; `max_concurrent_requests` likewise for [`MaxConcurrentEdit::Set`].
fn update_anthropic_profile_in_place(
    doc: &mut DocumentMut,
    input: &OpenAiCompatibleProviderInput,
    original: &str,
    edits: ProfileKeyEdits,
    unchanged: UnchangedKeys,
) -> Result<bool, ConfigError> {
    let Some(providers) = doc.get_mut("providers").and_then(Item::as_table_like_mut) else {
        return Ok(false);
    };
    let same_kind = providers
        .get(original)
        .and_then(Item::as_table_like)
        .is_some_and(|table| {
            let spelled: Vec<_> = ["type", "provider_type"]
                .iter()
                .filter_map(|key| table.get(key))
                .collect();
            // A table that spells no type is the default one, an Anthropic profile.
            if spelled.is_empty() {
                return input.provider_type
                    == crate::types::provider::ProviderTypeConfig::Anthropic;
            }
            spelled
                .iter()
                .all(|kind| kind.as_str() == Some(input.provider_type.as_str()))
        });
    if !same_kind {
        return Ok(false);
    }
    let name = input.name.as_str();
    if name == original {
        let table = providers
            .get_mut(original)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| invalid_field("providers", "provider must be a table"))?;
        update_anthropic_table(table, input, edits, unchanged)?;
        return Ok(true);
    }
    if providers.contains_key(name) {
        return Err(invalid_field(
            &format!("providers.{name}"),
            "a provider with this name already exists",
        ));
    }
    let mut item = providers
        .remove(original)
        .ok_or_else(|| invalid_field("providers", "provider must be a table"))?;
    let table = item
        .as_table_like_mut()
        .ok_or_else(|| invalid_field("providers", "provider must be a table"))?;
    update_anthropic_table(table, input, edits, unchanged)?;
    providers.insert(name, item);
    Ok(true)
}

fn update_anthropic_table(
    table: &mut dyn toml_edit::TableLike,
    input: &OpenAiCompatibleProviderInput,
    edits: ProfileKeyEdits,
    unchanged: UnchangedKeys,
) -> Result<(), ConfigError> {
    let base_url = input.base_url.trim();
    if !unchanged.base_url && table.get("base_url").and_then(Item::as_str) != Some(base_url) {
        set_item(table, "base_url", value(base_url));
    }
    if !unchanged.credential {
        set_credential(table, &input.credential);
    }
    if !unchanged.models {
        set_item(table, "models", value(model_values(&input.models)?));
    }
    let excluded_models = normalized_string_models(&input.excluded_models);
    let already = match table.get("excluded_models") {
        None => excluded_models.is_empty(),
        Some(item) => item.as_array().is_some_and(|array| {
            array
                .iter()
                .map(toml_edit::Value::as_str)
                .eq(excluded_models.iter().copied().map(Some))
        }),
    };
    if !unchanged.excluded_models && !already {
        if excluded_models.is_empty() {
            table.remove("excluded_models");
        } else {
            set_item(
                table,
                "excluded_models",
                value(excluded_models.into_iter().collect::<Array>()),
            );
        }
    }
    if !unchanged.default_model
        && table.get("default_model").and_then(Item::as_str) != Some(input.default_model.as_str())
    {
        set_item(table, "default_model", value(input.default_model.as_str()));
    }
    edits.apply(table);
    Ok(())
}

/// Replaces the value of an existing key without losing the comments around it.
fn set_item(table: &mut dyn toml_edit::TableLike, key: &str, new: Item) {
    let Some(slot) = table.get_mut(key) else {
        table.insert(key, new);
        return;
    };
    let decor = slot.as_value().map(|old| old.decor().clone());
    *slot = new;
    if let (Some(decor), Some(replacement)) = (decor, slot.as_value_mut()) {
        *replacement.decor_mut() = decor;
    }
}

/// Points the profile at `credential`. A reference the profile already holds, in whichever
/// spelling, stays as written; a different one replaces the old spelling entirely, so
/// `api_key_env` and `credential` never both remain.
fn set_credential(table: &mut dyn toml_edit::TableLike, credential: &ProviderCredentialInput) {
    let sugar = table.get("api_key_env");
    let reference = table.get("credential");
    let unchanged = match credential {
        ProviderCredentialInput::Env { var } => match (sugar, reference) {
            (Some(sugar), None) => sugar.as_str() == Some(var.as_str()),
            (None, Some(reference)) => credential_matches(reference, "env", &[("var", var)]),
            _ => false,
        },
        ProviderCredentialInput::Keyring { service, account } => match (sugar, reference) {
            (None, Some(reference)) => credential_matches(
                reference,
                "keyring",
                &[("service", service), ("account", account)],
            ),
            _ => false,
        },
    };
    if unchanged {
        return;
    }
    table.remove("api_key_env");
    table.remove("credential");
    match credential {
        ProviderCredentialInput::Env { var } => {
            table.insert("api_key_env", value(var.as_str()));
        }
        ProviderCredentialInput::Keyring { service, account } => {
            let mut reference = InlineTable::new();
            reference.insert("type", "keyring".into());
            reference.insert("service", service.as_str().into());
            reference.insert("account", account.as_str().into());
            table.insert("credential", value(reference));
        }
    }
}

fn credential_matches(item: &Item, kind: &str, fields: &[(&str, &String)]) -> bool {
    item.as_table_like().is_some_and(|table| {
        table.get("type").and_then(Item::as_str) == Some(kind)
            && fields
                .iter()
                .all(|(key, expected)| table.get(key).and_then(Item::as_str) == Some(expected))
    })
}

pub(crate) fn model_values(input: &[ModelEntryConfig]) -> Result<Array, ConfigError> {
    normalized_models(input)
        .into_iter()
        .map(|model| {
            Ok(
                if model.enabled
                    && model.kind.is_none()
                    && model.metadata_source.is_none()
                    && model.metadata_ref.is_none()
                    && model.preset.is_none()
                    && model.context_window.is_none()
                    && model.pricing_for(None).is_none()
                    && model.fast_price.is_none()
                    && model.price_tiers.is_none()
                    && model.effort_levels.is_none()
                    && model.edit_tool.is_none()
                    && model.reasoning_replay.is_none()
                    && model.image_input.is_none()
                {
                    toml_edit::Value::from(model.id)
                } else {
                    let mut table = InlineTable::new();
                    table.insert("id", model.id.into());
                    table.insert("enabled", model.enabled.into());
                    if let Some(kind) = model.kind {
                        table.insert("kind", kind.as_str().into());
                    }
                    if let Some(source) = model.metadata_source {
                        let source = match source {
                            crate::MetadataSource::Manual => "manual",
                            crate::MetadataSource::ModelsDev => "models-dev",
                            crate::MetadataSource::ProviderDefault => "provider-default",
                        };
                        table.insert("metadata_source", source.into());
                    }
                    if let Some(reference) = model.metadata_ref {
                        table.insert("metadata_ref", reference.into());
                    }
                    if let Some(preset) = model.preset {
                        table.insert("preset", preset.into());
                    }
                    if let Some(window) = model.context_window {
                        table.insert(
                            "context_window",
                            toml_edit::Value::from(i64::try_from(window).map_err(|_| {
                                invalid_field("context_window", "must fit in a TOML integer")
                            })?),
                        );
                    }
                    for (key, price) in [
                        ("input_price", model.input_price),
                        ("output_price", model.output_price),
                        ("cache_read_price", model.cache_read_price),
                        ("cache_write_price", model.cache_write_price),
                    ] {
                        if let Some(price) = price {
                            table.insert(key, price.into());
                        }
                    }
                    if let Some(fast) = model.fast_price {
                        table.insert("fast_price", price_table(None, fast)?.into());
                    }
                    if let Some(tiers) = model.price_tiers {
                        table.insert(
                            "price_tiers",
                            tiers
                                .iter()
                                .map(|tier| {
                                    price_table(Some(tier.above_input_tokens), tier.pricing())
                                        .map(toml_edit::Value::from)
                                })
                                .collect::<Result<toml_edit::Array, _>>()?
                                .into(),
                        );
                    }
                    if let Some(levels) = model.effort_levels {
                        table.insert(
                            "effort_levels",
                            levels
                                .iter()
                                .map(toml_edit::Value::from)
                                .collect::<toml_edit::Array>()
                                .into(),
                        );
                    }
                    if let Some(tool) = model.edit_tool {
                        table.insert("edit_tool", tool.as_str().into());
                    }
                    if let Some(mode) = model.reasoning_replay {
                        table.insert("reasoning_replay", mode.as_str().into());
                    }
                    if let Some(image_input) = model.image_input {
                        table.insert("image_input", image_input.into());
                    }
                    table.into()
                },
            )
        })
        .collect::<Result<Array, ConfigError>>()
}

fn price_table(
    above_input_tokens: Option<u64>,
    prices: ModelPricing,
) -> Result<InlineTable, ConfigError> {
    let mut table = InlineTable::new();
    if let Some(threshold) = above_input_tokens {
        table.insert(
            "above_input_tokens",
            toml_edit::Value::from(
                i64::try_from(threshold).map_err(|_| {
                    invalid_field("above_input_tokens", "must fit in a TOML integer")
                })?,
            ),
        );
    }
    for (key, price) in [
        ("input", prices.input),
        ("output", prices.output),
        ("cache_read", prices.cache_read),
        ("cache_write", prices.cache_write),
    ] {
        if let Some(price) = price {
            table.insert(key, price.into());
        }
    }
    Ok(table)
}

pub(crate) fn remove_original_profile(
    doc: &mut DocumentMut,
    original_name: Option<&str>,
    name: &str,
) {
    if let Some(original) = original_name.filter(|original| *original != name)
        && let Some(providers) = doc.get_mut("providers").and_then(Item::as_table_like_mut)
    {
        providers.remove(original);
    }
    // The idle-compaction override is keyed by profile name: it follows the rename, or a
    // later profile of the old name would inherit it.
    if let Some(original) = original_name.filter(|original| *original != name)
        && let Some(overrides) = idle_providers_mut(doc)
        && let Some(moved) = overrides.remove(original)
    {
        overrides.insert(name, moved);
    }
}

/// `[compaction.idle.providers]`, when the document has it as a table.
pub(crate) fn idle_providers_mut(doc: &mut DocumentMut) -> Option<&mut dyn toml_edit::TableLike> {
    doc.get_mut("compaction")?
        .as_table_like_mut()?
        .get_mut("idle")?
        .as_table_like_mut()?
        .get_mut("providers")?
        .as_table_like_mut()
}

/// Drops the idle-compaction override of a deleted profile, so a profile later created
/// under the same name does not get it back.
pub(crate) fn remove_idle_override(doc: &mut DocumentMut, name: &str) {
    if let Some(overrides) = idle_providers_mut(doc) {
        overrides.remove(name);
    }
}

pub(crate) fn read_document(path: &Path) -> Result<DocumentMut, ConfigError> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_document(&text, &path.display().to_string()),
        Err(error) if error.kind() == ErrorKind::NotFound => parse_document("", ""),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn parse_document(text: &str, origin: &str) -> Result<DocumentMut, ConfigError> {
    let mut doc = text
        .parse::<DocumentMut>()
        .map_err(|_| invalid_field(origin, "file is not valid TOML; fix it before saving"))?;
    match doc.get("version") {
        Some(raw) => {
            let found = raw
                .as_integer()
                .and_then(|number| u32::try_from(number).ok())
                .ok_or_else(|| {
                    invalid_field("version", "version must be a non-negative u32 integer")
                })?;
            if found == CURRENT_VERSION - 1 {
                upgrade_v2_document(&mut doc)?;
            } else if found != CURRENT_VERSION {
                return Err(ConfigError::UnsupportedVersion {
                    found,
                    current: CURRENT_VERSION,
                });
            }
        }
        None => {
            doc.insert("version", value(i64::from(CURRENT_VERSION)));
        }
    }

    Ok(doc)
}

/// v2 の文書をその場で v3 にする (ADR 0030)。
///
/// 移行で値が変わる `agents` / `routing` と各ロールプロファイルの同名セクションだけを
/// 移行後の値から書き直し、それ以外の表現 (コメントを含む) は保持する。
fn upgrade_v2_document(doc: &mut DocumentMut) -> Result<(), ConfigError> {
    let mut table = toml::from_str::<toml::value::Table>(&doc.to_string())
        .map_err(|error| ConfigError::Migration(format!("failed to parse config: {error}")))?;
    // A loader instruction, not part of the configuration being migrated.
    table.remove(crate::include::KEY);
    // Read by `read_github` alone; the document keeps it.
    table.remove(crate::types::github::KEY);
    let original = toml::Value::Table(table);
    let migrated = crate::migrate::run(original.clone())?;
    let config: Config = migrated.clone().try_into().map_err(|error| {
        ConfigError::Migration(format!("failed to deserialize migrated config: {error}"))
    })?;
    if original.get("agents") != migrated.get("agents") {
        doc.insert(
            "agents",
            Item::Table(crate::save_agents::agents_document_table(&config.agents)),
        );
    }
    if original.get("routing") != migrated.get("routing") {
        doc.insert(
            "routing",
            Item::Table(crate::save_routing::routing_document_table(&config.routing)),
        );
    }
    for (name, profile) in &config.role_profiles {
        let section = |value: &toml::Value, key: &str| {
            value
                .get("role_profiles")
                .and_then(|profiles| profiles.get(name))
                .and_then(|profile| profile.get(key))
                .cloned()
        };
        let changed_agents = section(&original, "agents") != section(&migrated, "agents");
        let changed_routing = section(&original, "routing") != section(&migrated, "routing");
        if !changed_agents && !changed_routing {
            continue;
        }
        let Some(table) = doc
            .get_mut("role_profiles")
            .and_then(|profiles| profiles.get_mut(name))
            .and_then(Item::as_table_like_mut)
        else {
            continue;
        };
        if changed_agents {
            table.insert(
                "agents",
                Item::Table(crate::save_agents::agents_document_table(&profile.agents)),
            );
        }
        if changed_routing {
            table.insert(
                "routing",
                Item::Table(crate::save_routing::routing_document_table(
                    &profile.routing,
                )),
            );
        }
    }
    doc.insert("version", value(i64::from(CURRENT_VERSION)));
    Ok(())
}

/// 保存入力に現れないため、置き換え前のプロファイルから引き継ぐ手書きのキー。
const HAND_WRITTEN_PROFILE_KEYS: &[&str] = &[
    "edit_tool",
    "show_quota",
    "backend",
    "sdk_live",
    "sdk_fallback",
    "max_concurrent_requests",
    "stop_at_quota_used_percent",
    "stop_below_balance_usd",
    MANAGEMENT_KEY,
    SUPPORTS_FAST_KEY,
];

/// OpenRouter の Management key の参照。フォームの保存では、明示的に変えない限り引き継ぐ。
const MANAGEMENT_KEY: &str = "management_credential";

/// `openai-compatible` の Fast の提供 (`supports_fast`)。フォームの保存では、明示的に変えない限り引き継ぐ。
const SUPPORTS_FAST_KEY: &str = "supports_fast";

/// 保存時の `supports_fast` の扱い。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SupportsFastEdit {
    /// 置き換え前の値 (または未指定) を引き継ぐ。
    #[default]
    Keep,
    /// この値にする。`false` は既定に戻す (キーを書かない)。
    Set(bool),
}

/// 保存時の `show_quota` の扱い。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShowQuotaEdit {
    /// 置き換え前の値 (または未指定) を引き継ぐ。
    #[default]
    Keep,
    /// この値にする。`None` は既定に戻す (キーを書かない)。
    Set(Option<bool>),
}

/// 保存時の `max_concurrent_requests` の扱い。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MaxConcurrentEdit {
    /// 置き換え前の値 (または未指定) を引き継ぐ。
    #[default]
    Keep,
    /// この値にする。`None` は無制限に戻す (キーを書かない)。
    Set(Option<std::num::NonZeroU32>),
}

/// 保存時の停止ルール (`stop_at_quota_used_percent`、`stop_below_balance_usd`) の扱い。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StopRuleEdit<T> {
    /// 置き換え前の値 (または未指定) を引き継ぐ。
    #[default]
    Keep,
    /// この値にする。`None` はルールなしに戻す (キーを書かない)。
    Set(Option<T>),
}

/// 保存入力に現れない手書きキーのうち、同じ保存で書き換えるものの指定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProfileKeyEdits {
    pub show_quota: ShowQuotaEdit,
    pub max_concurrent_requests: MaxConcurrentEdit,
    pub stop_at_quota_used_percent: StopRuleEdit<u8>,
    pub stop_below_balance_usd: StopRuleEdit<u32>,
    pub supports_fast: SupportsFastEdit,
}

impl ProfileKeyEdits {
    /// 何も書き換えない指定 (`Default` と同じ。`const` で使う)。
    pub const KEEP: Self = Self {
        show_quota: ShowQuotaEdit::Keep,
        max_concurrent_requests: MaxConcurrentEdit::Keep,
        stop_at_quota_used_percent: StopRuleEdit::Keep,
        stop_below_balance_usd: StopRuleEdit::Keep,
        supports_fast: SupportsFastEdit::Keep,
    };

    /// 指定のあるキーだけを `table` に書く (`None` はキーを消す)。
    fn apply(self, table: &mut dyn toml_edit::TableLike) {
        if let ShowQuotaEdit::Set(quota) = self.show_quota {
            table.remove("show_quota");
            if let Some(quota) = quota {
                table.insert("show_quota", value(quota));
            }
        }
        if let MaxConcurrentEdit::Set(limit) = self.max_concurrent_requests {
            set_request_limit(table, limit);
        }
        if let StopRuleEdit::Set(percent) = self.stop_at_quota_used_percent {
            set_integer_key(table, STOP_PERCENT_KEY, percent.map(i64::from));
        }
        if let StopRuleEdit::Set(usd) = self.stop_below_balance_usd {
            set_integer_key(table, STOP_BALANCE_KEY, usd.map(i64::from));
        }
        if let SupportsFastEdit::Set(enabled) = self.supports_fast {
            if !enabled {
                table.remove(SUPPORTS_FAST_KEY);
            } else if table.get(SUPPORTS_FAST_KEY).and_then(Item::as_bool) != Some(true) {
                set_item(table, SUPPORTS_FAST_KEY, value(true));
            }
        }
    }
}

const LIMIT_KEY: &str = "max_concurrent_requests";
const STOP_PERCENT_KEY: &str = "stop_at_quota_used_percent";
const STOP_BALANCE_KEY: &str = "stop_below_balance_usd";

/// `max_concurrent_requests` を `limit` にする。同じ値なら何も書き換えず、別の値ならコメントを残して
/// 差し替え、`None` ならキーを消す。
pub(crate) fn set_request_limit(
    table: &mut dyn toml_edit::TableLike,
    limit: Option<std::num::NonZeroU32>,
) {
    set_integer_key(table, LIMIT_KEY, limit.map(|limit| i64::from(limit.get())));
}

/// 整数のキー `key` を `wanted` にする。同じ値なら何も書き換えず、別の値ならコメントを残して
/// 差し替え、`None` ならキーを消す。
pub(crate) fn set_integer_key(
    table: &mut dyn toml_edit::TableLike,
    key: &str,
    wanted: Option<i64>,
) {
    let Some(wanted) = wanted else {
        table.remove(key);
        return;
    };
    if table.get(key).and_then(Item::as_integer) != Some(wanted) {
        set_item(table, key, value(wanted));
    }
}

/// `name` のプロファイルを `profile` で置き換える。
///
/// 置き換え前のプロファイル (`original_name`、なければ `name`) にある
/// [`HAND_WRITTEN_PROFILE_KEYS`] は、改名時も含めて `profile` へ引き継ぐ。
pub(crate) fn insert_profile(
    doc: &mut DocumentMut,
    name: &str,
    original_name: Option<&str>,
    mut profile: Table,
    edits: ProfileKeyEdits,
) -> Result<(), ConfigError> {
    if let Some(previous) = doc
        .get("providers")
        .and_then(Item::as_table_like)
        .and_then(|providers| providers.get(original_name.unwrap_or(name)))
        .and_then(Item::as_table_like)
    {
        for key in HAND_WRITTEN_PROFILE_KEYS {
            if let Some(item) = previous.get(key) {
                profile.insert(key, item.clone());
            }
        }
    }
    edits.apply(&mut profile);
    let providers = doc.entry("providers").or_insert_with(|| {
        let mut table = Table::new();
        table.set_implicit(true);
        Item::Table(table)
    });
    let providers = providers
        .as_table_like_mut()
        .ok_or_else(|| invalid_field("providers", "providers must be a table"))?;
    providers.insert(name, Item::Table(profile));
    Ok(())
}

pub(crate) fn write_document(path: &Path, doc: &DocumentMut) -> Result<(), ConfigError> {
    write_document_in_scope(path, doc, SaveScope::Standalone)
}

/// Check the final document in its effective configuration before opening any file.
/// Writes a document from which provider `removed` was renamed or deleted, unless the
/// effective configuration still holds an idle-compaction override for it. This layer's
/// override was moved or dropped already; one that another layer (an included file, say) defines
/// would silently attach to whichever profile takes the name next, so it is refused, naming
/// the key to remove.
pub(crate) fn write_provider_edit(
    path: &Path,
    doc: &DocumentMut,
    scope: SaveScope<'_>,
    removed: Option<&str>,
) -> Result<(), ConfigError> {
    let checked = checked_text_for_save(path, doc, scope)?;
    if let Some(removed) = removed {
        let config = checked.config();
        if !config.providers.contains_key(removed)
            && config.compaction.idle.providers.contains_key(removed)
        {
            return Err(invalid_field(
                &format!("compaction.idle.providers.{removed}"),
                "another configuration layer still holds this idle-compaction override; remove it there before removing or renaming the provider",
            ));
        }
    }
    checked.write()
}

pub(crate) fn write_document_in_scope(
    path: &Path,
    doc: &DocumentMut,
    scope: SaveScope<'_>,
) -> Result<(), ConfigError> {
    checked_text_for_save(path, doc, scope)?.write()
}

/// Only this type can write: the checked bytes cannot be rebuilt after validation.
pub struct ValidatedSave {
    text: String,
    path: std::path::PathBuf,
    config: Config,
}

impl ValidatedSave {
    pub(crate) fn into_text(self) -> String {
        self.text
    }

    /// Exact checked bytes, suitable for a preview without reserializing the config.
    pub fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn revalidate(self, scope: SaveScope<'_>) -> Result<Self, ConfigError> {
        checked_text_for_save_text(&self.path, self.text, scope)
    }

    /// Effective unresolved configuration composed from these exact bytes.
    pub const fn config(&self) -> &Config {
        &self.config
    }

    /// # Errors
    /// Returns an I/O error without leaving a temporary file created by this write.
    pub fn write(self) -> Result<(), ConfigError> {
        let path = &self.path;
        let mut temporary_path = path.as_os_str().to_os_string();
        temporary_path.push(".tmp");
        let temporary_path = Path::new(&temporary_path);
        // Never overwrite an existing temporary file (including symlinks).
        let mut temporary = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(temporary_path)?;
        let result = (|| {
            temporary.write_all(self.text.as_bytes())?;
            #[cfg(unix)]
            temporary.sync_all()?;
            drop(temporary);
            std::fs::rename(temporary_path, path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(temporary_path);
        }
        result.map_err(Into::into)
    }
}

pub(crate) fn checked_text_for_save(
    path: &Path,
    doc: &DocumentMut,
    scope: SaveScope<'_>,
) -> Result<ValidatedSave, ConfigError> {
    checked_text_for_save_text(path, doc.to_string(), scope)
}

pub(crate) fn checked_text_for_save_text(
    path: &Path,
    text: String,
    scope: SaveScope<'_>,
) -> Result<ValidatedSave, ConfigError> {
    // All library save paths preserve the local executable allowlist, including
    // deletion by omission in a future full-document save. Caller serializes
    // this read/compare/write together with its revision check.
    let previous = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    checked_text_beside_previous(path, &previous, text, scope)
}

/// Like [`checked_text_for_save_text`], with the text the file held given by the caller: the
/// file at `path` is not read again, so a save that read it once (and holds that read
/// against its revision) checks exactly the bytes it started from.
pub(crate) fn checked_text_beside_previous(
    path: &Path,
    previous: &str,
    text: String,
    scope: SaveScope<'_>,
) -> Result<ValidatedSave, ConfigError> {
    check_file_structure(&text)?;
    let config = checked_beside(previous, &text, |text| scope.compose(path, text))?;
    Ok(ValidatedSave {
        text,
        path: path.to_owned(),
        config,
    })
}

/// # Errors
/// The first check that fails: the file's structure, a change of the restart targets of
/// `previous`, or a model kind problem of the configuration composed from the document on
/// top of the built-in layer only.
pub fn checked_standalone_text(previous: &str, doc: &DocumentMut) -> Result<String, ConfigError> {
    let text = doc.to_string();
    check_file_structure(&text)?;
    checked_beside(previous, &text, Config::load_standalone_text)?;
    Ok(text)
}

fn checked_beside(
    previous: &str,
    text: &str,
    compose: impl FnOnce(&str) -> Result<Config, ConfigError>,
) -> Result<Config, ConfigError> {
    let targets = |text: &str| -> Result<toml::Value, ConfigError> {
        let doc: toml::Value = toml::from_str(text)
            .map_err(|e: toml::de::Error| ConfigError::Migration(e.to_string()))?;
        Ok(doc
            .get("core")
            .and_then(|v| v.get("restart"))
            .and_then(|v| v.get("targets"))
            .cloned()
            .unwrap_or_else(|| toml::Value::Table(Default::default())))
    };
    if targets(previous)? != targets(text)? {
        return Err(invalid_field(
            "core.restart.targets",
            "restart targets may only be changed in local config files",
        ));
    }
    let config = compose(text)?;
    config
        .model_kind_problems()
        .into_iter()
        .next()
        .map_or(Ok(()), Err)?;
    Ok(config)
}

/// Validate file-local structure only. Cross-layer model registrations and chains
/// must be checked against the effective configuration at the save boundary.
pub(crate) fn check_file_structure(text: &str) -> Result<(), ConfigError> {
    let table = toml::from_str::<toml::value::Table>(text).map_err(|error| {
        ConfigError::Migration(format!("failed to parse config before saving: {error}"))
    })?;
    // The include list is an instruction to the loader: only its shape is checked here, and no
    // file it names is opened.
    let mut value = toml::Value::Table(table);
    crate::include::take_directive(&mut value)?;
    crate::types::github::take_key(&mut value);
    let checked = crate::migrate::run(value)?;
    crate::strict::validate_strict(&checked)?;
    let config: Config = checked.try_into().map_err(|error| {
        ConfigError::Migration(format!(
            "failed to deserialize config before saving: {error}"
        ))
    })?;
    config.core.restart.validate()?;
    config.self_improvement.validate()?;
    config.storage.validate()
}

pub(crate) fn invalid_field(path: &str, message: &str) -> ConfigError {
    ConfigError::InvalidField {
        path: path.to_owned(),
        message: message.to_owned(),
    }
}

pub(crate) fn normalized_models(input: &[ModelEntryConfig]) -> Vec<ModelEntryConfig> {
    let mut models: Vec<ModelEntryConfig> = Vec::new();
    for model in input {
        let id = model.id.trim();
        if id.is_empty() {
            continue;
        }
        if let Some(existing) = models.iter_mut().find(|entry| entry.id == id) {
            existing.enabled |= model.enabled;
        } else {
            models.push(ModelEntryConfig {
                id: id.into(),
                ..model.clone()
            });
        }
    }
    models
}

fn normalized_string_models(input: &[String]) -> Vec<&str> {
    let mut models = Vec::new();
    for model in input {
        let model = model.trim();
        if !model.is_empty() && !models.contains(&model) {
            models.push(model);
        }
    }
    models
}

/// The models the configuration `text` itself lists for provider `name`, read as TOML and
/// nothing else: no other setting is validated, so a file that is valid only together with
/// its included files still answers. `None` when the file has no such provider.
///
/// # Errors
/// The text is not TOML, or the provider's `models` is not a list of model entries.
pub fn provider_models_in_text(
    text: &str,
    name: &str,
) -> Result<Option<Vec<ModelEntryConfig>>, ConfigError> {
    use serde::Deserialize as _;
    let document: toml::Table = toml::from_str(text).map_err(|source| ConfigError::Parse {
        path: std::path::PathBuf::from("config.toml"),
        source,
    })?;
    let Some(profile) = document
        .get("providers")
        .and_then(toml::Value::as_table)
        .and_then(|providers| providers.get(name))
    else {
        return Ok(None);
    };
    let models_path = format!("providers.{name}.models");
    let Some(models) = profile.as_table().and_then(|profile| profile.get("models")) else {
        return Ok(None);
    };
    let toml::Value::Array(models) = models else {
        return Err(invalid_field(&models_path, "must be a list"));
    };
    models
        .iter()
        .enumerate()
        .map(|(index, model)| {
            ModelEntryConfig::deserialize(model.clone()).map_err(|error| {
                invalid_field(&format!("{models_path}[{index}]"), &error.to_string())
            })
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

#[cfg(test)]
mod restart_target_tests {
    use super::*;
    #[test]
    fn all_document_saves_preserve_file_local_targets_including_full_omission() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let initial = "[core.restart.targets.next]\npath='/local/core'\n";
        assert!(checked_text_for_save_text(&path, initial.into(), SaveScope::Standalone).is_err());
        std::fs::write(&path, initial).unwrap();
        for candidate in [
            "",
            "[core.restart.targets.next]\npath='/changed'\n",
            "[core.restart.targets.next]\npath='/local/core'\n[core.restart.targets.extra]\npath='/extra'\n",
        ] {
            assert!(
                checked_text_for_save_text(&path, candidate.into(), SaveScope::Standalone).is_err()
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), initial);
        }
        let candidate = format!("{initial}[core]\nidle_grace_secs=123\n");
        checked_text_for_save_text(&path, candidate.clone(), SaveScope::Standalone)
            .unwrap()
            .write()
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), candidate);
    }
}
