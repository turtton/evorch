//! The Evaluator's approval requests: their whole input is read without the Show full input
//! button, and once it is there the card lays out what an evaluation costs, which samples
//! replay and what the candidate changes, with the request's text below and the raw input
//! folded. Only an approval of the Evaluator tool the input names is laid out.
use egui_kittest::kittest::{NodeT, Queryable};
use serde_json::json;

use super::*;

/// The Evaluator's text for a target and two regression samples, at its full length.
const SUMMARY: &str = include_str!("../../../visual-support/eval-start-summary.txt");
/// The overview sent with it: three samples and three role changes.
const OVERVIEW: &str = include_str!("../../../visual-support/eval-start-overview.json");

fn start_input_with(overview: serde_json::Value) -> String {
    json!({"kind": "eval_start", "summary": SUMMARY, "overview": overview}).to_string()
}

/// A target sample alone, with one role change.
fn start_input() -> String {
    start_input_with(json!({
        "estimated_total": "$1.9200",
        "replays": 4,
        "samples": [{
            "thread_id": "thr-1", "purpose": "target",
            "problem": "ログイン後のリダイレクトが next を無視する",
            "repeat": 2, "replays": 4, "original_cost": "$0.4800", "estimated_cost": "$1.9200",
        }],
        "changed_roles": [{
            "role": "worker", "baseline": ["codex/gpt-5.2"], "candidate": ["codex/gpt-5.3-codex"],
        }],
        "changed_tool_descriptions": [],
        "affected_roles": ["worker"],
        "models": ["codex/gpt-5.2", "codex/gpt-5.3-codex"],
        "common_overlay": false,
    }))
}

/// Two regression samples beside the target, three role changes and a tool description.
fn start_input_with_regressions() -> String {
    let mut overview: serde_json::Value = serde_json::from_str(OVERVIEW).unwrap();
    overview["changed_tool_descriptions"] =
        json!([{"tool": "apply_patch", "model": "codex/gpt-5.3-codex"}]);
    start_input_with(overview)
}

/// thr-1, in a window of `size`, waiting on ap-1, an approval of `tool`, and nothing else;
/// the core is `connected` from the first frame.
fn screen_asking(tool: &str, size: egui::Vec2, connected: bool) -> Screen {
    let tool = tool.to_owned();
    screen_from(
        size,
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        move |shared| {
            shared.connected = connected;
            shared.cache.questions.clear();
            shared
                .cache
                .approvals
                .get_mut("ap-1")
                .expect("the fixture's approval")
                .tool_name = tool;
        },
    )
}

/// What the screen sent besides the workspace queries, over the frames it took to settle
/// and three more.
fn settled(screen: &mut Screen) -> Vec<Action> {
    let mut actions = screen.settle();
    screen.harness.run_steps(3);
    actions.extend(drained(screen));
    actions
}

fn drained(screen: &mut Screen) -> Vec<Action> {
    let mut actions = Vec::new();
    while let Ok(action) = screen.actions.try_recv() {
        actions.push(action);
    }
    actions
}

/// [`screen_asking`] at 1440×900, settled.
fn asking(tool: &str) -> (Screen, Vec<Action>) {
    let mut screen = screen_asking(tool, egui::vec2(1440.0, 900.0), true);
    let actions = settled(&mut screen);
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

fn read(screen: &mut Screen, input: String) {
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .approval_inputs
        .insert("ap-1".into(), input);
    screen.harness.run_steps(3);
}

// Given: thr-1 waiting on an approval of each Evaluator tool, its input not read yet, while
//        the core is not connected
// When: the core connects and the conversation is drawn over several frames
// Then: nothing is asked before the connection, the whole input is asked for once after it
//       without a click, Approve stays disabled until it arrives, and if it never does,
//       Show full input still asks for it again
#[test]
fn an_evaluation_approval_reads_its_whole_input_unasked_once() {
    for tool in ["eval_start", "eval_apply_config"] {
        let mut screen = screen_asking(tool, egui::vec2(1440.0, 900.0), false);
        screen.harness.run_steps(3);
        assert_eq!(
            input_reads(&drained(&mut screen)),
            Vec::<String>::new(),
            "{tool}"
        );
        screen.shared.lock().unwrap().connected = true;
        assert_eq!(input_reads(&settled(&mut screen)), ["ap-1"], "{tool}");
        screen.harness.run_steps(3);
        assert_eq!(
            input_reads(&drained(&mut screen)),
            Vec::<String>::new(),
            "{tool}"
        );
        assert!(approve_disabled(&screen), "{tool}");
        screen
            .harness
            .get_by_label_contains("Show full input")
            .click();
        screen.harness.run_steps(2);
        assert_eq!(input_reads(&drained(&mut screen)), ["ap-1"], "{tool}");
    }
}

// Given: an eval_start approval whose input was asked for and never arrived
// When: a reconnect brings a new projection that still has the approval pending
// Then: its input is asked for again, once
#[test]
fn a_new_projection_reads_a_pending_evaluation_input_again() {
    let (mut screen, actions) = asking("eval_start");
    assert_eq!(input_reads(&actions), ["ap-1"]);
    {
        let mut shared = screen.shared.lock().unwrap();
        let cache = shared.cache.clone();
        shared.replace_projection(cache);
    }
    screen.harness.run_steps(3);
    let mut again = drained(&mut screen);
    screen.harness.run_steps(3);
    again.extend(drained(&mut screen));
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

/// The labels of `screen` that must be in sight, whose rects are not above the
/// conversation's header nor below its composer.
fn assert_in_sight(screen: &Screen, labels: &[&str]) {
    let top = screen
        .harness
        .get_by_label_contains("Total cost (incl. subagents)")
        .rect()
        .max
        .y;
    let bottom = screen.harness.get_by_label("Queue").rect().min.y;
    for label in labels {
        let rect = screen.harness.get_by_label(label).rect();
        assert!(
            rect.min.y >= top && rect.max.y <= bottom,
            "{label} at {rect:?} is outside the transcript {top}..{bottom}"
        );
    }
}

// Given: thr-1 in a 1024×768 window, waiting on an eval_start approval
// When: its whole input, with a full-length request text and the overview, has been read
// Then: the cost with what it leaves out, the sample, the role change and Approve are in
//       sight together, the request's text scrolls below the overview, the raw input is
//       folded, and Approve is enabled
#[test]
fn an_evaluation_start_shows_its_cost_samples_and_changes_with_approve() {
    let mut screen = screen_asking("eval_start", egui::vec2(1024.0, 768.0), true);
    settled(&mut screen);
    read(&mut screen, start_input());
    for label in [
        "Estimated cost",
        "$1.9200",
        "for 4 replays, baseline and candidate",
        "Target · thr-1 — ログイン後のリダイレクトが next を無視する",
        "2 × baseline and candidate = 4 replays · original $0.4800 → estimated $1.9200",
        "worker: codex/gpt-5.2 → codex/gpt-5.3-codex",
        "Models the agents run on: codex/gpt-5.2, codex/gpt-5.3-codex",
        SUMMARY,
    ] {
        screen.harness.get_by_label(label);
    }
    screen
        .harness
        .get_by_label_contains("the simulated user and the judge are billed separately");
    assert_in_sight(&screen, &["Estimated cost", "$1.9200", "Approve"]);
    let raw = start_input();
    assert!(screen.harness.query_by_label(&raw).is_none());
    assert!(!approve_disabled(&screen));
    screen.capture("eval-start-approval");
    screen.harness.get_by_label("Raw input").click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label(&raw);
}

// Given: thr-1 in a 1024×768 window, waiting on an eval_start approval with two regression
//        samples, three role changes and a tool description change
// When: its whole input has been read
// Then: the cost, the target sample, the first role change and Approve are in sight
//       together; the other samples and changes scroll within their lists
#[test]
fn an_evaluation_with_regression_samples_keeps_its_overview_beside_approve() {
    let mut screen = screen_asking("eval_start", egui::vec2(1024.0, 768.0), true);
    settled(&mut screen);
    read(&mut screen, start_input_with_regressions());
    for label in [
        "Samples · 2 regression",
        "Regression · thr-4 — ランディングページの文言を更新する",
        "roles.planner: codex/gpt-5.2 → claude/claude-sonnet-5-5",
        "apply_patch tool description for codex/gpt-5.3-codex",
    ] {
        screen.harness.get_by_label(label);
    }
    assert_in_sight(
        &screen,
        &[
            "Estimated cost",
            "$2.8400",
            "Samples · 2 regression",
            "Target · thr-1 — ログイン後のリダイレクトが next を無視する",
            "worker: codex/gpt-5.2 → codex/gpt-5.3-codex",
            "Approve",
        ],
    );
    assert!(!approve_disabled(&screen));
    screen.capture("eval-start-approval-regressions");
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
        read(&mut screen, input.to_string());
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

// Given: an eval_start-shaped input under an approval of another tool: an MCP tool whose
//        arguments the agent chose, or the other Evaluator tool
// When: the input has been read
// Then: it is drawn raw, as the tool's own arguments, with no overview and nothing folded
#[test]
fn an_evaluation_shaped_input_of_another_tool_stays_raw() {
    for tool in ["mcp__notes__write", "eval_apply_config"] {
        let (mut screen, _) = asking(tool);
        let raw = start_input();
        read(&mut screen, raw.clone());
        screen.harness.get_by_label(&raw);
        assert!(
            screen.harness.query_by_label("Estimated cost").is_none(),
            "{tool}"
        );
        assert!(
            screen.harness.query_by_label("Raw input").is_none(),
            "{tool}"
        );
    }
}

// Given: a read input that is not an Evaluator request
// When: drawn / Then: it is shown raw, as before
#[test]
fn an_input_of_another_shape_stays_raw() {
    let (mut screen, _) = asking("eval_start");
    let raw = r#"{"kind":"eval_start","summary":3}"#;
    read(&mut screen, raw.into());
    screen.harness.get_by_label(raw);
    assert!(screen.harness.query_by_label("Raw input").is_none());
}
