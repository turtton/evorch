//! ADR 0046 PR1: the retired Worker categories no longer load, and the anonymized
//! fixtures of the normal configuration and the `gpt-kimi` role profile carry every
//! assignment over under the new names. The fixtures live in `fixtures/adr0046`.
use config::{ChainEntryConfig, Config, ConfigError, LoadOptions};

/// The migration table's category renames (Worker); nothing is aliased.
const RENAMES: [(&str, &str); 2] = [("deep", "wide"), ("high-reasoning", "focused")];

fn fixture(name: &str) -> String {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("fixtures/adr0046")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

fn load(text: &str) -> Result<Config, ConfigError> {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("config.toml"), text).unwrap();
    Config::load_strict(&LoadOptions {
        user_config_dir: Some(directory.path().to_path_buf()),
        read_env: false,
        ..Default::default()
    })
}

fn agents_table<'a>(document: &'a mut toml::Table, profile: Option<&str>) -> &'a mut toml::Table {
    let holder = match profile {
        Some(name) => document["role_profiles"][name].as_table_mut(),
        None => Some(document),
    };
    holder.unwrap()["agents"].as_table_mut().unwrap()
}

/// Applies the migration table's renames to the old fixture; the result must be the new one,
/// so the new fixture differs from the old only by the table (and the scopes the old one names).
fn migrate(before: &str, profile: Option<&str>) -> toml::Table {
    let mut document: toml::Table = toml::from_str(before).unwrap();
    let categories = agents_table(&mut document, profile)["worker"]["categories"]
        .as_table_mut()
        .unwrap();
    for (old, new) in RENAMES {
        let binding = categories
            .remove(old)
            .expect("the old fixture has the category");
        assert!(categories.insert(new.into(), binding).is_none());
    }
    if let Some(scopes) = document
        .get_mut("tools")
        .and_then(|tools| tools["run_js"].get_mut("scopes"))
    {
        *scopes = toml::Value::Array(
            ["worker:wide", "worker:focused"]
                .map(|scope| toml::Value::String(scope.into()))
                .into(),
        );
    }
    document
}

fn chain(entries: &[(&str, &str)]) -> Vec<ChainEntryConfig> {
    entries
        .iter()
        .map(|(route, effort)| ChainEntryConfig::with_effort(*route, *effort))
        .collect()
}

#[test]
fn the_old_fixtures_do_not_load_and_the_error_names_the_new_categories() {
    for name in ["normal.before.toml", "gpt-kimi.before.toml"] {
        let error = load(&fixture(name)).expect_err(name).to_string();
        assert!(error.contains("deep"), "{name}: {error}");
        assert!(
            error.contains("expected one of: quick, wide, focused, visual, writing, research"),
            "{name}: {error}"
        );
    }
    for retired in ["deep", "high-reasoning"] {
        let text = fixture("normal.after.toml")
            .replace("[agents.worker.categories.quick]", &format!("[agents.worker.categories.{retired}]\npreset = 'p'\n\n[agents.worker.categories.quick]"));
        let error = load(&text).expect_err(retired).to_string();
        assert!(error.contains(&format!("categories.{retired}")), "{error}");
    }
}

#[test]
fn the_new_fixtures_are_the_old_ones_under_the_migration_table() {
    for (before, after, profile) in [
        ("normal.before.toml", "normal.after.toml", None),
        (
            "gpt-kimi.before.toml",
            "gpt-kimi.after.toml",
            Some("gpt-kimi"),
        ),
    ] {
        assert_eq!(
            migrate(&fixture(before), profile),
            toml::from_str::<toml::Table>(&fixture(after)).unwrap(),
            "{after}"
        );
    }
}

#[test]
fn the_normal_configuration_keeps_every_assignment_under_the_new_names() {
    let config = load(&fixture("normal.after.toml")).unwrap();
    let agents = &config.agents;
    assert_eq!(
        agents.binding_for("worker", Some("wide")).unwrap().models,
        chain(&[("claude-sonnet", "high"), ("claude-opus", "xhigh")])
    );
    assert_eq!(
        agents
            .binding_for("worker", Some("focused"))
            .unwrap()
            .models,
        chain(&[("gpt-sol", "xhigh")])
    );
    assert_eq!(
        agents.binding_for("worker", Some("quick")).unwrap().models,
        chain(&[("gpt-luna+fast", "xhigh")])
    );
    // The Advisor's categories inherit its base binding until they are set.
    for (role, category) in [
        ("advisor", Some("requirements")),
        ("advisor", Some("optimization")),
        ("oracle", Some("optimization")),
        ("advisor", None),
    ] {
        assert_eq!(
            agents.binding_for(role, category).unwrap().models,
            chain(&[("claude-fable", "xhigh")]),
            "{role} {category:?}"
        );
    }
    // The Planner has no category.
    assert!(agents.binding_for("planner", Some("quick")).is_err());
    assert!(config.tools.run_js.enabled);
    assert_eq!(
        config.tools.run_js.scopes,
        ["worker:wide", "worker:focused"]
    );
}

#[test]
fn the_gpt_kimi_profile_keeps_every_assignment_and_the_oracle_alias_inherits() {
    let config = load(&fixture("gpt-kimi.after.toml")).unwrap();
    let profile = config.role_profile_config(Some("gpt-kimi")).unwrap();
    let agents = &profile.agents;
    assert_eq!(
        agents.binding_for("worker", Some("wide")).unwrap().models,
        chain(&[("astra", "xhigh")])
    );
    assert_eq!(
        agents
            .binding_for("worker", Some("focused"))
            .unwrap()
            .models,
        chain(&[("sol", "xhigh")])
    );
    // `[agents.roles.oracle]` is the legacy spelling of the advisor binding.
    for category in ["requirements", "optimization"] {
        assert_eq!(
            agents
                .binding_for("advisor", Some(category))
                .unwrap()
                .models,
            chain(&[("sol", "xhigh")]),
            "{category}"
        );
    }
    assert_eq!(agents.roles.advisor.models, chain(&[("sol", "xhigh")]));
    // No explicit scopes: the defaults now name the renamed categories.
    for (category, offered) in [
        (Some("wide"), true),
        (Some("focused"), true),
        (Some("quick"), false),
        (Some("deep"), false),
        (None, false),
    ] {
        assert_eq!(
            config.tools.run_js.offered_to("worker", category),
            offered,
            "{category:?}"
        );
    }
}

#[test]
fn an_inactive_profile_with_a_retired_category_is_refused_too() {
    let text = fixture("gpt-kimi.after.toml").replace(
        "role_profile = \"gpt-kimi\"\n",
        "role_profile = \"default\"\n",
    );
    load(&text).unwrap();
    let inactive = format!(
        "{text}\n[role_profiles.other.agents.worker.categories.deep]\nmodels = [{{ route = \"sol\" }}]\n"
    );
    let error = load(&inactive)
        .expect_err("an inactive profile is validated")
        .to_string();
    assert!(error.contains("deep"), "{error}");
}

/// Validates a migration candidate the way startup loads it: strict, no environment layer, the
/// user layer (`config.toml` and `config.d`) and each project directory's layer, and every
/// role profile in turn. Ignored by default; run it with the candidate's locations:
/// `EVORCH_CANDIDATE_CONFIG_DIR=<dir> EVORCH_CANDIDATE_PROJECT_DIRS=<dir>:<dir> cargo nextest run
/// -p config --run-ignored only -E 'test(a_migration_candidate)'`.
#[test]
#[ignore = "reads the candidate named by EVORCH_CANDIDATE_CONFIG_DIR"]
fn a_migration_candidate_loads_strictly_like_startup() {
    let directory = std::path::PathBuf::from(
        std::env::var_os("EVORCH_CANDIDATE_CONFIG_DIR").expect("EVORCH_CANDIDATE_CONFIG_DIR"),
    );
    let projects: Vec<Option<std::path::PathBuf>> = std::env::var("EVORCH_CANDIDATE_PROJECT_DIRS")
        .map(|list| {
            list.split(':')
                .filter(|path| !path.is_empty())
                .map(|path| Some(path.into()))
                .collect()
        })
        .unwrap_or_default();
    let mut failures = Vec::new();
    for project_dir in std::iter::once(None).chain(projects) {
        let options = |overrides: Option<toml::Value>| LoadOptions {
            user_config_dir: Some(directory.clone()),
            project_dir: project_dir.clone(),
            read_env: false,
            cli_overrides: overrides,
            ..Default::default()
        };
        match Config::load_strict(&options(None)) {
            Err(error) => failures.push(format!("{project_dir:?}: {error}")),
            Ok(config) => {
                for name in config.role_profiles.keys() {
                    let selected = toml::from_str(&format!("role_profile = {name:?}")).unwrap();
                    if let Err(error) = Config::load_strict(&options(Some(selected))) {
                        failures.push(format!("{project_dir:?} profile {name}: {error}"));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
