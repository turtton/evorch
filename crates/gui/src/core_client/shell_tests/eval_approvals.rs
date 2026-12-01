//! The Evaluator's approval requests: their whole input is read without the Show full input
//! button, and once it is there the card lays out what an evaluation costs, which samples
//! replay and what the candidate changes, with the request's text below and the raw input
//! folded.
use egui_kittest::kittest::{NodeT, Queryable};
use serde_json::json;

use super::*;

const SUMMARY: &str = "Start an evaluation of a candidate configuration (ADR 0036).\n\nTarget sample thread-1: skipped the failing test\nEstimated total: $8.0000";

fn start_input() -> String {
    json!({
        "kind": "eval_start",
        "summary": SUMMARY,
        "overview": {
            "estimated_total": "$8.0000",
            "replays": 4,
            "samples": [{
                "thread_id": "thread-1", "purpose": "target", "problem": "skipped the failing test",
                "repeat": 2, "replays": 4, "original_cost": "$2.0000", "estimated_cost": "$8.0000",
            }],
            "changed_roles": [{"role": "worker", "baseline": ["main/gpt-a"], "candidate": ["main/gpt-b"]}],
            "changed_tool_descriptions": [],
            "affected_roles": ["worker"],
            "models": ["main/gpt-a", "main/gpt-b"],
            "common_overlay": false,
        },
    })
    .to_string()
}

/// thr-1 waiting on ap-1, an approval of `tool`, and what the screen sent besides the
/// workspace queries over the frames it took to settle and three more.
fn asking(tool: &str) -> (Screen, Vec<Action>) {
    let tool = tool.to_owned();
    let mut screen = screen_from(
        egui::vec2(1440.0, 900.0),
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        move |shared| {
            shared
                .cache
                .approvals
                .get_mut("ap-1")
                .expect("the fixture's approval")
                .tool_name = tool;
        },
    );
    let mut actions = screen.settle();
    screen.harness.run_steps(3);
    while let Ok(action) = screen.actions.try_recv() {
        actions.push(action);
    }
    (screen, actions)
}

fn input_reads(actions: &[Action]) -> Vec<String> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::ApprovalInput(approval) => Some(approval.id.to_string()),
            _ => None,
        })
        .collect()
}

fn approve_disabled(screen: &Screen) -> bool {
    screen
        .harness
        .get_by_label("Approve")
        .accesskit_node()
        .is_disabled()
}

// Given: thr-1 waiting on an eval_start approval whose input is not read yet
// When: the conversation is drawn over several frames
// Then: its whole input is asked for once without a click, Approve stays disabled until it
//       arrives, and if it never does, Show full input still asks for it again
#[test]
fn an_evaluation_approval_reads_its_whole_input_unasked_once() {
    let (mut screen, actions) = asking("eval_start");
    assert_eq!(input_reads(&actions), ["ap-1"]);
    assert!(approve_disabled(&screen));
    screen
        .harness
        .get_by_label_contains("Show full input")
        .click();
    screen.harness.run_steps(2);
    let mut again = Vec::new();
    while let Ok(action) = screen.actions.try_recv() {
        again.push(action);
    }
    assert_eq!(input_reads(&again), ["ap-1"]);
}

// Given: thr-1 waiting on a shell approval whose input is not read yet
// When: the conversation is drawn / Then: nothing is read until Show full input is pressed
#[test]
fn another_approval_waits_for_show_full_input() {
    let (screen, actions) = asking("shell");
    assert_eq!(input_reads(&actions), Vec::<String>::new());
    assert!(approve_disabled(&screen));
}

// Given: thr-1 waiting on an eval_start approval
// When: its whole input, with the overview, has been read
// Then: the cost, the sample, the role change and the request's text are drawn, the raw
//       input is folded, and Approve is enabled
#[test]
fn an_evaluation_start_shows_its_cost_samples_and_changes() {
    let (mut screen, _) = asking("eval_start");
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .approval_inputs
        .insert("ap-1".into(), start_input());
    screen.harness.run_steps(3);
    for label in [
        "Estimated cost",
        "$8.0000",
        "4 replays, baseline and candidate",
        "Target · thread-1 — skipped the failing test",
        "2 × baseline and candidate = 4 replays · original $2.0000 → estimated $8.0000",
        "worker: main/gpt-a → main/gpt-b",
        "Models the agents run on: main/gpt-a, main/gpt-b",
        SUMMARY,
    ] {
        screen.harness.get_by_label(label);
    }
    let raw = start_input();
    assert!(screen.harness.query_by_label(&raw).is_none());
    assert!(!approve_disabled(&screen));
    screen.capture("eval-start-approval");
    screen.harness.get_by_label("Raw input").click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label(&raw);
}

// Given: an eval_apply_config approval and an eval_start one whose overview is of another shape
// When: their whole input has been read
// Then: each shows its request's text with the raw input folded, and no overview
#[test]
fn an_evaluation_request_without_a_known_overview_shows_its_text() {
    for (tool, input) in [
        (
            "eval_apply_config",
            json!({"kind": "eval_apply_config", "summary": "Apply the adopted configuration.\n+[agents.worker]"}),
        ),
        (
            "eval_start",
            json!({"kind": "eval_start", "summary": "Apply the adopted configuration.\n+[agents.worker]", "overview": {"estimated_total": 8}}),
        ),
    ] {
        let (mut screen, _) = asking(tool);
        screen
            .shared
            .lock()
            .unwrap()
            .cache
            .approval_inputs
            .insert("ap-1".into(), input.to_string());
        screen.harness.run_steps(3);
        screen
            .harness
            .get_by_label("Apply the adopted configuration.\n+[agents.worker]");
        screen.harness.get_by_label("Raw input");
        assert!(
            screen.harness.query_by_label("Estimated cost").is_none(),
            "{tool}"
        );
        assert!(!approve_disabled(&screen));
    }
}

// Given: a read input that is not an Evaluator request
// When: drawn / Then: it is shown raw, as before
#[test]
fn an_input_of_another_shape_stays_raw() {
    let (mut screen, _) = asking("eval_start");
    let raw = r#"{"kind":"eval_start","summary":3}"#;
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .approval_inputs
        .insert("ap-1".into(), raw.into());
    screen.harness.run_steps(3);
    screen.harness.get_by_label(raw);
    assert!(screen.harness.query_by_label("Raw input").is_none());
}
