//! Saving routing keeps each candidate's speed and Daybreak, and the order of rows that differ
//! only by them, at the top level and in a named role profile.

use config::{Config, DaybreakAccess, LoadOptions, ModelSpeed};

const BASE: &str = r#"
version = 3
[providers.codex]
type = "openai-codex"
api_protocol = "openai-codex-responses"
base_url = "https://chatgpt.com/backend-api/codex"
credential = { type = "keyring", service = "evorch", account = "codex" }
models = ["gpt-6-astra"]
default_model = "gpt-6-astra"

[routing.routes]
sol = [
  { profile = "codex", model = "gpt-6-astra", daybreak = "blue" },
  { profile = "codex", model = "gpt-6-astra" },
  { profile = "codex", model = "gpt-6-astra", speed = "ultrafast", daybreak = "red" },
  { profile = "codex", model = "gpt-6-astra", speed = "fast" },
]

[role_profiles.night.routing.routes]
sol = [
  { profile = "codex", model = "gpt-6-astra", speed = "fast", daybreak = "blue" },
  { profile = "codex", model = "gpt-6-astra" },
]
"#;

fn options(dir: &std::path::Path) -> LoadOptions {
    LoadOptions {
        user_config_dir: Some(dir.to_path_buf()),
        read_env: false,
        ..Default::default()
    }
}

fn attributes(candidates: &[config::RouteCandidateConfig]) -> Vec<(ModelSpeed, DaybreakAccess)> {
    candidates
        .iter()
        .map(|candidate| (candidate.speed, candidate.daybreak))
        .collect()
}

// Given: a route whose rows differ only by speed and Daybreak, in a declared order, in the
// top-level routing and in a named role profile
// When: the top level is renamed and saved, and the profile is saved
// Then: reloading keeps every attribute and the declared order, and a plain row stays plain
#[test]
fn saving_routing_keeps_attributes_and_row_order_at_both_levels() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("config.toml");
    std::fs::write(&path, BASE).unwrap();
    let loaded = Config::load_strict(&options(temp.path())).unwrap();
    let expected_top = attributes(&loaded.routing.routes["sol"]);
    assert_eq!(
        expected_top,
        [
            (ModelSpeed::Standard, DaybreakAccess::Blue),
            (ModelSpeed::Standard, DaybreakAccess::Off),
            (ModelSpeed::Ultrafast, DaybreakAccess::Red),
            (ModelSpeed::Fast, DaybreakAccess::Off),
        ]
    );

    let mut routing = loaded.routing.clone();
    let rows = routing.routes.remove("sol").unwrap();
    routing.routes.insert("renamed".into(), rows);
    config::save_routing(&path, &routing).unwrap();
    let profile = loaded.role_profiles["night"].clone();
    config::save_role_profile(&path, "night", &profile).unwrap();

    let reloaded = Config::load_strict(&options(temp.path())).unwrap();
    assert_eq!(reloaded.routing, routing);
    assert_eq!(
        attributes(&reloaded.routing.routes["renamed"]),
        expected_top
    );
    assert_eq!(
        attributes(&reloaded.role_profiles["night"].routing.routes["sol"]),
        [
            (ModelSpeed::Fast, DaybreakAccess::Blue),
            (ModelSpeed::Standard, DaybreakAccess::Off),
        ]
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        text.matches("daybreak = ").count(),
        3,
        "defaults are not written: {text}"
    );
    assert_eq!(text.matches("speed = ").count(), 3, "{text}");
}

// Given: a saved route with two rows that differ only by an attribute, then reordered
// When: saved and reloaded / Then: the new order is kept; rows are never merged
#[test]
fn reordering_rows_that_differ_only_by_an_attribute_is_kept() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("config.toml");
    std::fs::write(&path, BASE).unwrap();
    let mut routing = Config::load_strict(&options(temp.path())).unwrap().routing;
    routing.routes.get_mut("sol").unwrap().reverse();
    config::save_routing(&path, &routing).unwrap();
    let reloaded = Config::load_strict(&options(temp.path())).unwrap();
    assert_eq!(reloaded.routing.routes["sol"].len(), 4);
    assert_eq!(reloaded.routing, routing);
    assert_eq!(
        attributes(&reloaded.routing.routes["sol"]).first(),
        Some(&(ModelSpeed::Fast, DaybreakAccess::Off))
    );
}
