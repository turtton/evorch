//! 公開済みの versioned JSON Schema artifact の整合を検証します。
//!
//! `Config` の `CURRENT_VERSION` と artifact ファイル名の v{n} がずれた場合や、
//! checked-in artifact が生成器出力から drift した場合にこのテストが失敗します。

use std::path::PathBuf;

use config::CURRENT_VERSION;

/// docs/config 配下の versioned schema artifact のパスを返す。
fn artifact_path() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
        .join("../../docs/config")
        .join(format!("evorch-config-v{CURRENT_VERSION}.schema.json"))
}

// Given: CURRENT_VERSION に対応する versioned artifact / When: 存在を確認する
// Then: artifact が checked-in されている
// (version bump 時は artifact の rename と再生成が必要であることをここで検知する)
#[test]
fn versioned_artifact_exists_for_current_version() {
    let path = artifact_path();

    assert!(
        path.is_file(),
        "versioned artifact が存在しない: {} (Config CURRENT_VERSION={CURRENT_VERSION})。\
         version bump 時は新しい v{{n}} 名で artifact を追加する \
         (cargo run -p config --example dump_schema -- <path>)",
        path.display()
    );
}

// Given: checked-in 済みの artifact / When: 生成器の出力と比較する
// Then: byte-identical である (再生成 command 以外の手編集を検知する)
#[test]
fn checked_in_artifact_matches_generated_schema() {
    let path = artifact_path();
    let checked_in = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("artifact を読み取れない: {}: {e}", path.display()));

    let checked_in: serde_json::Value =
        serde_json::from_str(&checked_in).expect("artifact は有効な JSON");
    let generated: serde_json::Value =
        serde_json::from_str(&config::json_schema()).expect("生成 schema は有効な JSON");

    assert_eq!(
        checked_in,
        generated,
        "artifact が生成器出力と一致しない (drift)。\
         再生成: cargo run -p config --example dump_schema -- {}",
        path.display()
    );
}

// Given: 生成した JSON Schema / When: draft 2020-12 の meta-schema で検証する
// Then: 有効な JSON Schema として受理される
#[test]
fn generated_schema_is_valid_json_schema() {
    let value: serde_json::Value =
        serde_json::from_str(&config::json_schema()).expect("生成 schema は有効な JSON");

    jsonschema::meta::validate(&value).expect("生成 schema は meta-schema に対して有効");
}

#[test]
fn restart_resolver_schema_allows_only_complete_exclusive_target_shapes() {
    use serde_json::json;
    let schema: serde_json::Value = serde_json::from_str(&config::json_schema()).unwrap();
    let validate = jsonschema::validator_for(&schema["$defs"]["RestartTargetConfig"]).unwrap();
    let fixed = json!({"path": "/bin/core"});
    let mut command = json!({
        "argv": ["/bin/nix", "build"],
        "result_suffix": "bin/core",
        "resolve_timeout_secs": 3600,
    });
    assert!(validate.is_valid(&fixed));
    assert!(validate.is_valid(&command));
    command["path"] = fixed["path"].clone();
    assert!(!validate.is_valid(&command));
    command.as_object_mut().unwrap().remove("path");
    command["resolve_timeout_secs"] = json!(3601);
    assert!(!validate.is_valid(&command));
    command
        .as_object_mut()
        .unwrap()
        .remove("resolve_timeout_secs");
    assert!(!validate.is_valid(&command));
}

// Given: 生成した JSON Schema / When: 必須セクションの有無を確認する
// Then: version/providers/routing/panel/diagnostics/permissions/metrics を含む
#[test]
fn generated_schema_covers_all_config_sections() {
    let schema: serde_json::Value =
        serde_json::from_str(&config::json_schema()).expect("valid JSON schema");
    let properties = schema["properties"].as_object().expect("root properties");

    for section in [
        "version",
        "providers",
        "agents",
        "routing",
        "panel",
        "diagnostics",
        "permissions",
        "metrics",
        "self_improvement",
        "sandbox",
    ] {
        assert!(
            properties.contains_key(section),
            "生成 schema に {section} が含まれない"
        );
    }
}

fn holds_ref(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(object) => {
            object.contains_key("$ref") || object.values().any(holds_ref)
        }
        serde_json::Value::Array(items) => items.iter().any(holds_ref),
        _ => false,
    }
}

// Given: the generated schema / When: `[github]` is looked up from its root
// Then: the subtree resolves without any reference, down to a binding's repositories
#[test]
fn github_schema_is_inline_and_resolvable_from_root() {
    let schema: serde_json::Value =
        serde_json::from_str(&config::json_schema()).expect("valid JSON schema");
    let github = &schema["properties"]["github"];
    assert!(github.is_object());
    assert!(!holds_ref(github), "{github}");
    assert!(
        github["properties"]["bindings"]["additionalProperties"]["properties"]["repos"].is_object(),
        "{github}"
    );

    let validator = jsonschema::validator_for(&schema).expect("usable schema");
    let binding = serde_json::json!({ "project_root": "/work/app", "repos": ["octo/app"] });
    let document = |binding: &serde_json::Value| serde_json::json!({ "github": { "bindings": { "app": binding } } });
    assert!(validator.is_valid(&document(&binding)));
    let mut unknown = binding.clone();
    unknown["surprise"] = serde_json::json!(1);
    assert!(!validator.is_valid(&document(&unknown)));
}

// Given: the generated editor catalog / When: its root keys are listed
// Then: `github` is not offered
#[test]
fn editor_catalog_leaves_out_github() {
    let catalog: serde_json::Value =
        serde_json::from_str(&config::editor_catalog_json()).expect("catalog is JSON");
    assert!(
        !catalog_keys(&catalog, &[])
            .iter()
            .any(|key| key == "github")
    );
}

/// GUI が同梱する補完カタログのパス。
fn editor_catalog_path() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
        .join("../gui/assets/config-editor-catalog.json")
}

/// カタログを `path` の順にたどった節点を返す。`*` は任意名の子、`[]` は配列の要素。
fn catalog_node(catalog: &serde_json::Value, path: &[&str]) -> serde_json::Value {
    let nodes = catalog["nodes"].as_array().expect("nodes");
    let mut node = &nodes[catalog["root"].as_u64().expect("root") as usize];
    for segment in path {
        let next = match *segment {
            "*" => &node["any"],
            "[]" => &node["item"],
            name => &node["keys"][name],
        };
        node = &nodes[next
            .as_u64()
            .unwrap_or_else(|| panic!("カタログに {segment} がない: {path:?}"))
            as usize];
    }
    node.clone()
}

fn catalog_keys(catalog: &serde_json::Value, path: &[&str]) -> Vec<String> {
    catalog_node(catalog, path)["keys"]
        .as_object()
        .map(|keys| keys.keys().cloned().collect())
        .unwrap_or_default()
}

// Given: 現行型から生成した補完カタログ / When: GUI の同梱物と比べる
// Then: 一致する (再生成 command 以外の手編集や schema との drift を検知する)
#[test]
fn checked_in_editor_catalog_matches_generated_catalog() {
    let path = editor_catalog_path();
    let checked_in = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("補完カタログを読み取れない: {}: {e}", path.display()));

    assert!(
        checked_in == config::editor_catalog_json(),
        "補完カタログが生成器出力と一致しない (drift)。\
         再生成: cargo run -p config --example dump_editor_catalog -- {}",
        path.display()
    );
}

// Given: 生成した補完カタログ / When: 代表的な経路の候補を調べる
// Then: ルート・入れ子・任意名・配列の下で期待どおりの名前が並ぶ
#[test]
fn editor_catalog_lists_expected_names_by_context() {
    let catalog: serde_json::Value =
        serde_json::from_str(&config::editor_catalog_json()).expect("カタログは JSON");

    let root = catalog_keys(&catalog, &[]);
    for section in ["diagnostics", "providers", "routing", "core", "version"] {
        assert!(root.iter().any(|name| name == section), "root に {section}");
    }
    assert_eq!(
        catalog_keys(&catalog, &["diagnostics"]),
        [
            "log_dir",
            "log_level",
            "persistence",
            "retain_terminal_task_progress"
        ]
    );
    let profile = catalog_keys(&catalog, &["providers", "*"]);
    for key in ["api_protocol", "base_url", "default_model", "models"] {
        assert!(profile.iter().any(|name| name == key), "profile に {key}");
    }
    assert!(catalog_node(&catalog, &["providers"])["keys"].is_null());
    assert_eq!(
        catalog_keys(&catalog, &["routing", "routes", "*", "[]"]),
        ["auto", "daybreak", "model", "profile", "speed"]
    );
    assert_eq!(
        catalog_keys(&catalog, &["providers", "*", "models", "[]"])
            .first()
            .map(String::as_str),
        Some("cache_read_price")
    );
}

// Given: 生成した補完カタログ / When: 値の候補を調べる
// Then: boolean と文字列 enum だけが候補になり、説明文だけの文字列型には候補がない
#[test]
fn editor_catalog_offers_only_boolean_and_enum_values() {
    let catalog: serde_json::Value =
        serde_json::from_str(&config::editor_catalog_json()).expect("カタログは JSON");

    assert_eq!(
        catalog_node(&catalog, &["diagnostics", "persistence"])["strings"],
        serde_json::json!(["off", "warnings", "all"])
    );
    assert_eq!(
        catalog_node(&catalog, &["metrics", "enabled"])["bool"],
        serde_json::json!(true)
    );
    assert_eq!(
        catalog_node(&catalog, &["providers", "*", "show_quota"])["bool"],
        serde_json::json!(true)
    );
    let log_level = catalog_node(&catalog, &["diagnostics", "log_level"]);
    assert!(log_level["strings"].is_null() && log_level["bool"].is_null());
    let model = catalog_node(&catalog, &["routing", "routes", "*", "[]", "model"]);
    assert!(model["strings"].is_null(), "モデル名は候補にしない");
}

// Given: 生成した補完カタログ / When: core.restart を調べる
// Then: targets とその配下は含まれず、隣の timeout_secs と update_hold_secs は含まれる
#[test]
fn editor_catalog_leaves_out_restart_targets_only() {
    let catalog: serde_json::Value =
        serde_json::from_str(&config::editor_catalog_json()).expect("カタログは JSON");

    assert_eq!(
        catalog_keys(&catalog, &["core", "restart"]),
        ["timeout_secs", "update_hold_secs"]
    );
    assert_eq!(
        catalog_keys(&catalog, &["core"]),
        ["idle_grace_secs", "restart"]
    );
}
