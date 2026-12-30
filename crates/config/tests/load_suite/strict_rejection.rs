//! 厳格な設定フィールド拒否の統合テスト。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use config::{
    ApiProtocolConfig, Config, ConfigError, CredentialRefConfig, LoadOptions, ProviderTypeConfig,
};

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("親ディレクトリを作成できる");
    }
    std::fs::write(path, content).expect("テストファイルを書き込める");
}

fn empty_user_dir(tmp: &tempfile::TempDir) -> PathBuf {
    tmp.path().join("user-empty")
}

fn env_vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

fn load_project(tmp: &tempfile::TempDir, content: &str) -> Result<Config, ConfigError> {
    let project = tmp.path().join("project");
    write_file(&project.join(".agents/evorch/config.toml"), content);
    Config::load_strict(&LoadOptions {
        user_config_dir: Some(project.join(".agents/evorch")),
        read_env: false,
        ..LoadOptions::default()
    })
}

fn assert_error_contains(result: Result<Config, ConfigError>, fragments: &[&str]) {
    let err = result.expect_err("不正な設定は拒否される");
    let msg = err.to_string();
    for fragment in fragments {
        assert!(msg.contains(fragment), "{fragment:?} not found in {msg:?}");
    }
}

fn assert_invalid_model(entry: &str, field: &str) {
    // Given: a malformed model entry in a real project config.
    let tmp = tempfile::tempdir().unwrap();
    let text = format!("[providers.foo]\nmodels = [{entry}]\n");
    // When
    let error = load_project(&tmp, &text).unwrap_err();
    // Then: strict validation reports the exact entry field, not a serde error.
    assert!(
        matches!(&error, ConfigError::InvalidField { path, .. }
        if path == &format!("providers.foo.models[0]{field}")),
        "{error}"
    );
}

#[test]
fn models_table_unknown_key_rejected() {
    assert_invalid_model("{ id = 'a', enabld = true }", ".enabld");
}

#[test]
fn models_table_non_string_id_rejected() {
    assert_invalid_model("{ id = 42, enabled = true }", ".id");
}

#[test]
fn models_table_non_bool_enabled_rejected() {
    assert_invalid_model("{ id = 'a', enabled = 'true' }", ".enabled");
}

#[test]
fn models_invalid_entry_shapes_rejected() {
    for (entry, field) in [
        ("42", ""),
        ("{ enabled = true }", ".id"),
        ("{ id = ' ', enabled = true }", ".id"),
        ("{ id = 'a' }", ".enabled"),
    ] {
        assert_invalid_model(entry, field);
    }
}

#[test]
fn models_mixed_form_accepted() {
    // Given
    let tmp = tempfile::tempdir().unwrap();
    // When
    let config = load_project(
        &tmp,
        "[providers.foo]\nmodels = ['a', { id = 'b', enabled = false }]\n",
    )
    .unwrap();
    // Then
    assert_eq!(
        config.providers["foo"].models,
        vec![
            config::types::provider::ModelEntryConfig::enabled("a"),
            config::types::provider::ModelEntryConfig {
                enabled: false,
                ..config::types::provider::ModelEntryConfig::enabled("b")
            },
        ]
    );
}

// Given: providers.foo に秘密値そのものを含む設定 / When: 読み込む
// Then: パスと安全な参照方法を含むエラーとして拒否される
#[test]
fn plaintext_api_key_rejected_with_path_and_remediation() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");

    // Given: 平文 API キーを含むプロジェクト設定
    let result = load_project(&tmp, "[providers.foo]\napi_key = \"sk-test\"\n");

    // When: 設定を読み込む
    let err = result.expect_err("平文 API キーは拒否される");
    println!("REJECT-ERROR: {err}");

    // Then: パスと remediation がエラーに含まれる
    let msg = err.to_string();
    assert!(msg.contains("providers.foo.api_key"));
    assert!(msg.contains("keyring"));
    assert!(msg.contains("env"));
    assert!(msg.contains("credential"));
}

// Given: providers.foo に秘密値らしい別名を含む設定 / When: 読み込む
// Then: 各キーがパス付きエラーとして拒否される
#[test]
fn credential_like_aliases_rejected() {
    for key in ["api-key", "token", "secret", "password", "credential_value"] {
        let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
        let content = format!("[providers.foo]\n{key} = \"x\"\n");

        // Given/When: 秘密値らしい別名を含む設定を読み込む
        let result = load_project(&tmp, &content);

        // Then: キーのパスと remediation がエラーに含まれる
        let path = format!("providers.foo.{key}");
        assert_error_contains(result, &[&path, "keyring", "var"]);
    }
}

// Given: providers.foo に credential の実値を含む未知キー / When: 読み込む
// Then: 診断にはキー名と remediation だけが含まれ、credential の実値は含まれない
#[test]
fn credential_error_never_contains_credential_value() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let sentinel = "SENTINEL-CRED-f31c9a2d";
    let msg = load_project(
        &tmp,
        &format!("[providers.foo]\napi_key = \"{sentinel}\"\n"),
    )
    .expect_err("credential の実値を含む設定は拒否される")
    .to_string();

    // When/Then: トップレベル診断に path と remediation は含まれるが実値は含まれない
    for fragment in [
        "providers.foo.api_key",
        "keyring",
        "env",
        "credential",
        "api_key",
    ] {
        assert!(msg.contains(fragment));
    }
    assert!(!msg.contains(sentinel));
}

// Given: Codex provider に平文 access_token を含む設定 / When: 読み込む
// Then: remediation を含むエラーとして拒否され、秘密値は診断に含まれない
#[test]
fn codex_plaintext_access_token_rejected_without_echoing_secret() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let sentinel = "SENTINEL-CODEX-ACCESS-TOKEN-e5";
    let msg = load_project(
        &tmp,
        &format!(
            "[providers.codex]\nprovider_type = \"openai-codex\"\naccess_token = \"{sentinel}\"\n"
        ),
    )
    .expect_err("Codex の平文 access_token は拒否される")
    .to_string();

    for fragment in [
        "providers.codex.access_token",
        "keyring",
        "env",
        "credential",
    ] {
        assert!(msg.contains(fragment));
    }
    assert!(!msg.contains(sentinel));
}

// Given: credential-like alias にそれぞれ異なる実値を含む設定 / When: 読み込む
// Then: 各診断は拒否とキー名を示すが、credential の実値を含まない
#[test]
fn credential_rejection_diagnostics_only_carry_key_names() {
    for (key, sentinel) in [
        ("api-key", "SENTINEL-KEY-a1"),
        ("token", "SENTINEL-TOKEN-b2"),
        ("secret", "SENTINEL-SECRET-c3"),
    ] {
        let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
        let content = format!("[providers.foo]\n{key} = \"{sentinel}\"\n");

        // When/Then: 診断にキー名と remediation は含まれるが、実値は含まれない
        let path = format!("providers.foo.{key}");
        let msg = load_project(&tmp, &content)
            .expect_err("credential-like key は拒否される")
            .to_string();
        for fragment in [&path, "keyring", "var"] {
            assert!(msg.contains(fragment));
        }
        assert!(!msg.contains(sentinel));
    }
}

// Given: strict-walk 対象の未知キーの値に credential らしい実値を含む設定 / When: 読み込む
// Then: strict-walk の診断は未知キーを示すが、値を含まない
#[test]
fn strict_walk_diagnostics_never_echo_unknown_value() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let sentinel = "SENTINEL-VALUE-d4";
    let msg = load_project(
        &tmp,
        &format!("[diagnostics]\nunknown_field = \"{sentinel}\"\n"),
    )
    .expect_err("未知キーを含む設定は拒否される")
    .to_string();

    // When/Then: unknown field の path は含まれるが、未知キーの値は含まれない
    for fragment in ["diagnostics.unknown_field", "unknown field"] {
        assert!(msg.contains(fragment));
    }
    assert!(!msg.contains(sentinel));
}

// Given: ルートセクション名の typo / When: 読み込む
// Then: typo のパスと unknown field を含むエラーになる
#[test]
fn root_typo_rejected_with_path() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    assert_error_contains(
        load_project(&tmp, "[diagnotics]\nlog_level = \"debug\"\n"),
        &["diagnotics", "unknown field"],
    );
}

// Given: diagnostics 内のフィールド名 typo / When: 読み込む
// Then: typo の完全なパスを含むエラーになる
#[test]
fn nested_typo_rejected_with_path() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    assert_error_contains(
        load_project(&tmp, "[diagnostics]\nlog_lvl = \"debug\"\n"),
        &["diagnostics.log_lvl"],
    );
}

#[test]
fn self_improvement_unknown_key_is_rejected_with_full_path() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    assert_error_contains(
        load_project(&tmp, "[self_improvement]\nenabld = true\n"),
        &["self_improvement.enabld", "unknown field"],
    );
}

#[test]
fn rejecting_unknown_sandbox_key_still_rejects_but_accepts_escalation_fields() {
    // Given: a sandbox section containing only the supported escalation fields.
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let accepted = load_project(
        &tmp,
        "[sandbox]\nescalation_approval = \"user\"\nescalate_to_user_on_deny = true\n",
    )
    .expect("エスカレーション設定は受理される");

    // When: loading a sandbox section with a typo instead.
    let rejected = load_project(&tmp, "[sandbox]\nescalation_aproval = \"user\"\n");

    // Then: supported fields load and the unknown field is still rejected.
    assert_eq!(
        accepted.sandbox.escalation_approval,
        config::EscalationApproval::User
    );
    assert!(accepted.sandbox.escalate_to_user_on_deny);
    assert_error_contains(rejected, &["sandbox.escalation_aproval", "unknown field"]);
}

// Given: provider の未知の非秘密フィールド / When: 読み込む
// Then: unknown field エラーとして拒否される
#[test]
fn provider_unknown_noncredential_key_rejected() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    assert_error_contains(
        load_project(&tmp, "[providers.foo]\ntimeout = 5\n"),
        &["providers.foo.timeout", "unknown field"],
    );
}

// Given: credential variant に余分なキーを含む設定 / When: 読み込む
// Then: variant 内の余分なキーがパス付きで拒否される
#[test]
fn credential_variant_extra_keys_rejected_via_load() {
    let keyring = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    assert_error_contains(
        load_project(
            &keyring,
            "[providers.foo]\ncredential = { type = \"keyring\", service = \"s\", account = \"a\", token = \"x\" }\n",
        ),
        &["providers.foo.credential.token"],
    );

    let env = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    assert_error_contains(
        load_project(
            &env,
            "[providers.foo]\ncredential = { type = \"env\", var = \"V\", api_key = \"y\" }\n",
        ),
        &["providers.foo.credential.api_key"],
    );
}

// Given: 完全な keyring プロファイル / When: 読み込む
// Then: keyring credential として正常に読み込める
#[test]
fn valid_keyring_profile_loads() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let config = load_project(
        &tmp,
        r#"version = 3

[providers.anthropic-main]
provider_type = "anthropic"
api_protocol = "anthropic-messages"
base_url = "https://api.anthropic.com"
credential = { type = "keyring", service = "evorch", account = "anthropic-main" }
models = ["claude-sonnet-4-5"]
default_model = "claude-sonnet-4-5"
"#,
    )
    .expect("有効な keyring プロファイルを読み込める");

    let profile = config
        .providers
        .get("anthropic-main")
        .expect("プロファイルが存在する");
    match &profile.credential {
        CredentialRefConfig::Keyring { service, account } => {
            assert_eq!(service, "evorch");
            assert_eq!(account, "anthropic-main");
        }
        CredentialRefConfig::Env { .. } => panic!("keyring credential を期待した"),
    }
    println!("PARSED-CONFIG: {config:?}");
}

// Given: 完全な env プロファイル / When: 読み込む
// Then: env credential として正常に読み込める
#[test]
fn valid_env_profile_loads() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let config = load_project(
        &tmp,
        "[providers.openrouter-main]\nprovider_type = \"openrouter\"\napi_protocol = \"openai-completions\"\ncredential = { type = \"env\", var = \"OPENROUTER_API_KEY\" }\n",
    )
    .expect("有効な env プロファイルを読み込める");

    let profile = config
        .providers
        .get("openrouter-main")
        .expect("プロファイルが存在する");
    match &profile.credential {
        CredentialRefConfig::Keyring { .. } => panic!("env credential を期待した"),
        CredentialRefConfig::Env { var } => assert_eq!(var, "OPENROUTER_API_KEY"),
    }
}

// Given: ドロップインに平文秘密値を含む設定 / When: 読み込む
// Then: パスと安全な参照方法を含むエラーになる
#[test]
fn dropin_source_secret_rejected() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let user = tmp.path().join("user");
    write_file(
        &user.join("config.toml"),
        "include = [\"config.d/*.toml\"]\n",
    );
    write_file(
        &user.join("config.d/50-secret.toml"),
        "[providers.foo]\napi_key = \"x\"\n",
    );
    assert_error_contains(
        Config::load(&LoadOptions {
            user_config_dir: Some(user),
            read_env: false,
            ..LoadOptions::default()
        }),
        &["providers.<name>", "keyring", "env", "credential"],
    );
}

// Given: 環境変数層に平文秘密値を含む設定 / When: 読み込む
// Then: providers.foo.api_key と keyring を含むエラーになる
#[test]
fn env_layer_secret_rejected() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    assert_error_contains(
        Config::load(&LoadOptions {
            user_config_dir: Some(empty_user_dir(&tmp)),
            read_env: true,
            env: Some(env_vars(&[("EVORCH_PROVIDERS__FOO__API_KEY", "x")])),
            ..LoadOptions::default()
        }),
        &["providers.foo.api_key", "keyring"],
    );
}

// Given: CLI 上書き層に平文秘密値を含む設定 / When: 読み込む
// Then: パスと安全な参照方法を含むエラーになる
#[test]
fn cli_override_secret_rejected() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let cli_overrides: toml::Value =
        toml::from_str("[providers.foo]\napi_key = \"x\"\n").expect("CLI 上書き TOML を解析できる");
    assert_error_contains(
        Config::load(&LoadOptions {
            user_config_dir: Some(empty_user_dir(&tmp)),
            cli_overrides: Some(cli_overrides),
            read_env: false,
            ..LoadOptions::default()
        }),
        &["providers.foo.api_key", "keyring", "env", "credential"],
    );
}

// Given: 移行対象の v1 ファイルに平文秘密値を含む設定 / When: 読み込む
// Then: 移行後も平文秘密値が拒否される
#[test]
fn v1_file_secret_rejected_after_migration() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    assert_error_contains(
        load_project(&tmp, "version = 1\n\n[providers.foo]\napi_key = \"x\"\n"),
        &["providers.foo.api_key", "keyring", "env", "credential"],
    );
}

// Given: パネルに任意のキーバインドを含む設定 / When: 読み込む
// Then: 任意のキーが許容される
#[test]
fn panel_keybinds_arbitrary_keys_allowed() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let config = load_project(&tmp, "[panel.keybinds]\nmy_custom_action = \"x\"\n")
        .expect("任意のキーバインドを読み込める");
    assert_eq!(
        config.panel.keybinds.get("my_custom_action"),
        Some(&"x".to_string())
    );
}

// Given: routing の候補に未知のキーを含む設定 / When: 読み込む
// Then: 候補のインデックス付きパスを含むエラーになる
#[test]
fn route_candidate_unknown_key_rejected() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    assert_error_contains(
        load_project(
            &tmp,
            "[[routing.routes.fast]]\nprofile = \"p\"\nweight = 3\n",
        ),
        &["routing.routes.fast[0].weight"],
    );
}

// Given: agents セクションに未知のキーを含む設定 / When: 読み込む
// Then: ロールバインディングまでの完全なパスを含むエラーになる
#[test]
fn agents_section_unknown_key_is_rejected_with_path() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    assert_error_contains(
        load_project(&tmp, "[agents.worker]\ntypo = \"x\"\n"),
        &["agents.worker.typo", "unknown field"],
    );
}

// Given: 廃止した generation.top_p をロール・名前付きロール・カテゴリに書いた設定
// When: 厳格に読み込む
// Then: いずれも top_p の完全なパスを含む unknown field として拒否される
#[test]
fn retired_generation_top_p_is_rejected_for_roles_and_categories() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    for table in [
        "agents.worker.generation",
        "agents.roles.planner.generation",
        "agents.worker.categories.quick.generation",
        "agents.reviewer.categories.plan-review.generation",
        "role_profiles.night.agents.worker.generation",
        "role_profiles.night.agents.roles.planner.generation",
        "role_profiles.night.agents.worker.categories.quick.generation",
    ] {
        assert_error_contains(
            load_project(&tmp, &format!("[{table}]\ntop_p = 0.9\n")),
            &[&format!("{table}.top_p"), "unknown field"],
        );
    }
}

// Given: agents カテゴリに未知のカテゴリ名と未知のキーを含む設定 / When: 読み込む
// Then: カテゴリ名とキーの完全なパスを含むエラーになる
#[test]
fn agents_category_unknown_name_is_rejected_with_path() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");

    // Given/When: 固定 6 カテゴリ以外のカテゴリ名を含む設定を読み込む
    let result = load_project(&tmp, "[agents.worker.categories.quicko]\npreset = \"p\"\n");

    // Then: カテゴリ名までの完全なパスを含むエラーになる
    assert_error_contains(result, &["agents.worker.categories.quicko"]);

    // Given/When: 正しいカテゴリ名の中に未知のキーを含む設定を読み込む
    let result = load_project(&tmp, "[agents.worker.categories.quick]\nweight = 0.5\n");

    // Then: キーまでの完全なパス (agents.worker.categories.quick.weight) を含むエラーになる
    assert_error_contains(result, &["agents.worker.categories.quick.weight"]);
}

#[test]
fn worker_category_config_accepts_public_and_internal_categories() {
    let tmp = tempfile::tempdir().expect("temporary directory");
    let names: Vec<_> = config::agent_categories::public_worker_categories()
        .map(|category| category.id.as_str())
        .chain(["lesson", "conversation"])
        .collect();
    let document = names
        .iter()
        .map(|name| {
            format!(
                "[agents.worker.categories.{name}]\nmodels = [{{ route = '{name}-model' }}]\n[[routing.routes.{name}-model]]\nprofile = 'p'\n"
            )
        })
        .collect::<String>();

    let config = load_project(&tmp, &document).expect("all worker category bindings are valid");

    assert_eq!(config.agents.worker.categories.len(), 9);
    for name in names {
        assert_eq!(
            config
                .agents
                .binding_for("worker", Some(name))
                .unwrap()
                .head_route(),
            format!("{name}-model")
        );
    }
    for name in ["lesson_review", "plan-review", "tool-execution", "unknown"] {
        let document =
            format!("[agents.worker.categories.{name}]\nmodels = [{{ route = 'invalid' }}]\n");
        let error = load_project(&tmp, &document).expect_err("not a worker category");
        assert!(matches!(error, ConfigError::InvalidField { path, .. }
            if path == format!("agents.worker.categories.{name}")));
    }
}

fn assert_uncategorized_role(role_path: &str, category: &str) {
    // Given: worker/reviewer 以外のロールにカテゴリを指定した設定。
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let document = format!("[{role_path}.categories.{category}]\npreset = 'p'\n");
    // When: 実際の設定ロード境界を通す。
    let error = load_project(&tmp, &document).expect_err("カテゴリ非対応ロールは拒否される");
    // Then: serde エラーではなく完全なパス付きの strict エラーになる。
    let expected_path = format!("{role_path}.categories");
    let display = error.to_string();
    assert!(display.contains(&expected_path), "{display}");
    assert!(
        display
            .contains("categories are only allowed on worker, reviewer, advisor and orchestrator"),
        "{display}"
    );
    assert!(matches!(error, ConfigError::InvalidField { path, .. } if path == expected_path));
}

#[test]
fn explorer_categories_are_rejected_with_uncategorized_role_path() {
    assert_uncategorized_role("agents.explorer", "quick");
}

#[test]
fn orchestrator_rejects_categories_not_belonging_to_it() {
    let tmp = tempfile::tempdir().expect("temporary directory");
    let error = load_project(
        &tmp,
        "[agents.orchestrator.categories.wide]\npreset = 'p'\n",
    )
    .expect_err("a worker category is not the orchestrator's");
    let ConfigError::InvalidField { path, message } = error else {
        panic!("expected InvalidField: {error:?}");
    };
    assert_eq!(path, "agents.orchestrator.categories.wide");
    assert_eq!(message, "unknown category, expected one of: intake");
}

#[test]
fn other_additional_roles_reject_categories_with_the_uncategorized_role_path() {
    for role in [
        "planner",
        "web_researcher",
        "evaluator",
        "multimodal_looker",
    ] {
        assert_uncategorized_role(&format!("agents.roles.{role}"), "quick");
    }
}

#[test]
fn advisor_categories_accept_their_own_names_and_reject_the_rest_with_valid_choices() {
    let tmp = tempfile::tempdir().unwrap();
    for name in ["requirements", "optimization"] {
        let document = format!(
            "[agents.roles.advisor.categories.{name}]\nmodels = [{{ route = '{name}-model' }}]\n[[routing.routes.{name}-model]]\nprofile = 'p'\n"
        );
        let config = load_project(&tmp, &document).expect("advisor category");
        assert_eq!(
            config
                .agents
                .binding_for("advisor", Some(name))
                .unwrap()
                .head_route(),
            format!("{name}-model")
        );
    }
    // 廃止した名前・他 role の名前・内部 category は別名にせず、有効な選択肢を返す。
    for name in [
        "deep",
        "high-reasoning",
        "wide",
        "plan-review",
        "tool-execution",
        "lesson_review",
        "unknown",
    ] {
        let document = format!("[agents.roles.advisor.categories.{name}]\npreset = 'p'\n");
        assert_error_contains(
            load_project(&tmp, &document),
            &[
                &format!("agents.roles.advisor.categories.{name}"),
                "expected one of: requirements, optimization",
            ],
        );
    }
}

#[test]
fn retired_worker_categories_are_rejected_with_valid_choices() {
    let tmp = tempfile::tempdir().unwrap();
    for name in ["deep", "high-reasoning"] {
        let document = format!("[agents.worker.categories.{name}]\npreset = 'p'\n");
        assert_error_contains(
            load_project(&tmp, &document),
            &[
                &format!("agents.worker.categories.{name}"),
                "expected one of: quick, wide, focused, module-fix, visual, writing, research",
            ],
        );
    }
}

#[test]
fn reviewer_categories_accept_own_names_and_reject_worker_names() {
    let tmp = tempfile::tempdir().unwrap();
    for name in ["plan-review", "tool-execution", "lesson_review"] {
        let document = format!(
            "[agents.reviewer.categories.{name}]\nmodels = [{{ route = '{name}-model' }}]\n[[routing.routes.{name}-model]]\nprofile = 'p'\n"
        );
        let config = load_project(&tmp, &document).expect("reviewer category");
        assert_eq!(
            config
                .agents
                .binding_for("reviewer", Some(name))
                .unwrap()
                .head_route(),
            format!("{name}-model")
        );
    }
    for name in ["quick", "lesson", "plan", "unknown"] {
        let document = format!("[agents.reviewer.categories.{name}]\npreset = 'p'\n");
        assert_error_contains(
            load_project(&tmp, &document),
            &[
                &format!("agents.reviewer.categories.{name}"),
                "expected one of: plan-review, tool-execution, lesson_review",
            ],
        );
    }
    for (suffix, field) in [("", "typo"), (".generation", "seed")] {
        let document = format!("[agents.reviewer.categories.plan-review{suffix}]\n{field} = 42\n");
        assert_error_contains(
            load_project(&tmp, &document),
            &[
                &format!("agents.reviewer.categories.plan-review{suffix}.{field}"),
                "unknown field",
            ],
        );
    }
}

// Given: openai-compatible の sugar 形式 (type エイリアス + api_key_env) / When: 読み込む
// Then: 正規化された OpenAiCompatible + env credential として受理される
#[test]
fn openai_compatible_sugar_form_accepted() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let config = load_project(
        &tmp,
        r#"version = 3

[providers.local]
type = "openai-compatible"
base_url = "http://127.0.0.1:8080/v1"
api_key_env = "LOCAL_API_KEY"
models = ["local-model"]
default_model = "local-model"
"#,
    )
    .expect("openai-compatible の sugar 形式を読み込める");

    let profile = config
        .providers
        .get("local")
        .expect("プロファイルが存在する");
    assert_eq!(profile.provider_type, ProviderTypeConfig::OpenAiCompatible);
    assert_eq!(profile.api_protocol, ApiProtocolConfig::OpenAiCompletions);
    match &profile.credential {
        CredentialRefConfig::Env { var } => assert_eq!(var, "LOCAL_API_KEY"),
        CredentialRefConfig::Keyring { .. } => panic!("env credential を期待した"),
    }
    assert_eq!(profile.base_url, "http://127.0.0.1:8080/v1");
    assert_eq!(profile.models, ["local-model"]);
    assert_eq!(profile.default_model, "local-model");
}

// Given: api_key_env と credential の併用 / When: 読み込む
// Then: providers.<name>.api_key_env をパスに含むエラーになる
#[test]
fn api_key_env_with_credential_rejected_with_path() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let result = load_project(
        &tmp,
        r#"[providers.local]
type = "openai-compatible"
base_url = "http://127.0.0.1:8080/v1"
api_key_env = "LOCAL_API_KEY"
credential = { type = "env", var = "OTHER_KEY" }
models = ["local-model"]
default_model = "local-model"
"#,
    );

    assert_error_contains(
        result,
        &[
            "providers.local.api_key_env",
            "mutually exclusive with `credential`",
        ],
    );
}

// Given: 空の api_key_env / When: 読み込む
// Then: providers.<name>.api_key_env をパスに含むエラーになる
#[test]
fn api_key_env_empty_rejected_with_path() {
    for var in ["", "   "] {
        let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
        let content = format!(
            "[providers.local]\ntype = \"openai-compatible\"\nbase_url = \"http://127.0.0.1:8080/v1\"\napi_key_env = \"{var}\"\nmodels = [\"local-model\"]\ndefault_model = \"local-model\"\n"
        );

        assert_error_contains(
            load_project(&tmp, &content),
            &["providers.local.api_key_env", "non-empty"],
        );
    }
}

// Given: sugar 形式に未知キーを混在させる / When: 読み込む
// Then: sugar が受理可能でも未知キーは拒否される
#[test]
fn provider_unknown_key_alongside_sugar_rejected() {
    let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    assert_error_contains(
        load_project(
            &tmp,
            r#"[providers.local]
type = "openai-compatible"
api_key_env = "LOCAL_API_KEY"
base_url = "http://127.0.0.1:8080/v1"
models = ["local-model"]
default_model = "local-model"
typo_field = true
"#,
        ),
        &["providers.local.typo_field", "unknown field"],
    );
}

// Given: ADR 0024 で導入され ADR 0045 で廃止された旧プロセス間所有権の [ownership] セクション
// When: strict / 通常のどちらで読み込む
// Then: 黙って無視せず、セクションごとの削除が必要だと path 付きで伝えて拒否する
#[test]
fn removed_ownership_section_is_refused_with_a_removal_instruction() {
    for text in [
        "[ownership]\nheartbeat_ms = 100\nlease_ms = 500\ngrace_ms = 1000\n",
        "[ownership]\n",
    ] {
        let tmp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
        let user = tmp.path().join("user");
        write_file(&user.join("config.toml"), text);
        let opts = LoadOptions {
            user_config_dir: Some(user),
            read_env: false,
            ..Default::default()
        };

        for load in [Config::load, Config::load_strict] {
            assert_error_contains(load(&opts), &["ownership", "delete", "[ownership]"]);
        }
    }
}

#[test]
fn max_concurrent_requests_accepts_positive_integers_and_defaults_to_unlimited() {
    // Given: one profile with a limit and one without
    let tmp = tempfile::tempdir().unwrap();
    let text = "[providers.limited]\nmax_concurrent_requests = 2\n[providers.free]\n";

    // When: the config is loaded strictly
    let config = load_project(&tmp, text).unwrap();

    // Then: only the explicit profile is limited
    assert_eq!(
        config.providers["limited"]
            .max_concurrent_requests
            .map(std::num::NonZeroU32::get),
        Some(2)
    );
    assert_eq!(config.providers["free"].max_concurrent_requests, None);
}

#[test]
fn max_concurrent_requests_rejects_values_that_are_not_positive_u32() {
    for value in ["0", "-1", "1.5", "\"2\"", "4294967296", "true"] {
        // Given: an invalid limit
        let tmp = tempfile::tempdir().unwrap();
        let text = format!("[providers.foo]\nmax_concurrent_requests = {value}\n");

        // When / Then: both loaders refuse it
        let result = load_project(&tmp, &text);
        assert!(result.is_err(), "{value} must be rejected");
    }
}

#[test]
fn stop_rules_accept_their_ranges_and_default_to_none() {
    // Given: profiles at the edges of the rules, and one without
    let tmp = tempfile::tempdir().unwrap();
    let text = "[providers.low]\nstop_at_quota_used_percent = 1\nstop_below_balance_usd = 0\n\
[providers.high]\nstop_at_quota_used_percent = 100\nstop_below_balance_usd = 250\n\
[providers.free]\n";

    // When: the config is loaded strictly
    let config = load_project(&tmp, text).unwrap();

    // Then: the rules are read as written and an absent rule is none
    let rules = |name: &str| {
        let profile = &config.providers[name];
        (
            profile.stop_at_quota_used_percent,
            profile.stop_below_balance_usd,
            profile.has_stop_rule(),
        )
    };
    assert_eq!(rules("low"), (Some(1), Some(0), true));
    assert_eq!(rules("high"), (Some(100), Some(250), true));
    assert_eq!(rules("free"), (None, None, false));
}

#[test]
fn stop_rules_reject_values_out_of_range_with_the_key_named() {
    for (text, key) in [
        (
            "stop_at_quota_used_percent = 0",
            "stop_at_quota_used_percent",
        ),
        (
            "stop_at_quota_used_percent = 101",
            "stop_at_quota_used_percent",
        ),
        (
            "stop_at_quota_used_percent = 256",
            "stop_at_quota_used_percent",
        ),
        (
            "stop_at_quota_used_percent = -1",
            "stop_at_quota_used_percent",
        ),
        (
            "stop_at_quota_used_percent = 90.5",
            "stop_at_quota_used_percent",
        ),
        ("stop_below_balance_usd = -1", "stop_below_balance_usd"),
        ("stop_below_balance_usd = 2.5", "stop_below_balance_usd"),
        ("stop_below_balance_usd = \"5\"", "stop_below_balance_usd"),
    ] {
        // Given: an invalid rule
        let tmp = tempfile::tempdir().unwrap();
        let text = format!("[providers.foo]\n{text}\n");

        // When / Then: the loader refuses it and the message names the key
        let error = load_project(&tmp, &text).expect_err(&text).to_string();
        assert!(error.contains(key), "{text}: {error}");
    }
}

#[test]
fn a_chain_entry_says_what_it_does_when_unavailable_and_a_wrong_word_is_rejected() {
    // Given: a chain of one stage that waits (spelled out), one that moves on, and one that says nothing
    let tmp = tempfile::tempdir().unwrap();
    let text = "[routing.routes]\na = [{ profile = 'p' }]\nb = [{ profile = 'p' }]\nc = [{ profile = 'p' }]\n[agents.worker]\nmodels = [\
{ route = \"a\", when_unavailable = \"next-pool\" }, \
{ route = \"b\", when_unavailable = \"wait\" }, \
{ route = \"c\" }]\n";

    // When: the config is loaded strictly
    let config = load_project(&tmp, text).unwrap();

    // Then: the words are read, and the default is to wait
    let stages: Vec<_> = config
        .agents
        .worker
        .base
        .models
        .iter()
        .map(|entry| entry.when_unavailable)
        .collect();
    assert_eq!(
        stages,
        [
            config::ChainWhenUnavailable::NextPool,
            config::ChainWhenUnavailable::Wait,
            config::ChainWhenUnavailable::Wait,
        ]
    );

    // And: another word is refused
    let tmp = tempfile::tempdir().unwrap();
    let bad = "[routing.routes]\na = [{ profile = 'p' }]\n[agents.worker]\nmodels = [{ route = \"a\", when_unavailable = \"skip\" }]\n";
    assert!(load_project(&tmp, bad).is_err());
}
