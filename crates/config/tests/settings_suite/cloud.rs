//! `[cloud]` (ADR 0056 §8): the user section is trusted, a project may only narrow it and is
//! judged on its own, and no configuration can hold or name the provider token.

use std::path::Path;

use config::{
    CloudAtCap, CloudConfig, CloudProviderKind, Config, ConfigError, EffectiveCloudSettings,
    LoadOptions, project_cloud_settings,
};

fn put(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn options(root: &Path) -> LoadOptions {
    LoadOptions {
        user_config_dir: Some(root.join("user")),
        project_dir: Some(root.join("project")),
        read_env: false,
        ..Default::default()
    }
}

type Load = fn(&LoadOptions) -> Result<Config, ConfigError>;

const LOADS: [Load; 2] = [Config::load, Config::load_strict];

#[test]
fn defaults_match_the_adr() {
    let root = tempfile::tempdir().unwrap();
    for load in LOADS {
        assert_eq!(
            load(&options(root.path())).unwrap().cloud,
            CloudConfig {
                provider: CloudProviderKind::Fly,
                region: None,
                monthly_budget_usd: 100,
                budget_warn_percent: 80,
                max_environments: 4,
                at_cap: CloudAtCap::Queue,
            }
        );
    }
}

#[test]
fn only_the_user_layer_sets_the_section() {
    let root = tempfile::tempdir().unwrap();
    put(
        &root.path().join("user/config.toml"),
        "[cloud]\nregion = \"iad\"\nmonthly_budget_usd = 50\n",
    );
    put(
        &root.path().join("project/.agents/evorch/config.toml"),
        "[cloud]\nenabled = true\nmonthly_budget_usd = 10\n",
    );
    let mut opts = options(root.path());
    opts.read_env = true;
    opts.env = Some(
        [("EVORCH_CLOUD__MONTHLY_BUDGET_USD", "900")]
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect(),
    );
    opts.cli_overrides = Some(toml::from_str("[cloud]\nmax_environments = 99\n").unwrap());
    let expected = CloudConfig {
        region: Some("iad".into()),
        monthly_budget_usd: 50,
        ..Default::default()
    };
    for load in LOADS {
        assert_eq!(load(&opts).unwrap().cloud, expected);
    }
}

#[test]
fn an_unknown_user_key_is_ignored_unless_loading_strictly() {
    let root = tempfile::tempdir().unwrap();
    put(
        &root.path().join("user/config.toml"),
        "[cloud]\nshape = \"large\"\nmax_environments = 2\n",
    );
    let opts = options(root.path());
    assert_eq!(Config::load(&opts).unwrap().cloud.max_environments, 2);
    let error = Config::load_strict(&opts).unwrap_err().to_string();
    assert!(error.contains("cloud.shape"), "{error}");
}

#[test]
fn a_token_in_the_user_config_fails_both_loads_without_echoing_it() {
    for key in ["token", "api_token", "API-KEY"] {
        let root = tempfile::tempdir().unwrap();
        put(
            &root.path().join("user/config.toml"),
            &format!("[cloud]\n{key} = \"sentinel-token-value\"\n"),
        );
        for load in LOADS {
            let error = load(&options(root.path())).unwrap_err().to_string();
            assert!(error.contains(&format!("cloud.{key}")), "{error}");
            assert!(error.contains("evorch cloud token set"), "{error}");
            assert!(!error.contains("sentinel-token-value"), "{error}");
        }
    }
}

#[test]
fn a_user_value_outside_its_range_or_type_fails_without_echoing_it() {
    for (line, path) in [
        ("region = \"Sentinel\"", "cloud.region"),
        ("region = \"\"", "cloud.region"),
        (
            "region = \"abcdefghijklmnopqrstuvwxyz0123456\"",
            "cloud.region",
        ),
        ("budget_warn_percent = 0", "cloud.budget_warn_percent"),
        ("budget_warn_percent = 101", "cloud.budget_warn_percent"),
        ("max_environments = 0", "cloud.max_environments"),
        ("monthly_budget_usd = -1", "cloud"),
        ("provider = \"sentinel-value\"", "cloud"),
        ("provider = \"local\"", "cloud"),
        ("at_cap = \"Sentinel\"", "cloud"),
    ] {
        let root = tempfile::tempdir().unwrap();
        put(
            &root.path().join("user/config.toml"),
            &format!("[cloud]\n{line}\n"),
        );
        for load in LOADS {
            let error = load(&options(root.path())).unwrap_err().to_string();
            assert!(error.contains(&format!("`{path}`")), "{line}: {error}");
            assert!(!error.to_lowercase().contains("sentinel"), "{error}");
        }
    }
}

/// The result for one project `[cloud]` table under the given user settings.
fn project(user: &CloudConfig, table: &str) -> Result<EffectiveCloudSettings, ConfigError> {
    let root = tempfile::tempdir().unwrap();
    put(
        &root.path().join(".agents/evorch/config.toml"),
        &format!("[cloud]\n{table}\n"),
    );
    project_cloud_settings(user, root.path())
}

#[test]
fn a_project_opts_in_and_narrows_but_never_widens() {
    let user = CloudConfig {
        region: Some("iad".into()),
        ..Default::default()
    };
    let inherited = EffectiveCloudSettings {
        enabled: false,
        provider: CloudProviderKind::Fly,
        region: Some("iad".into()),
        monthly_budget_usd: 100,
        budget_warn_percent: 80,
        max_environments: 4,
        at_cap: CloudAtCap::Queue,
    };
    let empty = tempfile::tempdir().unwrap();
    assert_eq!(
        project_cloud_settings(&user, empty.path()).unwrap(),
        inherited
    );
    assert_eq!(project(&user, "").unwrap(), inherited);
    assert_eq!(
        project(
            &user,
            "enabled = true\nprovider = \"fly\"\nregion = \"iad\"\nmonthly_budget_usd = 0\n\
             budget_warn_percent = 1\nmax_environments = 1\nat_cap = \"refuse\""
        )
        .unwrap(),
        EffectiveCloudSettings {
            enabled: true,
            monthly_budget_usd: 0,
            budget_warn_percent: 1,
            max_environments: 1,
            at_cap: CloudAtCap::Refuse,
            ..inherited.clone()
        }
    );
    // Each user-level value itself is still allowed.
    assert_eq!(
        project(
            &user,
            "monthly_budget_usd = 100\nbudget_warn_percent = 80\nmax_environments = 4\n\
             at_cap = \"queue\""
        )
        .unwrap(),
        inherited
    );

    for (table, path) in [
        ("monthly_budget_usd = 101", "cloud.monthly_budget_usd"),
        ("budget_warn_percent = 81", "cloud.budget_warn_percent"),
        ("budget_warn_percent = 0", "cloud.budget_warn_percent"),
        ("max_environments = 5", "cloud.max_environments"),
        ("max_environments = 0", "cloud.max_environments"),
        ("region = \"nrt\"", "cloud.region"),
        ("region = \"Sentinel\"", "cloud.region"),
        ("provider = \"local\"", "cloud"),
        ("enabled = \"sentinel\"", "cloud"),
        ("monthly_budget_usd = -1", "cloud"),
        ("shape = \"sentinel\"", "cloud.shape"),
        ("token = \"sentinel\"", "cloud.token"),
    ] {
        let error = project(&user, table).unwrap_err().to_string();
        assert!(error.contains(&format!("`{path}`")), "{table}: {error}");
        assert!(!error.to_lowercase().contains("sentinel\""), "{error}");
        assert!(!error.contains("Sentinel"), "{error}");
    }

    let refusing = CloudConfig {
        at_cap: CloudAtCap::Refuse,
        ..Default::default()
    };
    assert!(project(&refusing, "at_cap = \"queue\"").is_err());
    assert_eq!(
        project(&refusing, "at_cap = \"refuse\"").unwrap().at_cap,
        CloudAtCap::Refuse
    );
}

#[test]
fn a_project_cannot_choose_a_region_the_user_did_not() {
    let user = CloudConfig::default();
    let error = project(&user, "region = \"iad\"").unwrap_err().to_string();
    assert!(error.contains("`cloud.region`"), "{error}");
    assert_eq!(project(&user, "enabled = true").unwrap().region, None);
}

#[test]
fn a_bad_project_section_disables_only_that_projects_cloud() {
    for table in [
        "token = \"sentinel-token-value\"",
        "shape = 1",
        "max_environments = 99",
        "enabled = \"yes\"",
    ] {
        let root = tempfile::tempdir().unwrap();
        put(
            &root.path().join("project/.agents/evorch/config.toml"),
            &format!("role_profile = \"default\"\n[cloud]\n{table}\n"),
        );
        for load in LOADS {
            let config = load(&options(root.path())).unwrap();
            assert_eq!(config.cloud, CloudConfig::default(), "{table}");
            assert_eq!(config.role_profile.as_deref(), Some("default"));
            let error = project_cloud_settings(&config.cloud, &root.path().join("project"))
                .unwrap_err()
                .to_string();
            assert!(!error.contains("sentinel-token-value"), "{error}");
        }
    }
}

/// Read positionally, `[true]` would be `enabled = true`.
#[test]
fn a_cloud_section_that_is_not_a_table_is_refused() {
    let project_value = "cloud = [true]";
    let user_value = "cloud = [\"fly\", \"iad\", 500, 90, 20, \"queue\"]";
    for value in [project_value, "cloud = []", "cloud = true"] {
        let root = tempfile::tempdir().unwrap();
        put(
            &root.path().join("project/.agents/evorch/config.toml"),
            &format!("{value}\n"),
        );
        for load in LOADS {
            let config = load(&options(root.path())).unwrap();
            assert_eq!(config.cloud, CloudConfig::default(), "{value}");
            let error = project_cloud_settings(&config.cloud, &root.path().join("project"))
                .unwrap_err()
                .to_string();
            assert!(error.contains("`cloud`"), "{value}: {error}");
            assert!(error.contains("wrong shape"), "{value}: {error}");
        }
    }
    let root = tempfile::tempdir().unwrap();
    put(
        &root.path().join("user/config.toml"),
        &format!("{user_value}\n"),
    );
    for load in LOADS {
        let error = load(&options(root.path())).unwrap_err().to_string();
        assert!(error.contains("`cloud`"), "{error}");
        assert!(error.contains("wrong shape"), "{error}");
    }
}

#[test]
fn no_credential_reference_may_name_a_cloud_token_account() {
    let reference = |account: &str| {
        format!("{{ type = \"keyring\", service = \"evorch\", account = \"{account}\" }}")
    };
    let profile = |key: &str, account: &str| {
        format!(
            "[providers.p]\ntype = \"openrouter\"\n{key} = {}\n",
            reference(account)
        )
    };
    let binding = |account: &str| {
        format!(
            "[discord.bindings.p]\nenabled = false\nproject_root = \"/srv/p\"\n\
             bot_user_id = \"300\"\nintake_thread = \"thread-1\"\ncredential = {}\n\
             [discord.bindings.p.guilds.100.channels.200]\nauto_reply = false\n",
            reference(account)
        )
    };
    let cases: [&dyn Fn(&str) -> String; 3] = [
        &|account| profile("credential", account),
        &|account| profile("management_credential", account),
        &|account| binding(account),
    ];
    for text in cases {
        for (account, accepted) in [("evorch-cloud-fly-0123", false), ("ordinary-account", true)] {
            let root = tempfile::tempdir().unwrap();
            put(&root.path().join("user/config.toml"), &text(account));
            for load in LOADS {
                let result = load(&options(root.path()));
                assert_eq!(result.is_ok(), accepted, "{}: {result:?}", text(account));
                if let Err(error) = result {
                    assert!(error.to_string().contains("cloud"), "{error}");
                }
            }
        }
    }
}
