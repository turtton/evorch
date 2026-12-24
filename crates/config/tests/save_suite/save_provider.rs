//! プロバイダ書き戻しの fail-closed 契約。

use config::types::provider::ModelEntryConfig;
use std::path::Path;

use config::{
    ApiProtocolConfig, Config, ConfigError, CredentialRefConfig, LoadOptions,
    OpenAiCompatibleProviderInput, ProviderTypeConfig, save_openai_compatible_provider,
    validate_openai_compatible_provider_input,
};

fn input() -> OpenAiCompatibleProviderInput {
    OpenAiCompatibleProviderInput {
        name: "local".into(),
        provider_type: config::ProviderTypeConfig::OpenAiCompatible,
        base_url: " http://localhost:11434/v1 ".into(),
        credential: config::ProviderCredentialInput::Env {
            var: "LOCAL_API_KEY".into(),
        },
        models: vec![
            ModelEntryConfig::enabled(" model-a "),
            ModelEntryConfig::enabled(""),
            ModelEntryConfig::enabled("model-b"),
            ModelEntryConfig::enabled("model-a"),
        ],
        default_model: "model-a".into(),
        excluded_models: vec![],
    }
}

#[test]
fn save_writes_keyring_credential_inline_table_and_omits_api_key_env() {
    // Given
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".agents/evorch")).expect("config directory");
    let mut candidate = input();
    candidate.name = "openai-compat".into();
    candidate.credential = config::ProviderCredentialInput::Keyring {
        service: "evorch".into(),
        account: "openai-compat".into(),
    };
    // When
    save_openai_compatible_provider(&tmp.path().join(".agents/evorch/config.toml"), &candidate)
        .unwrap();
    // Then
    let text = std::fs::read_to_string(tmp.path().join(".agents/evorch/config.toml")).unwrap();
    assert!(text.contains("credential = {"));
    assert!(!text.contains("api_key_env"));
    assert_eq!(
        load(tmp.path()).providers["openai-compat"].credential,
        CredentialRefConfig::Keyring {
            service: "evorch".into(),
            account: "openai-compat".into()
        }
    );
}

#[test]
fn save_replacing_env_profile_with_keyring_drops_api_key_env() {
    // Given
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("evorch.toml");
    let mut candidate = input();
    save_openai_compatible_provider(&path, &candidate).unwrap();
    candidate.credential = config::ProviderCredentialInput::Keyring {
        service: "evorch".into(),
        account: "local".into(),
    };
    // When
    save_openai_compatible_provider(&path, &candidate).unwrap();
    // Then
    assert!(
        !std::fs::read_to_string(path)
            .unwrap()
            .contains("api_key_env")
    );
}

#[test]
fn validation_rejects_empty_keyring_account() {
    // Given
    let mut candidate = input();
    candidate.credential = config::ProviderCredentialInput::Keyring {
        service: "evorch".into(),
        account: String::new(),
    };
    // When
    let result = validate_openai_compatible_provider_input(&candidate);
    // Then
    assert_field(result, "providers.local.credential.account");
}

fn load(dir: &Path) -> Config {
    Config::load(&LoadOptions {
        user_config_dir: Some(dir.join(".agents/evorch")),
        read_env: false,
        ..LoadOptions::default()
    })
    .expect("保存結果を読み込める")
}

fn assert_field(result: Result<(), ConfigError>, expected: &str) {
    assert!(
        matches!(&result, Err(ConfigError::InvalidField { path, .. }) if path == expected),
        "expected InvalidField at {expected}, got {result:?}"
    );
}

#[test]
fn save_into_missing_file_creates_current_version_sugar_entry() {
    // Given: 設定ファイルがまだない
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".agents/evorch")).expect("config directory");
    let path = tmp.path().join(".agents/evorch/config.toml");
    // When: sugar 形式で保存する
    save_openai_compatible_provider(&path, &input()).expect("missing file save succeeds");
    // Then: 正規化した sugar が実際のロード経路で正規形になる
    let text = std::fs::read_to_string(path).unwrap();
    for fragment in [
        "version = 3",
        "[providers.local]",
        "type = \"openai-compatible\"",
        "api_key_env = \"LOCAL_API_KEY\"",
        "models = [\"model-a\", \"model-b\"]",
        "default_model = \"model-a\"",
    ] {
        assert!(text.contains(fragment), "missing {fragment}: {text}");
    }
    let config = load(tmp.path());
    let profile = &config.providers["local"];
    assert_eq!(profile.provider_type, ProviderTypeConfig::OpenAiCompatible);
    assert_eq!(
        profile.credential,
        CredentialRefConfig::Env {
            var: "LOCAL_API_KEY".into()
        }
    );
    assert_eq!(profile.api_protocol, ApiProtocolConfig::OpenAiCompletions);
    assert_eq!(profile.base_url, "http://localhost:11434/v1");
    assert_eq!(profile.models, ["model-a", "model-b"]);
}

#[test]
fn save_preserves_unrelated_tables_and_comments() {
    // Given: コメント・ルーティング・エージェント・既存の二つのプロファイル
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".agents/evorch")).expect("config directory");
    let path = tmp.path().join(".agents/evorch/config.toml");
    let original = "version = 3 # comment\n\n[routing]\nroutes = { fast = [{ profile = 'other' }] }\n\n[agents.worker]\nmodels = [{ route = 'fast' }]\n\n[providers.other]\nprovider_type = 'anthropic'\ncredential = { type = 'env', var = 'OTHER_KEY' } # keep\n\n[providers.third]\nprovider_type = 'openrouter'\n";
    std::fs::write(&path, original).unwrap();
    // When: 新しいプロファイルだけを追加する
    save_openai_compatible_provider(&path, &input()).expect("preserving save succeeds");
    // Then: 無関係な全バイトが保たれ、三つのプロファイルを読み込める
    assert!(std::fs::read_to_string(path).unwrap().starts_with(original));
    assert_eq!(load(tmp.path()).providers.len(), 3);
}

#[test]
fn save_same_name_profile_replaces_entry_and_drops_stale_credential() {
    // Given: 同名プロファイルに古いキーリング参照がある
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".agents/evorch")).expect("config directory");
    let path = tmp.path().join(".agents/evorch/config.toml");
    std::fs::write(&path, "version = 3\n[providers.local]\ncredential = { type = 'keyring', service = 'stale-service', account = 'old' }\n").unwrap();
    // When: 同名プロファイルを保存する
    save_openai_compatible_provider(&path, &input()).expect("replacement save succeeds");
    // Then: 古い参照が消え、指定された五つのキーだけになる
    let text = std::fs::read_to_string(path).unwrap();
    assert!(!text.contains("keyring"));
    assert!(!text.contains("stale-service"));
    assert_eq!(text.matches("[providers.local]").count(), 1);
    let table: toml::Value = toml::from_str(&text).unwrap();
    let keys: Vec<_> = table["providers"]["local"]
        .as_table()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        ["api_key_env", "base_url", "default_model", "models", "type"]
    );
    assert_eq!(load(tmp.path()).providers["local"].default_model, "model-a");
}

#[test]
fn save_rejects_plaintext_like_api_key_env_and_leaves_file_untouched() {
    for value in [
        "sk-abc123",
        "openai_key",
        "",
        "KEY WITH SPACE",
        "lowercase_key",
        "1_KEY",
    ] {
        for original in [None, Some("version = 3\n# untouched\n")] {
            // Given: 不正な環境変数名と、新規または既存ファイル
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("evorch.toml");
            if let Some(text) = original {
                std::fs::write(&path, text).unwrap();
            }
            let mut candidate = input();
            candidate.credential = config::ProviderCredentialInput::Env { var: value.into() };
            // When: 保存を要求する
            let result = save_openai_compatible_provider(&path, &candidate);
            // Then: フィールドエラーになりファイルは変更されない
            assert_field(result, "providers.local.api_key_env");
            assert_eq!(std::fs::read_to_string(path).ok().as_deref(), original);
        }
    }
}

#[test]
fn save_rejects_invalid_name_base_url_models_default_model() {
    for (field, value) in [
        ("name", "has space"),
        ("name", "dot.name"),
        ("name", ""),
        ("base_url", "api.example.com"),
        ("base_url", ""),
        ("models", ""),
        ("models", "   "),
        ("default_model", "missing"),
    ] {
        // Given: 一つのフィールドが不正で、読み取りもできないパス
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("missing-parent/evorch.toml");
        let mut candidate = input();
        match field {
            "name" => candidate.name = value.into(),
            "base_url" => candidate.base_url = value.into(),
            "models" => candidate.models = vec![ModelEntryConfig::enabled(value)],
            "default_model" => candidate.default_model = value.into(),
            _ => unreachable!(),
        }
        // When: 保存を要求する
        let result = save_openai_compatible_provider(&path, &candidate);
        // Then: I/O より先に入力エラーになる
        assert_field(result, &format!("providers.{}.{field}", candidate.name));
        assert!(!path.exists());
    }
}

#[test]
fn save_refuses_unsupported_version_file() {
    for version in [0, 1, 4] {
        // Given: 現行以外のバージョン
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("evorch.toml");
        let original = format!("version = {version}\n# untouched\n");
        std::fs::write(&path, &original).unwrap();
        // When: 保存を要求する
        let result = save_openai_compatible_provider(&path, &input());
        // Then: 移行せず拒否する
        assert!(
            matches!(result, Err(ConfigError::UnsupportedVersion { found, current: 3 }) if found == version),
            "expected UnsupportedVersion, got {result:?}"
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), original);
    }
}

#[test]
fn save_result_round_trips_through_config_load_stably() {
    // Given: 一度保存した設定
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".agents/evorch")).expect("config directory");
    let path = tmp.path().join(".agents/evorch/config.toml");
    save_openai_compatible_provider(&path, &input()).expect("initial save succeeds");
    let first = load(tmp.path());
    let bytes = std::fs::read(&path).unwrap();
    // When: 同じ入力で再保存する
    save_openai_compatible_provider(&path, &input()).expect("repeat save succeeds");
    // Then: ロード結果とファイル内容は変わらない
    assert_eq!(load(tmp.path()), first);
    assert_eq!(std::fs::read(path).unwrap(), bytes);
}

#[test]
fn save_rejects_invalid_existing_document_without_writing() {
    for original in [
        "[broken",
        "version = '2'\n",
        "version = -1\n",
        "version = 4294967296\n",
        "version = 3\nproviders = 5\n",
        "version = 3\n[providers.other]\napi_key = 'secret'\n",
        "version = 3\n[metrics]\nenabled = 'wrong-type'\n",
    ] {
        // Given: 不正 TOML・バージョン・既存設定
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("evorch.toml");
        std::fs::write(&path, original).unwrap();
        // When: 保存を要求する
        let result = save_openai_compatible_provider(&path, &input());
        // Then: 検証で拒否し、一時ファイルすら作らない
        assert!(matches!(
            result,
            Err(ConfigError::InvalidField { .. }
                | ConfigError::Parse { .. }
                | ConfigError::Migration(_))
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(!tmp.path().join("evorch.toml.tmp").exists());
    }
}

#[test]
fn validation_reports_first_invalid_field_in_order() {
    // Given: 全フィールドが不正
    let mut candidate = OpenAiCompatibleProviderInput {
        name: String::new(),
        provider_type: config::ProviderTypeConfig::OpenAiCompatible,
        base_url: String::new(),
        credential: config::ProviderCredentialInput::Env { var: String::new() },
        models: vec![],
        excluded_models: vec![],
        default_model: String::new(),
    };
    for field in ["name", "base_url", "api_key_env", "models", "default_model"] {
        // When: 先頭の不正フィールドを検証する
        let result = validate_openai_compatible_provider_input(&candidate);
        // Then: 仕様順に一つだけ報告される
        assert_field(result, &format!("providers.{}.{field}", candidate.name));
        match field {
            "name" => candidate.name = "Local_1-test".into(),
            "base_url" => candidate.base_url = "https://example.com".into(),
            "api_key_env" => {
                candidate.credential = config::ProviderCredentialInput::Env {
                    var: "_KEY_1".into(),
                }
            }
            "models" => candidate.models = vec![ModelEntryConfig::enabled("model-a")],
            "default_model" => candidate.default_model = "model-a".into(),
            _ => unreachable!(),
        }
    }
    validate_openai_compatible_provider_input(&candidate).unwrap();
}

fn quota_of(dir: &Path, name: &str) -> Option<bool> {
    load(dir).providers[name].show_quota
}

#[test]
fn show_quota_is_kept_by_a_plain_save_and_set_in_the_same_write_by_the_context() {
    // Given: a profile whose show_quota was written by hand
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".agents/evorch/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    save_openai_compatible_provider(&path, &input()).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        text.replace("[providers.local]", "[providers.local]\nshow_quota = false"),
    )
    .unwrap();
    assert_eq!(quota_of(tmp.path(), "local"), Some(false));
    // When: a plain save (the older callers) replaces the profile
    save_openai_compatible_provider(&path, &input()).unwrap();
    // Then: the hand-written value survives
    assert_eq!(quota_of(tmp.path(), "local"), Some(false));
    // When: the context sets it
    let options = LoadOptions {
        user_config_dir: Some(tmp.path().join(".agents/evorch")),
        read_env: false,
        ..Default::default()
    };
    let context = config::LayeredSaveContext::new(&options).with_show_quota(Some(true));
    context
        .save_openai_compatible_provider_edit(&path, &input(), None)
        .unwrap();
    assert_eq!(quota_of(tmp.path(), "local"), Some(true));
    // And None goes back to the default by writing no key at all
    config::LayeredSaveContext::new(&options)
        .with_show_quota(None)
        .save_openai_compatible_provider_edit(&path, &input(), None)
        .unwrap();
    assert_eq!(quota_of(tmp.path(), "local"), None);
    assert!(
        !std::fs::read_to_string(&path)
            .unwrap()
            .contains("show_quota")
    );
}

#[test]
fn show_quota_defaults_follow_the_provider_kind() {
    let supported = |kind: ProviderTypeConfig, explicit: Option<bool>| {
        let profile = config::ProviderProfileConfig {
            provider_type: kind,
            show_quota: explicit,
            ..Default::default()
        };
        (profile.quota_supported(), profile.show_quota_enabled())
    };
    for kind in [
        ProviderTypeConfig::OpenAiCodex,
        ProviderTypeConfig::Cursor,
        ProviderTypeConfig::KimiSubscription,
        ProviderTypeConfig::OpenCodeGo,
        ProviderTypeConfig::Openrouter,
        ProviderTypeConfig::Neuralwatt,
    ] {
        assert_eq!(supported(kind, None), (true, true), "{kind:?}");
        assert_eq!(supported(kind, Some(false)), (true, false), "{kind:?}");
    }
    // A Claude subscription profile that starts new runs on the SDK (the default) has no quota fetch:
    // it would use the OAuth credentials. An explicit backend does not change that.
    let claude = |backend: Option<config::ProviderBackendConfig>| {
        let profile = config::ProviderProfileConfig {
            provider_type: ProviderTypeConfig::AnthropicSubscription,
            backend,
            ..Default::default()
        };
        (profile.quota_supported(), profile.show_quota_enabled())
    };
    assert_eq!(claude(None), (false, false));
    assert_eq!(
        claude(Some(config::ProviderBackendConfig::AgentSdk {
            offline_mock: None,
            live: None,
            max_resident_sessions: None,
        })),
        (false, false)
    );
    for kind in [
        ProviderTypeConfig::Anthropic,
        ProviderTypeConfig::OpenAi,
        ProviderTypeConfig::OpenAiCompatible,
        ProviderTypeConfig::GithubCopilot,
    ] {
        assert_eq!(supported(kind, None), (false, false), "{kind:?}");
        assert_eq!(supported(kind, Some(true)), (false, false), "{kind:?}");
    }
}

#[test]
fn hosted_gateway_profiles_round_trip_with_their_kind_credential_and_quota_switch() {
    for (kind, name) in [
        (ProviderTypeConfig::OpenCodeGo, "opencode-go"),
        (ProviderTypeConfig::Neuralwatt, "neuralwatt"),
    ] {
        // Given: a profile of the kind under another name, saved with an env credential
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agents/evorch")).unwrap();
        let path = tmp.path().join(".agents/evorch/config.toml");
        let mut candidate = input();
        candidate.name = "my-gateway".into();
        candidate.provider_type = kind;
        candidate.base_url = "https://gateway.example.test/v1".into();
        candidate.excluded_models = vec!["model-b".into()];
        // When: it is saved and read back
        save_openai_compatible_provider(&path, &candidate).unwrap();
        // Then: the kind, the reference and the models survive, and no secret is written
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(&format!("type = \"{name}\"")), "{text}");
        assert!(text.contains("api_key_env = \"LOCAL_API_KEY\""));
        let profile = &load(tmp.path()).providers["my-gateway"];
        assert_eq!(profile.provider_type, kind);
        assert_eq!(profile.api_protocol, ApiProtocolConfig::OpenAiCompletions);
        assert_eq!(profile.base_url, "https://gateway.example.test/v1");
        assert_eq!(profile.default_model, "model-a");
        assert_eq!(profile.excluded_models, ["model-b"]);
        assert!(profile.show_quota_enabled());
    }
}

fn claude_api_input(name: &str) -> OpenAiCompatibleProviderInput {
    OpenAiCompatibleProviderInput {
        name: name.into(),
        provider_type: ProviderTypeConfig::Anthropic,
        base_url: "https://proxy.example.invalid/v1".into(),
        credential: config::ProviderCredentialInput::Keyring {
            service: "evorch".into(),
            account: "work".into(),
        },
        models: vec![ModelEntryConfig::enabled("claude-sonnet-4-6")],
        default_model: "claude-sonnet-4-6".into(),
        excluded_models: vec!["claude-haiku-4-5".into()],
    }
}

const HANDWRITTEN_CLAUDE_API: &str = "version = 3\n\
# keep me\n\
[providers.work]\n\
# the type\n\
type = \"anthropic\"\n\
api_protocol = \"anthropic-messages\" # on purpose\n\
edit_tool = \"apply-patch\"\n\
show_quota = false\n\
base_url = \"https://api.anthropic.com/v1\"\n\
models = [\"claude-sonnet-4-6\"]\n\
default_model = \"claude-sonnet-4-6\"\n\
\n\
[providers.work.credential]\n\
type = \"env\"\n\
var = \"WORK_ANTHROPIC_KEY\"\n\
\n\
[providers.other]\n\
type = \"openai-compatible\"\n\
base_url = \"http://localhost:1/v1\"\n\
api_key_env = \"OTHER_KEY\"\n\
models = [\"m\"]\n\
default_model = \"m\"\n\
\n\
[compaction.idle.providers.work]\n\
delay = 7\n";

#[test]
fn save_edits_a_claude_api_table_in_place_and_moves_its_idle_override_on_rename() {
    // Given: a hand-written Claude API profile with a credential sub-table and keys the input lacks
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("evorch.toml");
    std::fs::write(&path, HANDWRITTEN_CLAUDE_API).unwrap();
    // When: it is renamed and moved to a keyring credential
    config::StandaloneSaveContext
        .save_openai_compatible_provider_edit(&path, &claude_api_input("work-2"), Some("work"))
        .unwrap();
    // Then: only the owned keys changed; the rest of the file is as it was
    let text = std::fs::read_to_string(&path).unwrap();
    for kept in [
        "# keep me",
        "# the type",
        "api_protocol = \"anthropic-messages\" # on purpose",
        "edit_tool = \"apply-patch\"",
        "show_quota = false",
        "[providers.other]",
        "api_key_env = \"OTHER_KEY\"",
        "[compaction.idle.providers.work-2]",
    ] {
        assert!(text.contains(kept), "lost `{kept}`:\n{text}");
    }
    assert!(!text.contains("WORK_ANTHROPIC_KEY"), "{text}");
    assert!(!text.contains("[providers.work]"), "{text}");
    assert!(!text.contains("[providers.work.credential]"), "{text}");
    assert!(!text.contains("[compaction.idle.providers.work]"), "{text}");
    let loaded = Config::load_standalone_text(&text).unwrap();
    let work = &loaded.providers["work-2"];
    assert_eq!(work.base_url, "https://proxy.example.invalid/v1");
    assert_eq!(work.show_quota, Some(false));
    assert_eq!(work.excluded_models, ["claude-haiku-4-5"]);
    assert_eq!(
        work.credential,
        CredentialRefConfig::Keyring {
            service: "evorch".into(),
            account: "work".into()
        }
    );
    assert_eq!(loaded.providers["other"].default_model, "m");
}

#[test]
fn save_refuses_to_rename_a_claude_api_table_onto_another_profile() {
    // Given: two profiles / When: the Claude API one is renamed to the other's name
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("evorch.toml");
    std::fs::write(&path, HANDWRITTEN_CLAUDE_API).unwrap();
    let result = config::StandaloneSaveContext.save_openai_compatible_provider_edit(
        &path,
        &claude_api_input("other"),
        Some("work"),
    );
    // Then: it is refused and nothing was written
    assert_field(result, "providers.other");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        HANDWRITTEN_CLAUDE_API
    );
}

#[test]
fn save_of_an_openai_input_over_a_table_with_no_type_writes_an_openai_profile() {
    // Given: a profile that spells no type, which loads as an Anthropic profile
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("evorch.toml");
    std::fs::write(
        &path,
        "version = 3\n[providers.work]\nbase_url = \"https://api.anthropic.com/v1\"\n\
         api_key_env = \"WORK_KEY\"\nmodels = [\"m\"]\ndefault_model = \"m\"\n",
    )
    .unwrap();
    // When: an OpenAI input is saved over it
    let mut input = claude_api_input("work");
    input.provider_type = ProviderTypeConfig::OpenAi;
    config::StandaloneSaveContext
        .save_openai_compatible_provider_edit(&path, &input, Some("work"))
        .unwrap();
    // Then: the profile on disk is an OpenAI one, as the caller asked
    let text = std::fs::read_to_string(&path).unwrap();
    let loaded = Config::load_standalone_text(&text).unwrap();
    assert_eq!(
        loaded.providers["work"].provider_type,
        ProviderTypeConfig::OpenAi
    );
}

#[test]
fn save_over_a_profile_of_another_type_does_not_carry_its_protocol() {
    // Given: an OpenAI-compatible profile with an explicit protocol
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("evorch.toml");
    std::fs::write(
        &path,
        HANDWRITTEN_CLAUDE_API.replace(
            "type = \"anthropic\"\napi_protocol = \"anthropic-messages\" # on purpose",
            "type = \"openai-compatible\"\napi_protocol = \"openai-completions\"",
        ),
    )
    .unwrap();
    // When: a Claude API input is saved over it
    config::StandaloneSaveContext
        .save_openai_compatible_provider_edit(&path, &claude_api_input("work"), Some("work"))
        .unwrap();
    // Then: it is rebuilt as an Anthropic profile with that type's default protocol
    let text = std::fs::read_to_string(&path).unwrap();
    let loaded = Config::load_standalone_text(&text).unwrap();
    assert_eq!(
        loaded.providers["work"].provider_type,
        ProviderTypeConfig::Anthropic
    );
    assert_eq!(
        loaded.providers["work"].api_protocol,
        ApiProtocolConfig::AnthropicMessages
    );
    assert!(!text.contains("openai-completions"), "{text}");
}

#[test]
fn save_leaves_the_keys_named_unchanged_and_an_empty_exclusion_list_as_written() {
    // Given: a Claude API profile with an empty exclusion list and a comment on it
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    let initial = "version = 3\n\
[providers.work]\n\
type = \"anthropic\"\n\
api_key_env = \"WORK_ANTHROPIC_KEY\"\n\
base_url = \"https://api.anthropic.com/v1\"\n\
models = [\"claude-sonnet-4-6\", \"claude-haiku-4-5\"]\n\
default_model = \"claude-sonnet-4-6\"\n\
excluded_models = [] # none on purpose\n";
    std::fs::write(&path, initial).unwrap();
    let options = LoadOptions {
        user_config_dir: Some(tmp.path().to_path_buf()),
        read_env: false,
        ..LoadOptions::default()
    };
    let mut input = claude_api_input("work");
    input.credential = config::ProviderCredentialInput::Env {
        var: "WORK_ANTHROPIC_KEY".into(),
    };
    input.excluded_models = vec![];
    input.models = vec![ModelEntryConfig::enabled("claude-opus-4-7")];
    input.default_model = "claude-opus-4-7".into();
    // When: only the Base URL is saved and models and default model are named unchanged
    config::LayeredSaveContext::new(&options)
        .save_anthropic_provider_edit(
            &path,
            &input,
            Some("work"),
            config::UnchangedKeys {
                models: true,
                excluded_models: false,
                default_model: true,
                ..config::UnchangedKeys::default()
            },
        )
        .unwrap();
    // Then: the models, default model and the empty list with its comment are as written
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        text,
        initial.replace(
            "\"https://api.anthropic.com/v1\"",
            "\"https://proxy.example.invalid/v1\""
        )
    );
    // And without the flag the models are written.
    config::LayeredSaveContext::new(&options)
        .save_anthropic_provider_edit(
            &path,
            &input,
            Some("work"),
            config::UnchangedKeys::default(),
        )
        .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("claude-opus-4-7") && !text.contains("claude-haiku-4-5"),
        "{text}"
    );
    assert!(
        text.contains("excluded_models = [] # none on purpose"),
        "{text}"
    );
}

#[test]
fn save_refuses_a_claude_api_profile_that_the_environment_also_defines() {
    // Given: a Claude API profile, and an environment variable that overrides its Base URL
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    std::fs::write(&path, HANDWRITTEN_CLAUDE_API).unwrap();
    let options = LoadOptions {
        user_config_dir: Some(tmp.path().to_path_buf()),
        read_env: true,
        env: Some(
            [(
                "EVORCH_PROVIDERS__WORK__BASE_URL".to_owned(),
                "https://env.example.invalid/v1".to_owned(),
            )]
            .into(),
        ),
        ..LoadOptions::default()
    };
    // When: the profile is saved from a form that holds the merged values
    let result = config::LayeredSaveContext::new(&options).save_anthropic_provider_edit(
        &path,
        &claude_api_input("work"),
        Some("work"),
        config::UnchangedKeys::default(),
    );
    // Then: it is refused naming the profile and the override, and nothing is written
    let Err(ConfigError::InvalidField {
        path: field,
        message,
    }) = result
    else {
        panic!("expected a refusal: {result:?}");
    };
    assert_eq!(field, "providers.work");
    assert!(message.contains("environment"), "{message}");
    assert!(!message.contains("env.example.invalid"), "{message}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        HANDWRITTEN_CLAUDE_API
    );
    // And a profile the environment does not define is saved as before.
    let other = claude_api_input("other");
    config::LayeredSaveContext::new(&options)
        .save_anthropic_provider_edit(
            &path,
            &other,
            Some("other"),
            config::UnchangedKeys::default(),
        )
        .unwrap();
}

#[test]
fn max_concurrent_requests_survives_a_plain_save_and_a_rename() {
    // Given: a profile whose limit was written by hand
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".agents/evorch/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    save_openai_compatible_provider(&path, &input()).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        text.replace(
            "[providers.local]",
            "[providers.local]\nmax_concurrent_requests = 3",
        ),
    )
    .unwrap();
    let limit = |name: &str| {
        load(tmp.path()).providers[name]
            .max_concurrent_requests
            .map(std::num::NonZeroU32::get)
    };
    assert_eq!(limit("local"), Some(3));

    // When: a plain save replaces the profile
    save_openai_compatible_provider(&path, &input()).unwrap();
    // Then: the hand-written value survives
    assert_eq!(limit("local"), Some(3));

    // When: the profile is renamed
    let mut renamed = input();
    renamed.name = "renamed".into();
    config::save::save_openai_compatible_provider_edit(&path, &renamed, Some("local")).unwrap();
    // Then: the value follows the new name and nothing is left behind
    assert_eq!(limit("renamed"), Some(3));
    assert!(!load(tmp.path()).providers.contains_key("local"));
}

#[test]
fn profiles_without_a_limit_never_write_the_key() {
    // Given / When: a freshly saved profile
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".agents/evorch/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    save_openai_compatible_provider(&path, &input()).unwrap();

    // Then: the unlimited default is not serialized
    assert!(
        !std::fs::read_to_string(&path)
            .unwrap()
            .contains("max_concurrent_requests")
    );
}

fn limit_of(dir: &Path, name: &str) -> Option<u32> {
    load(dir).providers[name]
        .max_concurrent_requests
        .map(std::num::NonZeroU32::get)
}

fn layered_options(dir: &Path) -> LoadOptions {
    LoadOptions {
        user_config_dir: Some(dir.join(".agents/evorch")),
        read_env: false,
        ..Default::default()
    }
}

#[test]
fn max_concurrent_requests_is_kept_by_a_plain_save_and_set_or_removed_by_the_context() {
    // Given: a profile that has a hand-written limit
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".agents/evorch/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    save_openai_compatible_provider(&path, &input()).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        text.replace(
            "[providers.local]",
            "[providers.local]\nmax_concurrent_requests = 2",
        ),
    )
    .unwrap();
    assert_eq!(limit_of(tmp.path(), "local"), Some(2));
    // When: a plain save replaces the profile
    save_openai_compatible_provider(&path, &input()).unwrap();
    // Then: the hand-written value survives
    assert_eq!(limit_of(tmp.path(), "local"), Some(2));
    // When: the context sets it
    let options = layered_options(tmp.path());
    config::LayeredSaveContext::new(&options)
        .with_max_concurrent_requests(std::num::NonZeroU32::new(7))
        .save_openai_compatible_provider_edit(&path, &input(), None)
        .unwrap();
    assert_eq!(limit_of(tmp.path(), "local"), Some(7));
    // And setting it leaves the other hand-written key alone
    config::LayeredSaveContext::new(&options)
        .with_show_quota(Some(true))
        .with_max_concurrent_requests(std::num::NonZeroU32::new(7))
        .save_openai_compatible_provider_edit(&path, &input(), None)
        .unwrap();
    assert_eq!(quota_of(tmp.path(), "local"), Some(true));
    assert_eq!(limit_of(tmp.path(), "local"), Some(7));
    // And None removes the key: no limit
    config::LayeredSaveContext::new(&options)
        .with_max_concurrent_requests(None)
        .save_openai_compatible_provider_edit(&path, &input(), None)
        .unwrap();
    assert_eq!(limit_of(tmp.path(), "local"), None);
    assert!(
        !std::fs::read_to_string(&path)
            .unwrap()
            .contains("max_concurrent_requests")
    );
}

#[test]
fn max_concurrent_requests_is_set_by_every_kind_of_save() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".agents/evorch/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let options = layered_options(tmp.path());
    let context = config::LayeredSaveContext::new(&options)
        .with_max_concurrent_requests(std::num::NonZeroU32::new(3));
    let none = config::LayeredSaveContext::new(&options).with_max_concurrent_requests(None);

    // An Anthropic API profile that is edited in place keeps the rest of its table.
    let initial = "version = 3\n\
[providers.work]\n\
type = \"anthropic\"\n\
api_key_env = \"WORK_ANTHROPIC_KEY\"\n\
base_url = \"https://api.anthropic.com/v1\"\n\
models = [\"claude-sonnet-4-6\"]\n\
default_model = \"claude-sonnet-4-6\"\n";
    std::fs::write(&path, initial).unwrap();
    let mut anthropic = claude_api_input("work");
    anthropic.credential = config::ProviderCredentialInput::Env {
        var: "WORK_ANTHROPIC_KEY".into(),
    };
    anthropic.excluded_models = vec![];
    anthropic.base_url = "https://api.anthropic.com/v1".into();
    let unchanged = config::UnchangedKeys {
        base_url: true,
        credential: true,
        models: true,
        excluded_models: false,
        default_model: true,
    };
    context
        .save_anthropic_provider_edit(&path, &anthropic, Some("work"), unchanged)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{initial}max_concurrent_requests = 3\n")
    );
    assert_eq!(limit_of(tmp.path(), "work"), Some(3));
    none.save_anthropic_provider_edit(&path, &anthropic, Some("work"), unchanged)
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), initial);

    // A new Anthropic API profile, a Codex profile and a subscription profile.
    context
        .save_anthropic_provider_edit(
            &path,
            &claude_api_input("fresh"),
            None,
            config::UnchangedKeys::default(),
        )
        .unwrap();
    context
        .save_codex_provider_edit(
            &path,
            &config::CodexProviderInput {
                name: "codex".into(),
                account: "codex".into(),
                base_url: "https://chatgpt.com/backend-api/codex".into(),
                models: vec![ModelEntryConfig::enabled("gpt-5-codex")],
                default_model: "gpt-5-codex".into(),
            },
            None,
            config::CodexModelIntent::ExplicitModels,
        )
        .unwrap();
    context
        .save_subscription_provider_edit(
            &path,
            &config::SubscriptionProviderInput {
                name: "cursor".into(),
                provider_type: ProviderTypeConfig::Cursor,
                account: "cursor".into(),
                base_url: "https://api2.cursor.sh".into(),
                models: vec![ModelEntryConfig::enabled("auto")],
                excluded_models: vec![],
                default_model: "auto".into(),
            },
            None,
        )
        .unwrap();
    for name in ["fresh", "codex", "cursor"] {
        assert_eq!(limit_of(tmp.path(), name), Some(3), "{name}");
    }
}

const LIMIT_DROP_IN: &str = "[providers.work]\nmax_concurrent_requests = 2\n";

fn write_drop_in(dir: &Path, text: &str) {
    // A drop-in is read only when the main file includes it.
    let main = dir.join(".agents/evorch/config.toml");
    let include = "include = [\"config.d/*.toml\"]\n";
    let current = std::fs::read_to_string(&main).unwrap_or_default();
    if !current.starts_with(include) {
        std::fs::write(&main, format!("{include}{current}")).unwrap();
    }
    let drop_ins = dir.join(".agents/evorch/config.d");
    std::fs::create_dir_all(&drop_ins).unwrap();
    std::fs::write(drop_ins.join("limit.toml"), text).unwrap();
}

fn write_explicit_limit_file(dir: &Path, text: &str) {
    let main = dir.join(".agents/evorch/config.toml");
    let current = std::fs::read_to_string(&main).unwrap();
    let include = "include = [\"limits.toml\"]\n";
    std::fs::write(&main, format!("{include}{current}")).unwrap();
    std::fs::write(main.parent().unwrap().join("limits.toml"), text).unwrap();
}

/// Every way of saving a provider named `work` from the settings screen, as the host calls it.
fn save_work_of_every_kind(
    context: &config::LayeredSaveContext<'_>,
    path: &Path,
    kind: &str,
) -> Result<(), ConfigError> {
    save_work_as(context, path, kind, "work")
}

/// The same, as the provider `name` that was `work` before.
fn save_work_as(
    context: &config::LayeredSaveContext<'_>,
    path: &Path,
    kind: &str,
    name: &str,
) -> Result<(), ConfigError> {
    match kind {
        "openai-compatible" => {
            let mut input = input();
            input.name = name.into();
            context.save_openai_compatible_provider_edit(path, &input, Some("work"))
        }
        "anthropic" => context.save_anthropic_provider_edit(
            path,
            &claude_api_input(name),
            Some("work"),
            config::UnchangedKeys::default(),
        ),
        "codex" => context.save_codex_provider_edit(
            path,
            &config::CodexProviderInput {
                name: name.into(),
                account: "work".into(),
                base_url: "https://chatgpt.com/backend-api/codex".into(),
                models: vec![ModelEntryConfig::enabled("gpt-5-codex")],
                default_model: "gpt-5-codex".into(),
            },
            Some("work"),
            config::CodexModelIntent::ExplicitModels,
        ),
        "subscription" => context.save_subscription_provider_edit(
            path,
            &config::SubscriptionProviderInput {
                name: name.into(),
                provider_type: ProviderTypeConfig::Cursor,
                account: "work".into(),
                base_url: "https://api2.cursor.sh".into(),
                models: vec![ModelEntryConfig::enabled("auto")],
                excluded_models: vec![],
                default_model: "auto".into(),
            },
            Some("work"),
        ),
        other => unreachable!("{other}"),
    }
}

// Given: a provider of each kind that a drop-in gives a limit of 2 (the file itself has none)
// When: it is saved without naming the limit, then with a limit that changes it
// Then: the first save does not copy the drop-in's value into the file, and the second is
//       refused naming the key and the drop-in, writing nothing
#[test]
fn a_limit_that_a_drop_in_defines_is_not_copied_and_not_changed_for_any_kind() {
    for kind in ["openai-compatible", "anthropic", "codex", "subscription"] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".agents/evorch/config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let options = layered_options(tmp.path());
        let plain = config::LayeredSaveContext::new(&options);
        save_work_of_every_kind(&plain, &path, kind)
            .unwrap_or_else(|error| panic!("{kind}: {error}"));
        write_drop_in(tmp.path(), LIMIT_DROP_IN);
        assert_eq!(limit_of(tmp.path(), "work"), Some(2), "{kind}");

        // When: saved again without a limit edit
        let _ = save_work_of_every_kind(&plain, &path, kind);
        // Then: the file does not carry the drop-in's value
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("max_concurrent_requests"), "{kind}: {text}");

        // When: the limit is changed or removed
        for limit in [std::num::NonZeroU32::new(9), None] {
            let before = std::fs::read(&path).unwrap();
            let context =
                config::LayeredSaveContext::new(&options).with_max_concurrent_requests(limit);
            let error = save_work_of_every_kind(&context, &path, kind)
                .unwrap_err()
                .to_string();
            // Then: refused, naming the key and the drop-in, and nothing is written
            assert!(
                error.contains("providers.work.max_concurrent_requests")
                    && error.contains("limit.toml"),
                "{kind}: {error}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), before, "{kind}");
        }
        assert_eq!(limit_of(tmp.path(), "work"), Some(2), "{kind}");
    }
}

#[test]
fn an_explicit_include_refuses_changes_removals_and_renames_of_its_request_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".agents/evorch/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let options = layered_options(tmp.path());
    let plain = config::LayeredSaveContext::new(&options);
    save_work_of_every_kind(&plain, &path, "openai-compatible").unwrap();
    write_explicit_limit_file(tmp.path(), LIMIT_DROP_IN);
    assert_eq!(limit_of(tmp.path(), "work"), Some(2));

    let before = std::fs::read(&path).unwrap();
    for limit in [std::num::NonZeroU32::new(9), None] {
        let context = config::LayeredSaveContext::new(&options).with_max_concurrent_requests(limit);
        let error = save_work_of_every_kind(&context, &path, "openai-compatible")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("providers.work.max_concurrent_requests")
                && error.contains("limits.toml"),
            "{error}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    let effective = config::LayeredSaveContext::new(&options)
        .with_max_concurrent_requests(std::num::NonZeroU32::new(2));
    let error = save_work_as(&effective, &path, "openai-compatible", "renamed")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("providers.work.max_concurrent_requests") && error.contains("limits.toml"),
        "{error}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn an_unincluded_config_d_file_does_not_refuse_a_request_limit_save() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".agents/evorch/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let options = layered_options(tmp.path());
    let plain = config::LayeredSaveContext::new(&options);
    save_work_of_every_kind(&plain, &path, "openai-compatible").unwrap();

    let drop_ins = path.parent().unwrap().join("config.d");
    std::fs::create_dir_all(&drop_ins).unwrap();
    let ignored = drop_ins.join("limit.toml");
    std::fs::write(&ignored, LIMIT_DROP_IN).unwrap();
    assert!(
        !std::fs::read_to_string(&path)
            .unwrap()
            .starts_with("include = "),
        "the main file does not include config.d"
    );

    config::LayeredSaveContext::new(&options)
        .save_provider_request_limit(&path, "work", std::num::NonZeroU32::new(4))
        .expect("an unreferenced config.d file is not a conflicting layer");
    assert_eq!(limit_of(tmp.path(), "work"), Some(4));
    assert_eq!(std::fs::read_to_string(ignored).unwrap(), LIMIT_DROP_IN);
}

// Given: a provider whose file has a limit of its own that no other layer defines
// When: it is saved without naming the limit, with another one, and with none
// Then: the first keeps the key, the second replaces it, the third removes it
#[test]
fn a_limit_of_the_file_is_kept_replaced_or_removed_when_no_other_layer_defines_it() {
    for kind in ["openai-compatible", "anthropic", "codex", "subscription"] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".agents/evorch/config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let options = layered_options(tmp.path());
        let plain = config::LayeredSaveContext::new(&options);
        save_work_of_every_kind(&plain, &path, kind).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            &path,
            text.replace(
                "[providers.work]",
                "[providers.work]\nmax_concurrent_requests = 2",
            ),
        )
        .unwrap();
        save_work_of_every_kind(&plain, &path, kind).unwrap();
        assert_eq!(limit_of(tmp.path(), "work"), Some(2), "{kind}: kept");
        for (limit, expected) in [(std::num::NonZeroU32::new(6), Some(6)), (None, None)] {
            let context =
                config::LayeredSaveContext::new(&options).with_max_concurrent_requests(limit);
            save_work_of_every_kind(&context, &path, kind).unwrap();
            assert_eq!(limit_of(tmp.path(), "work"), expected, "{kind}");
        }
    }
}

// Given: a Claude API profile with a commented limit
// When: the same limit is saved, a different one, and none
// Then: the same value leaves the file byte for byte, a different one keeps the comment, and
//       none removes the key
#[test]
fn a_claude_api_limit_is_written_only_when_it_changes_and_keeps_its_comment() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".agents/evorch/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let initial = "version = 3\n\
[providers.work]\n\
type = \"anthropic\"\n\
api_key_env = \"WORK_ANTHROPIC_KEY\"\n\
base_url = \"https://api.anthropic.com/v1\"\n\
models = [\"claude-sonnet-4-6\"]\n\
default_model = \"claude-sonnet-4-6\"\n\
max_concurrent_requests = 3 # keep within the account's rate limit\n";
    std::fs::write(&path, initial).unwrap();
    let options = layered_options(tmp.path());
    let mut input = claude_api_input("work");
    input.credential = config::ProviderCredentialInput::Env {
        var: "WORK_ANTHROPIC_KEY".into(),
    };
    input.excluded_models = vec![];
    input.base_url = "https://api.anthropic.com/v1".into();
    let unchanged = config::UnchangedKeys {
        base_url: true,
        credential: true,
        models: true,
        excluded_models: false,
        default_model: true,
    };
    let save = |limit: Option<u32>| {
        config::LayeredSaveContext::new(&options)
            .with_max_concurrent_requests(limit.and_then(std::num::NonZeroU32::new))
            .save_anthropic_provider_edit(&path, &input, Some("work"), unchanged)
            .unwrap();
        std::fs::read_to_string(&path).unwrap()
    };
    // The same value: nothing is rewritten.
    assert_eq!(save(Some(3)), initial);
    // A different value: the comment stays on the line.
    assert_eq!(save(Some(5)), initial.replace("= 3 #", "= 5 #"),);
    // None: the key is gone, and nothing else is.
    assert_eq!(
        save(None),
        initial.replace(
            "max_concurrent_requests = 3 # keep within the account's rate limit\n",
            ""
        ),
    );
}

// Given: a provider of any type in the file
// When: only its limit is saved, a drop-in defines the key, or a drop-in alone defines the provider
// Then: only the key changes (comments and other keys stay), and the other two cases are refused
#[test]
fn a_request_limit_save_edits_one_key_and_respects_other_layers() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".agents/evorch/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let initial = "version = 3\n\
# the OpenAI profile\n\
[providers.work]\n\
type = \"openai\"\n\
api_key_env = \"OPENAI_API_KEY\" # the key\n\
models = [\"gpt-5\"]\n\
default_model = \"gpt-5\"\n";
    std::fs::write(&path, initial).unwrap();
    let options = layered_options(tmp.path());
    let context = config::LayeredSaveContext::new(&options);
    context
        .save_provider_request_limit(&path, "work", std::num::NonZeroU32::new(4))
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{initial}max_concurrent_requests = 4\n")
    );
    assert_eq!(limit_of(tmp.path(), "work"), Some(4));
    context
        .save_provider_request_limit(&path, "work", None)
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), initial);

    // A drop-in that defines the key.
    write_drop_in(tmp.path(), LIMIT_DROP_IN);
    let error = context
        .save_provider_request_limit(&path, "work", std::num::NonZeroU32::new(4))
        .unwrap_err()
        .to_string();
    assert!(error.contains("limit.toml"), "{error}");
    let initial = std::fs::read_to_string(&path).unwrap();
    assert!(initial.starts_with("include = "), "{initial}");

    // A provider that only a drop-in defines.
    write_drop_in(
        tmp.path(),
        "[providers.other]\ntype = \"openai\"\napi_key_env = \"OTHER_KEY\"\nmodels = [\"gpt-5\"]\ndefault_model = \"gpt-5\"\n",
    );
    let error = context
        .save_provider_request_limit(&path, "other", std::num::NonZeroU32::new(4))
        .unwrap_err()
        .to_string();
    assert!(error.contains("providers.other"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), initial);
}

// Given: a provider of each kind that a drop-in gives a limit of 2 under its name
// When: it is renamed, the value being the one that is effective (so nothing "changes")
// Then: the rename is refused, naming the key and the drop-in, and the file is untouched; a
//       provider without another layer's limit keeps the limit of its file through a rename
#[test]
fn a_rename_is_refused_while_another_layer_defines_the_limit_under_the_old_name() {
    for kind in ["openai-compatible", "anthropic", "codex", "subscription"] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".agents/evorch/config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let options = layered_options(tmp.path());
        let plain = config::LayeredSaveContext::new(&options);
        save_work_of_every_kind(&plain, &path, kind).unwrap();

        // A limit of the file itself goes with the profile.
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            &path,
            text.replace(
                "[providers.work]",
                "[providers.work]\nmax_concurrent_requests = 5",
            ),
        )
        .unwrap();
        let same = config::LayeredSaveContext::new(&options)
            .with_max_concurrent_requests(std::num::NonZeroU32::new(5));
        save_work_as(&same, &path, kind, "renamed")
            .unwrap_or_else(|error| panic!("{kind}: {error}"));
        assert_eq!(limit_of(tmp.path(), "renamed"), Some(5), "{kind}");

        // Another layer's limit stays behind under the old name: refused.
        let mut text = std::fs::read_to_string(&path).unwrap();
        text = text.replace("renamed", "work");
        text = text.replace("max_concurrent_requests = 5\n", "");
        std::fs::write(&path, text).unwrap();
        write_drop_in(tmp.path(), LIMIT_DROP_IN);
        let before = std::fs::read(&path).unwrap();
        let effective = config::LayeredSaveContext::new(&options)
            .with_max_concurrent_requests(std::num::NonZeroU32::new(2));
        let error = save_work_as(&effective, &path, kind, "renamed")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("providers.work.max_concurrent_requests")
                && error.contains("limit.toml"),
            "{kind}: {error}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before, "{kind}");
    }
}

fn rules_of(dir: &Path, name: &str) -> (Option<u8>, Option<u32>) {
    let profile = &load(dir).providers[name];
    (
        profile.stop_at_quota_used_percent,
        profile.stop_below_balance_usd,
    )
}

#[test]
fn stop_rules_survive_a_plain_save_a_rename_and_a_request_limit_save() {
    // Given: a profile whose stop rules were written by hand
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".agents/evorch/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    save_openai_compatible_provider(&path, &input()).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        text.replace(
            "[providers.local]",
            "[providers.local]\nstop_at_quota_used_percent = 90\nstop_below_balance_usd = 5",
        ),
    )
    .unwrap();
    assert_eq!(rules_of(tmp.path(), "local"), (Some(90), Some(5)));

    // When: a plain save replaces the profile
    save_openai_compatible_provider(&path, &input()).unwrap();
    // Then: the hand-written rules survive
    assert_eq!(rules_of(tmp.path(), "local"), (Some(90), Some(5)));

    // When: the request limit is saved (it rewrites the table)
    config::LayeredSaveContext::new(&layered_options(tmp.path()))
        .save_provider_request_limit(&path, "local", std::num::NonZeroU32::new(4))
        .unwrap();
    // Then: the rules are still there
    assert_eq!(rules_of(tmp.path(), "local"), (Some(90), Some(5)));

    // When: the profile is renamed
    let mut renamed = input();
    renamed.name = "renamed".into();
    config::save::save_openai_compatible_provider_edit(&path, &renamed, Some("local")).unwrap();
    // Then: the rules follow the new name and nothing is left behind
    assert_eq!(rules_of(tmp.path(), "renamed"), (Some(90), Some(5)));
    assert!(!load(tmp.path()).providers.contains_key("local"));
}

fn management_of(dir: &Path, name: &str) -> Option<CredentialRefConfig> {
    load(dir).providers[name].management_credential.clone()
}

#[test]
fn a_management_credential_survives_a_plain_save_and_a_rename_and_is_set_and_removed_on_its_own() {
    // Given: an OpenRouter profile whose Management key reference was written by hand
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".agents/evorch/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut openrouter = input();
    openrouter.provider_type = ProviderTypeConfig::Openrouter;
    save_openai_compatible_provider(&path, &openrouter).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        text.replace(
            "[providers.local]",
            "[providers.local]\nmanagement_credential = { type = \"env\", var = \"OR_MANAGEMENT\" }",
        ),
    )
    .unwrap();
    let env = Some(CredentialRefConfig::Env {
        var: "OR_MANAGEMENT".into(),
    });
    assert_eq!(management_of(tmp.path(), "local"), env);

    // When: a plain save replaces the profile, then it is renamed
    save_openai_compatible_provider(&path, &openrouter).unwrap();
    // Then: the reference survives both
    assert_eq!(management_of(tmp.path(), "local"), env);
    openrouter.name = "renamed".into();
    config::save::save_openai_compatible_provider_edit(&path, &openrouter, Some("local")).unwrap();
    assert_eq!(management_of(tmp.path(), "renamed"), env);

    // When: it is set to a keychain entry, then removed
    let options = layered_options(tmp.path());
    let context = config::LayeredSaveContext::new(&options);
    let keyring = config::ProviderCredentialInput::Keyring {
        service: "evorch".into(),
        account: "evorch-1".into(),
    };
    context
        .save_provider_management_credential(&path, "renamed", Some(&keyring))
        .unwrap();
    // Then: the profile has exactly that reference, and nothing else of it changed
    assert_eq!(
        management_of(tmp.path(), "renamed"),
        Some(CredentialRefConfig::Keyring {
            service: "evorch".into(),
            account: "evorch-1".into(),
        })
    );
    context
        .save_provider_management_credential(&path, "renamed", None)
        .unwrap();
    assert_eq!(management_of(tmp.path(), "renamed"), None);
    assert_eq!(
        load(tmp.path()).providers["renamed"].default_model,
        "model-a"
    );

    // A reference that names a plain value instead of a variable is refused and writes nothing.
    let before = std::fs::read(&path).unwrap();
    let plaintext = config::ProviderCredentialInput::Env {
        var: "sk-or-secret".into(),
    };
    let error = context
        .save_provider_management_credential(&path, "renamed", Some(&plaintext))
        .unwrap_err()
        .to_string();
    assert!(error.contains("management_credential"), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

// Given: an OpenRouter profile whose Management key reference an included file defines
// When: the reference is replaced or removed from the settings screen
// Then: both are refused, naming the key and the included file, and the file is untouched; the
//       included reference stays what the profile has
#[test]
fn a_management_credential_defined_in_an_included_file_is_not_changed_or_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".agents/evorch/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut openrouter = input();
    openrouter.provider_type = ProviderTypeConfig::Openrouter;
    save_openai_compatible_provider(&path, &openrouter).unwrap();
    write_drop_in(
        tmp.path(),
        "[providers.local]\nmanagement_credential = { type = \"env\", var = \"OR_MANAGEMENT\" }\n",
    );
    let env = Some(CredentialRefConfig::Env {
        var: "OR_MANAGEMENT".into(),
    });
    assert_eq!(management_of(tmp.path(), "local"), env);

    let options = layered_options(tmp.path());
    let context = config::LayeredSaveContext::new(&options);
    let keyring = config::ProviderCredentialInput::Keyring {
        service: "evorch".into(),
        account: "evorch-management-1".into(),
    };
    let before = std::fs::read(&path).unwrap();
    for credential in [Some(&keyring), None] {
        let error = context
            .save_provider_management_credential(&path, "local", credential)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("providers.local.management_credential") && error.contains("limit.toml"),
            "{error}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
    assert_eq!(management_of(tmp.path(), "local"), env);
}

fn fast_of(dir: &Path, name: &str) -> bool {
    load(dir).providers[name].supports_fast
}

// Given: a profile that has a hand-written `supports_fast`
// When: a plain save replaces it, it is renamed, and then the context sets and clears it
// Then: the plain save and the rename keep it; the context writes `true` and removes the key for
//       `false`, never writing a `false`
#[test]
fn supports_fast_is_kept_by_a_plain_save_and_set_by_the_context() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".agents/evorch/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    save_openai_compatible_provider(&path, &input()).unwrap();
    assert!(!fast_of(tmp.path(), "local"));
    assert!(
        !std::fs::read_to_string(&path)
            .unwrap()
            .contains("supports_fast")
    );
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        text.replace(
            "[providers.local]",
            "[providers.local]\nsupports_fast = true",
        ),
    )
    .unwrap();
    assert!(fast_of(tmp.path(), "local"));

    save_openai_compatible_provider(&path, &input()).unwrap();
    assert!(fast_of(tmp.path(), "local"));
    let mut renamed = input();
    renamed.name = "renamed".into();
    config::save::save_openai_compatible_provider_edit(&path, &renamed, Some("local")).unwrap();
    assert!(fast_of(tmp.path(), "renamed"));

    let options = layered_options(tmp.path());
    let off = config::LayeredSaveContext::new(&options).with_supports_fast(false);
    off.save_openai_compatible_provider_edit(&path, &renamed, Some("renamed"))
        .unwrap();
    assert!(!fast_of(tmp.path(), "renamed"));
    assert!(
        !std::fs::read_to_string(&path)
            .unwrap()
            .contains("supports_fast")
    );

    let on = config::LayeredSaveContext::new(&options).with_supports_fast(true);
    on.save_openai_compatible_provider_edit(&path, &renamed, Some("renamed"))
        .unwrap();
    assert!(fast_of(tmp.path(), "renamed"));
    assert_eq!(
        load(tmp.path()).providers["renamed"].default_model,
        "model-a"
    );
}

// Given: a profile whose `supports_fast` an included file defines
// When: the settings screen turns it off, or renames the profile with it
// Then: both are refused, naming the key and the included file, and the file is untouched; a save
//       that does not set the key still succeeds
#[test]
fn supports_fast_set_in_an_included_file_is_refused_when_edited() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".agents/evorch/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let work = || {
        let mut work = input();
        work.name = "work".into();
        work
    };
    save_openai_compatible_provider(&path, &work()).unwrap();
    write_drop_in(tmp.path(), "[providers.work]\nsupports_fast = true\n");
    assert!(fast_of(tmp.path(), "work"));

    let options = layered_options(tmp.path());
    let before = std::fs::read(&path).unwrap();
    for name in ["work", "renamed"] {
        let mut edited = work();
        edited.name = name.into();
        let error = config::LayeredSaveContext::new(&options)
            .with_supports_fast(false)
            .save_openai_compatible_provider_edit(&path, &edited, Some("work"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("providers.work.supports_fast") && error.contains("limit.toml"),
            "{name}: {error}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before, "{name}");
    }

    config::LayeredSaveContext::new(&options)
        .save_openai_compatible_provider_edit(&path, &work(), Some("work"))
        .unwrap();
    assert!(fast_of(tmp.path(), "work"));
}
