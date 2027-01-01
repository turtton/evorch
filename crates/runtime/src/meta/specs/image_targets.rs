//! The `delegate` target schema without hidden image targets (issue #1956).

use config::agent_categories::{CategoryId, VISUAL_GUIDANCE_WITHOUT_LOOKER};
use serde_json::{Value, json};

use super::{delegate_target_schema, delegate_target_schema_for};
use crate::compose::FrozenImageTargets;

const LOOKER_SPELLINGS: [&str; 2] = ["multimodal_looker", "multimodallooker"];

fn schema(multimodal_looker: bool, worker_visual: bool) -> Value {
    delegate_target_schema_for(&FrozenImageTargets {
        multimodal_looker,
        worker_visual,
    })
}

fn roles(schema: &Value) -> Vec<&str> {
    schema["anyOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|branch| branch["properties"]["role"]["const"].as_str().unwrap())
        .collect()
}

fn worker_category(schema: &Value) -> &Value {
    let branch = schema["anyOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|branch| branch["properties"]["role"]["const"] == "worker")
        .unwrap();
    &branch["properties"]["category"]
}

/// `full` with the looker branches removed, the expected result of hiding the looker alone
/// up to the visual guidance.
fn without_looker_branches(mut full: Value) -> Value {
    full["anyOf"].as_array_mut().unwrap().retain(|branch| {
        !LOOKER_SPELLINGS.contains(&branch["properties"]["role"]["const"].as_str().unwrap())
    });
    full
}

#[test]
fn nothing_hidden_offers_every_spelling() {
    let schema = schema(false, false);
    assert_eq!(schema, delegate_target_schema());
    for spelling in LOOKER_SPELLINGS {
        assert!(roles(&schema).contains(&spelling));
    }
}

#[test]
fn the_visual_guidance_is_the_looker_free_text_plus_the_looker_clause() {
    let guidance = CategoryId::Visual.public_guidance().unwrap();
    assert_eq!(
        guidance,
        format!(
            "{}; use multimodal_looker for image interpretation alone.",
            VISUAL_GUIDANCE_WITHOUT_LOOKER.strip_suffix('.').unwrap()
        )
    );
}

#[test]
fn hiding_the_looker_removes_both_spellings_and_its_mention_in_visual() {
    let full = delegate_target_schema();
    let hidden = schema(true, false);

    let mut expected = without_looker_branches(full.clone());
    let description = worker_category(&full)["description"]
        .as_str()
        .unwrap()
        .replace(
            CategoryId::Visual.public_guidance().unwrap(),
            VISUAL_GUIDANCE_WITHOUT_LOOKER,
        );
    let worker = expected["anyOf"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|branch| branch["properties"]["role"]["const"] == "worker")
        .unwrap();
    worker["properties"]["category"]["description"] = json!(description);

    assert_eq!(hidden, expected);
    assert!(!hidden.to_string().contains("multimodal"));
}

#[test]
fn hiding_visual_removes_only_that_category() {
    let full = delegate_target_schema();
    let hidden = schema(false, true);

    assert_eq!(roles(&hidden), roles(&full));
    let names = |schema: &Value| worker_category(schema)["enum"].as_array().unwrap().clone();
    let mut expected_names = names(&full);
    expected_names.retain(|name| name != "visual");
    assert_eq!(names(&hidden), expected_names);

    let full_description = worker_category(&full)["description"].as_str().unwrap();
    let visual = format!("visual: {} ", CategoryId::Visual.public_guidance().unwrap());
    assert!(full_description.contains(&visual));
    assert_eq!(
        worker_category(&hidden)["description"],
        json!(full_description.replace(&visual, ""))
    );
}

#[test]
fn hiding_both_removes_the_looker_and_visual() {
    let hidden = schema(true, true);

    assert_eq!(hidden, without_looker_branches(schema(false, true)));
    assert!(!hidden.to_string().contains("visual:"));
}
