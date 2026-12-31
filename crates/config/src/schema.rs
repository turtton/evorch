//! 設定型から JSON Schema を生成します。

use crate::types::Config;
use crate::types::github::GithubFileSchema;

/// 現行の [`Config`] に対応する整形済み JSON Schema を返す。
///
/// # Panics
///
/// `schemars` が生成するスキーマは常に JSON 直列化可能であるため、直列化失敗は
/// 到達不能として扱う。
pub fn json_schema() -> String {
    let mut schema = schemars::schema_for!(Config);
    // `include` belongs to the file, not to the effective configuration: it is only here.
    if let Some(properties) = schema
        .ensure_object()
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
    {
        // `[github]` is read from the main file's text, not into the effective configuration.
        properties.insert("github".to_owned(), github_schema());
        properties.insert(
            "include".to_owned(),
            serde_json::json!({
                "description": "Further user files merged after this one, in list order (a later file wins). Only the user config.toml may have it; an included file may not. A relative path is relative to this file's directory; an absolute path and a leading ~/ are accepted. Only the file name may be a pattern (* and ?). Files not listed here, including a config.d directory, are not read.",
                "type": "array",
                "items": { "type": "string" }
            }),
        );
    }
    serde_json::to_string_pretty(&schema)
        .expect("schemars が生成した Config schema は JSON として直列化可能")
}

/// The schema of `[github]` with no reference of its own, so it resolves from the root schema.
fn github_schema() -> serde_json::Value {
    let mut settings = schemars::generate::SchemaSettings::default();
    settings.inline_subschemas = true;
    let mut schema = settings
        .into_generator()
        .into_root_schema_for::<GithubFileSchema>();
    let object = schema.ensure_object();
    object.remove("$schema");
    object.remove("title");
    schema.to_value()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: Config から生成した JSON Schema / When: serde_json でパースする
    // Then: 有効な JSON として読み取れる
    #[test]
    fn json_schema_parses_as_valid_json() {
        let schema = json_schema();

        let parsed: serde_json::Value =
            serde_json::from_str(&schema).expect("生成した schema は有効な JSON");

        assert!(parsed.is_object());
    }

    // Given: Config から生成した JSON Schema / When: ProviderType の列挙値を調べる
    // Then: anthropic と openai-compatible を含む
    #[test]
    fn json_schema_contains_provider_type_enum_values() {
        let schema = json_schema();

        assert!(schema.contains("\"anthropic\""));
        assert!(schema.contains("\"openai-compatible\""));
    }
}
