use std::sync::Arc;

use super::*;
use crate::{Config, EvalCandidate, LoadOptions, resolve_prompt_sources};

fn body(text: &str) -> PromptBody {
    PromptBody::new(text.into(), PromptSource::Inline)
}

fn with(prompts: PromptOverrides) -> Config {
    Config {
        eval_candidate: Some(Arc::new(EvalCandidate { prompts })),
        ..Config::default()
    }
}

#[test]
fn a_candidate_replaces_only_the_named_bodies() {
    // Given: an override of a role whose name has no separator and of a category.
    let config = with(PromptOverrides {
        roles: [("web_researcher".to_owned(), body("web body"))].into(),
        categories: [("quick".to_owned(), body("quick body"))].into(),
    });

    // When: the sources are resolved with and without it.
    let mut expected = resolve_prompt_sources(&Config::default(), None).unwrap();
    let replaced = resolve_prompt_sources(&config, None).unwrap();

    // Then: only those two bodies differ.
    assert_ne!(replaced, expected);
    expected
        .role_baselines
        .insert("webresearcher".into(), "web body".into());
    expected
        .category_overlays
        .insert("quick".into(), "quick body".into());
    assert_eq!(replaced, expected);
}

#[test]
fn without_a_replacement_the_sources_and_their_printed_form_are_unchanged() {
    // The printed form is what an evaluation hashes, so it must not move either.
    let plain = resolve_prompt_sources(&Config::default(), None).unwrap();
    let empty = resolve_prompt_sources(&with(PromptOverrides::default()), None).unwrap();

    assert_eq!(format!("{plain:?}"), format!("{empty:?}"));
}

#[test]
fn every_role_key_names_a_baseline() {
    let sources = resolve_prompt_sources(&Config::default(), None).unwrap();
    let keys: std::collections::BTreeSet<String> = PROMPT_ROLE_KEYS
        .iter()
        .map(|role| role_baseline_key(role))
        .collect();

    assert_eq!(keys, sources.role_baselines.keys().cloned().collect());
}

#[test]
fn unknown_keys_and_oversized_bodies_are_invalid() {
    let limit = usize::try_from(MAX_PRESET_BYTES).unwrap();
    let role = |name: &str, text: &str| PromptOverrides {
        roles: [(name.to_owned(), body(text))].into(),
        ..PromptOverrides::default()
    };
    let category = |name: &str| PromptOverrides {
        categories: [(name.to_owned(), body("x"))].into(),
        ..PromptOverrides::default()
    };

    assert!(role("worker", &"x".repeat(limit)).validate().is_ok());
    let error = role("worker", &"x".repeat(limit + 1))
        .validate()
        .unwrap_err()
        .to_string();
    assert!(error.contains("too large"), "{error}");
    assert!(role("helper", "x").validate().is_err());
    assert!(category("helper").validate().is_err());
}

#[test]
fn a_printed_body_shows_its_hash_and_not_its_text() {
    let printed = format!("{:?}", body("the replacement text"));

    assert!(!printed.contains("the replacement text"), "{printed}");
    assert!(
        printed.contains(&body("the replacement text").sha256),
        "{printed}"
    );
}

#[test]
fn a_configuration_file_cannot_carry_a_candidate() {
    // Given: a user configuration that writes the section itself.
    let user = tempfile::tempdir().unwrap();
    std::fs::write(
        user.path().join("config.toml"),
        "version = 3\n[eval_candidate.roles.worker]\nprompt = \"x\"\n",
    )
    .unwrap();
    let options = LoadOptions {
        user_config_dir: Some(user.path().to_owned()),
        read_env: false,
        ..LoadOptions::default()
    };

    // Then: the lenient load ignores it and the strict load refuses it.
    assert!(Config::load(&options).unwrap().eval_candidate.is_none());
    let error = Config::load_strict(&options).unwrap_err().to_string();
    assert!(error.contains("eval_candidate"), "{error}");
}
