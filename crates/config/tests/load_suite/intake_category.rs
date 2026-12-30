//! `agents.orchestrator.categories`: only `intake` belongs to the orchestrator, and making the
//! orchestrator categorised changes nothing for a configuration that does not use it.

use std::fmt::Write as _;
use std::path::PathBuf;

use config::agent_categories::CategoryId;
use config::{Config, ConfigError, LoadOptions};

fn load(text: &str, strict: bool) -> Result<Config, ConfigError> {
    let directory = tempfile::tempdir().expect("temporary directory");
    std::fs::write(directory.path().join("config.toml"), text).expect("write config");
    let options = LoadOptions {
        user_config_dir: Some(directory.path().to_path_buf()),
        read_env: false,
        ..Default::default()
    };
    if strict {
        Config::load_strict(&options)
    } else {
        Config::load(&options)
    }
}

#[test]
fn orchestrator_categories_accept_only_intake() {
    let config = load(
        "[agents.orchestrator.categories.intake]\nmodels = [{ route = 'triage' }]\n\
         [role_profiles.cheap.agents.orchestrator.categories.intake]\n\
         models = [{ route = 'cheap-triage' }]\n\
         [providers.local]\n\
         type = 'openai-compatible'\n\
         base_url = 'http://localhost:1/v1'\n\
         api_key_env = 'KEY'\n\
         default_model = 'm'\n\
         [routing.routes]\n\
         triage = [{ profile = 'local' }]\n\
         [role_profiles.cheap.routing.routes]\n\
         cheap-triage = [{ profile = 'local' }]\n",
        true,
    )
    .expect("intake belongs to the orchestrator");
    assert_eq!(
        config.agents.orchestrator.categories["intake"].head_route(),
        Some("triage")
    );
    assert_eq!(
        config.role_profiles["cheap"].agents.orchestrator.categories["intake"].head_route(),
        Some("cheap-triage")
    );

    for (role, category) in [
        ("agents.orchestrator", "lesson"),
        ("agents.orchestrator", "unknown"),
        ("role_profiles.cheap.agents.orchestrator", "conversation"),
        ("agents.worker", "intake"),
        ("agents.reviewer", "intake"),
    ] {
        let expected = format!("{role}.categories.{category}");
        let error = load(&format!("[{expected}]\npreset = 'p'\n"), true)
            .expect_err("the category is not this role's");
        assert!(
            matches!(&error, ConfigError::InvalidField { path, .. } if *path == expected),
            "{expected}: {error:?}"
        );
    }
}

#[test]
fn lenient_load_keeps_orchestrator_intake_drops_foreign_orchestrator_categories() {
    let config = load(
        "[agents.orchestrator]\nmodels = [{ route = 'base' }]\n\
         [agents.orchestrator.categories.intake]\nmodels = [{ route = 'triage' }]\nobsolete = true\n\
         [agents.orchestrator.categories.wide]\nmodels = [{ route = 'ignored' }]\n",
        false,
    )
    .expect("unknown keys do not fail a lenient load");
    let orchestrator = &config.agents.orchestrator;
    assert_eq!(orchestrator.head_route(), Some("base"));
    assert_eq!(
        orchestrator.categories.keys().collect::<Vec<_>>(),
        ["intake"]
    );
    assert_eq!(
        orchestrator.categories["intake"].head_route(),
        Some("triage")
    );
}

#[test]
fn intake_chain_preset_references_are_resolved() {
    let config = load(
        "[agents.orchestrator.categories.intake]\n\
         models = [{ route = 'triage', preset = 'no-such-preset' }]\n",
        false,
    )
    .expect("preset bodies are resolved later");
    let error =
        config::resolve_prompt_sources(&config, None).expect_err("the preset does not exist");
    assert!(
        matches!(&error, ConfigError::InvalidField { path, .. }
            if path == "agents.orchestrator.categories.intake.models[0].preset"),
        "{error:?}"
    );
}

/// Every binding that existed before `intake`, as the top level and each role profile resolve it.
fn resolved_bindings(config: &Config) -> String {
    let scopes = std::iter::once(("default", &config.agents)).chain(
        config
            .role_profiles
            .iter()
            .map(|(name, profile)| (name.as_str(), &profile.agents)),
    );
    let mut out = String::new();
    for (scope, agents) in scopes {
        for role in [
            "orchestrator",
            "explorer",
            "worker",
            "reviewer",
            "web_researcher",
            "planner",
            "advisor",
            "multimodal_looker",
            "evaluator",
        ] {
            let categories = CategoryId::ALL
                .iter()
                .filter(|id| id.role() == role && id.as_str() != "intake")
                .map(|id| Some(id.as_str()));
            for category in std::iter::once(None).chain(categories) {
                let binding = agents.binding_for(role, category).expect("resolves");
                let chain: Vec<_> = binding
                    .models
                    .iter()
                    .map(|entry| {
                        let effort = entry.reasoning_effort.as_deref().unwrap_or("-");
                        format!("{}@{effort}", entry.route)
                    })
                    .collect();
                writeln!(
                    out,
                    "{scope} {role}/{} {} preset={:?} families={:?} temperature={:?} max_tokens={:?}",
                    category.unwrap_or("-"),
                    chain.join(","),
                    binding.preset,
                    binding.family_presets,
                    binding.generation.temperature,
                    binding.generation.max_tokens,
                )
                .expect("write to a string");
            }
        }
    }
    out
}

#[test]
fn existing_config_fixtures_load_and_resolve_unchanged() {
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let mut actual = String::new();
    for name in ["normal.after.toml", "gpt-kimi.after.toml"] {
        let text = std::fs::read_to_string(root.join("fixtures/adr0046").join(name))
            .expect("read fixture");
        let strict = load(&text, true).expect("the fixture loads");
        let lenient = load(&text, false).expect("the fixture loads leniently");
        assert_eq!(strict.agents, lenient.agents);
        assert!(strict.agents.orchestrator.categories.is_empty());
        writeln!(actual, "# {name}").expect("write to a string");
        actual.push_str(&resolved_bindings(&strict));
    }
    let expected = std::fs::read_to_string(root.join("tests/fixtures/adr0046_bindings.txt"))
        .expect("read expected bindings");
    assert_eq!(actual, expected);
}
