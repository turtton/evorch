//! ロール構成プロファイルの検証・保存の統合テスト。

use std::path::Path;

use config::{
    Config, ConfigError, LoadOptions, RoleProfileBindings, RoleProfileConfig, RouteCandidateConfig,
    RoutingConfig, delete_role_profile, preview_role_profiles_bindings, project_role_profile,
    save_project_role_profile, save_role_profile, save_role_profile_bindings,
    save_role_profiles_bindings,
};

fn options(user: &Path) -> LoadOptions {
    LoadOptions {
        user_config_dir: Some(user.to_path_buf()),
        read_env: false,
        ..LoadOptions::default()
    }
}

fn load_user(text: &str, strict: bool) -> Result<Config, ConfigError> {
    let tmp = tempfile::tempdir().expect("temp");
    std::fs::write(tmp.path().join("config.toml"), text).expect("config");
    if strict {
        Config::load_strict(&options(tmp.path()))
    } else {
        Config::load_unresolved(&options(tmp.path()))
    }
}

fn invalid_path(result: Result<Config, ConfigError>) -> String {
    match result {
        Err(ConfigError::InvalidField { path, .. }) => path,
        other => panic!("expected InvalidField, got {other:?}"),
    }
}

fn routing(route: &str, profile: &str) -> RoutingConfig {
    RoutingConfig {
        cooldown: Default::default(),
        fallback: Default::default(),
        routes: [(
            route.to_owned(),
            vec![RouteCandidateConfig {
                profile: profile.to_owned(),
                ..Default::default()
            }],
        )]
        .into(),
    }
}

// Given: プロファイル内の不正な名前・予約名・未知キー・分類不可のカテゴリ
// When: 厳格に読み込む / Then: プロファイルを含む完全なパスで拒否される
#[test]
fn strict_load_validates_profiles_with_full_paths() {
    for (text, path) in [
        (
            "[role_profiles.default.agents.worker]\nmodels = [{ route = 'x' }]\n",
            "role_profiles.default",
        ),
        (
            "[role_profiles.Fast.agents.worker]\nmodels = [{ route = 'x' }]\n",
            "role_profiles.Fast",
        ),
        (
            "[role_profiles.fast]\nproviders = {}\n",
            "role_profiles.fast.providers",
        ),
        (
            "[role_profiles.fast.agents.worker]\nlogical_modle = 'x'\n",
            "role_profiles.fast.agents.worker.logical_modle",
        ),
        (
            "[role_profiles.fast.agents.explorer.categories.quick]\nmodels = [{ route = 'x' }]\n",
            "role_profiles.fast.agents.explorer.categories",
        ),
        (
            "[[role_profiles.fast.routing.routes.main]]\nprofile = 'p'\nweight = 1\n",
            "role_profiles.fast.routing.routes.main[0].weight",
        ),
    ] {
        assert_eq!(invalid_path(load_user(text, true)), path, "{text}");
    }
}

// Given: プロファイル内に typo を含む設定 / When: 寛容に読み込む
// Then: typo だけが除かれ、正しいバインディングとカテゴリは残る
#[test]
fn tolerant_load_prunes_unknown_profile_fields_and_keeps_bindings() {
    let config = load_user(
        "[role_profiles.fast]\nextra = 1\n\
         [role_profiles.fast.agents.worker]\nmodels = [{ route = 'fast' }]\nlogical_modle = 'typo'\n\
         [role_profiles.fast.agents.worker.categories.quick]\nmodels = [{ route = 'quick' }]\n",
        false,
    )
    .expect("typo は無視される");
    let worker = &config.role_profiles["fast"].agents.worker;
    assert_eq!(worker.base.head_route(), Some("fast"));
    assert_eq!(worker.categories["quick"].head_route(), Some("quick"));
}

// Given: コメント付きのユーザ設定 / When: プロファイルを作成・更新・削除する
// Then: 対象テーブルだけが変わり、トップレベルとコメントは保持される
#[test]
fn profile_saves_round_trip_and_preserve_unrelated_content() {
    let tmp = tempfile::tempdir().expect("temp");
    let path = tmp.path().join("config.toml");
    std::fs::write(
        &path,
        "# keep me\n[agents.worker]\nmodels = [{ route = 'default-model' }]\n[routing.routes]\ndefault-model = [{ profile = 'local' }]\n",
    )
    .expect("config");
    let base = Config::load_unresolved(&options(tmp.path())).expect("load");
    let mut copied = base.role_profile_config(None).expect("default profile");
    copied.routing = routing("fast-model", "local");

    save_role_profile(&path, "fast", &copied).expect("create");
    let mut agents = copied.agents.clone();
    agents.worker.base.models = vec![config::ChainEntryConfig::route("fast-model")];
    save_role_profile_bindings(&path, Some("fast"), None, Some(&agents)).expect("update agents");

    let saved = Config::load_strict(&options(tmp.path())).expect("strict reload");
    assert_eq!(
        saved.role_profiles["fast"],
        RoleProfileConfig {
            agents: agents.clone(),
            routing: routing("fast-model", "local"),
        }
    );
    assert_eq!(saved.agents.worker.base.head_route(), Some("default-model"));
    assert!(
        std::fs::read_to_string(&path)
            .expect("text")
            .contains("# keep me\n")
    );

    save_role_profile_bindings(&path, None, Some(&routing("main", "local")), None)
        .expect("update default routing");
    let saved = Config::load_unresolved(&options(tmp.path())).expect("reload");
    assert_eq!(saved.routing, routing("main", "local"));

    delete_role_profile(&path, "fast").expect("delete");
    let saved = Config::load_unresolved(&options(tmp.path())).expect("reload");
    assert!(saved.role_profiles.is_empty());
    assert_eq!(saved.routing, routing("main", "local"));
}

// Given: 存在しない・予約済みのプロファイル / When: 保存する
// Then: ファイルを変えずに拒否される
#[test]
fn profile_saves_reject_missing_and_reserved_names() {
    let tmp = tempfile::tempdir().expect("temp");
    let path = tmp.path().join("config.toml");
    std::fs::write(&path, "# untouched\n").expect("config");
    assert!(save_role_profile_bindings(&path, Some("missing"), None, None).is_err());
    assert!(save_role_profile(&path, "default", &RoleProfileConfig::default()).is_err());
    assert!(save_role_profile(&path, "Bad Name", &RoleProfileConfig::default()).is_err());
    assert!(delete_role_profile(&path, "default").is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "# untouched\n");
}

// Given: プロジェクトディレクトリ / When: role_profile を設定・解除する
// Then: プロジェクト設定だけが更新され、default の選択はキーを残さない
#[test]
fn project_role_profile_selection_round_trips() {
    let tmp = tempfile::tempdir().expect("temp");
    let project = tmp.path().join("project");
    assert_eq!(project_role_profile(&project).expect("missing file"), None);

    save_project_role_profile(&project, Some("fast")).expect("select");
    assert_eq!(
        project_role_profile(&project).expect("selected"),
        Some("fast".into())
    );

    save_project_role_profile(&project, Some("default")).expect("clear");
    assert_eq!(project_role_profile(&project).expect("cleared"), None);
    let text = std::fs::read_to_string(config::project_main_config_path(&project)).unwrap();
    assert!(!text.contains("role_profile"), "{text}");
    assert!(save_project_role_profile(&project, Some("Bad Name")).is_err());
}

// Given: a project that never had a configuration directory
// When: the selection is cleared
// Then: nothing is created in the project; and clearing a written selection keeps
//       `sandbox.cpu_limit`, the comments and the other keys of the file
#[test]
fn clearing_an_unwritten_selection_creates_nothing_and_clearing_a_written_one_keeps_the_rest() {
    let tmp = tempfile::tempdir().expect("temp");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    save_project_role_profile(&project, None).expect("clear nothing");
    assert!(!project.join(".agents").exists(), "no directory is created");

    let path = config::project_main_config_path(&project);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        "# kept comment\nversion = 3\nrole_profile = \"fast\"\n[sandbox]\ncpu_limit = 2\n",
    )
    .unwrap();
    save_project_role_profile(&project, None).expect("clear");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("role_profile"), "{text}");
    for kept in ["# kept comment", "version = 3", "cpu_limit = 2"] {
        assert!(text.contains(kept), "{kept} in {text}");
    }
}

// Given: コメント付きのユーザ設定と名前付きプロファイル
// When: トップレベルとプロファイルの変更を下見し、そのあと一度に保存する
// Then: 下見はファイルを変えず、保存後の内容は下見と一致する
#[test]
fn several_profiles_are_previewed_then_saved_in_one_write() {
    let tmp = tempfile::tempdir().expect("temp");
    let path = tmp.path().join("config.toml");
    let original = "[eval]\n# keep me\nrepeat_target = 3\n[agents.worker]\nmodels = [{ route = 'default-model' }]\n[routing.routes]\ndefault-model = [{ profile = 'local' }]\n";
    std::fs::write(&path, original).expect("config");
    let base = Config::load_unresolved(&options(tmp.path())).expect("load");
    let mut fast = base.role_profile_config(None).expect("default profile");
    save_role_profile(&path, "fast", &fast).expect("create");
    let created = std::fs::read_to_string(&path).expect("text");
    let mut agents = base.agents.clone();
    agents.worker.base.models = vec![config::ChainEntryConfig::route("other")];
    fast.routing = routing("other", "local");
    fast.agents = agents.clone();
    let changes = [
        RoleProfileBindings {
            profile: None,
            routing: Some(&fast.routing),
            agents: Some(&agents),
        },
        RoleProfileBindings {
            profile: Some("fast"),
            routing: Some(&fast.routing),
            agents: Some(&agents),
        },
    ];

    let preview = preview_role_profiles_bindings(&path, &changes).expect("preview");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), created);
    save_role_profiles_bindings(&path, &changes).expect("save");

    assert_eq!(std::fs::read_to_string(&path).unwrap(), preview);
    assert!(
        preview.contains("# keep me\nrepeat_target = 3\n"),
        "{preview}"
    );
    let saved = Config::load_strict(&options(tmp.path())).expect("strict reload");
    assert_eq!(saved.agents.worker.base.head_route(), Some("other"));
    assert_eq!(
        saved.role_profiles["fast"].agents.worker.base.head_route(),
        Some("other")
    );
    assert_eq!(
        saved.role_profiles["fast"].routing,
        routing("other", "local")
    );
    let missing = [RoleProfileBindings {
        profile: Some("missing"),
        routing: None,
        agents: Some(&agents),
    }];
    assert!(preview_role_profiles_bindings(&path, &missing).is_err());
}

// Given: a project file text that the caller read, and a user configuration defining `fast`
// When: the selection of `fast` is prepared and the strict load is asked for with the candidate
// Then: the candidate keeps the comments and other keys of the text it was given, no file is
//       read or written (the project has no directory at all), and the strict load sees `fast`
//       selected, which the files on disk do not say
#[test]
fn a_project_selection_is_prepared_and_loaded_from_text_without_touching_files() {
    let tmp = tempfile::tempdir().expect("temp");
    let user = tmp.path().join("user");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(
        user.join("config.toml"),
        "version = 3\n[providers.local]\ntype = 'openai-compatible'\nbase_url = 'http://localhost:1/v1'\napi_key_env = 'KEY'\nmodels = ['m']\ndefault_model = 'm'\n[routing.routes]\nfast = [{ profile = 'local' }]\n[role_profiles.fast.routing.routes]\nfast = [{ profile = 'local' }]\n",
    )
    .unwrap();
    let project = tmp.path().join("project");
    let layered = LoadOptions {
        project_dir: Some(project.clone()),
        ..options(&user)
    };
    let context = config::LayeredSaveContext::new(&layered);
    let original = "# mine\nversion = 3\n[sandbox]\ncpu_limit = 2\n";

    let prepared = context
        .prepare_project_role_profile(&project, original, Some("fast"))
        .expect("prepare");
    let text = prepared.text();
    for kept in [
        "# mine",
        "version = 3",
        "cpu_limit = 2",
        "role_profile = \"fast\"",
    ] {
        assert!(text.contains(kept), "{kept} in {text}");
    }
    assert!(!project.exists(), "preparing writes and creates nothing");

    let path = config::project_main_config_path(&project);
    let loaded = Config::load_strict_with_file_text(&layered, &path, text).expect("strict");
    assert_eq!(loaded.active_role_profile(), "fast");
    assert!(!project.exists());
    let on_disk = Config::load_strict(&layered).expect("disk");
    assert_eq!(on_disk.active_role_profile(), "default");

    assert!(
        context
            .prepare_project_role_profile(&project, original, Some("Bad Name"))
            .is_err()
    );
    assert!(
        context
            .prepare_project_role_profile(&project, "not = [toml", Some("fast"))
            .is_err()
    );
    let cleared = context
        .prepare_project_role_profile(&project, text, None)
        .expect("clear");
    assert!(
        !cleared.text().contains("role_profile"),
        "{}",
        cleared.text()
    );
}
