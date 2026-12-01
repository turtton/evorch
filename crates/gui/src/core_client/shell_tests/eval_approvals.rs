//! The Evaluator's approval requests: their whole input is read without the Show full input
//! button, and once it is there the card lays out what an evaluation costs, which samples
//! replay and what the candidate changes, with the request's text and the raw input
//! folded. Only an approval of the Evaluator tool the input names is laid out.
use egui_kittest::kittest::{NodeT, Queryable};
use serde_json::json;

use super::*;

/// The Evaluator's text for a target and two regression samples, at its full length.
const SUMMARY: &str = include_str!("../../../visual-support/eval-start-summary.txt");
/// The overview sent with it: three samples and three role changes.
const OVERVIEW: &str = include_str!("../../../visual-support/eval-start-overview.json");

fn start_input_with(summary: &str, overview: serde_json::Value) -> String {
    json!({"kind": "eval_start", "summary": summary, "overview": overview}).to_string()
}

/// The Evaluator's text for the target sample alone, as [`start_input`]'s overview says.
const SINGLE_SUMMARY: &str = "Start an evaluation of a candidate configuration (ADR 0036).

Target sample thr-1: ログイン後のリダイレクトが next を無視する
  2 × baseline and candidate = 4 replays; original $0.4800 → estimated $1.9200
  pinned: sample 3f9a2c41d0be, inputs 9c01e7aa52f3

Estimated total: $1.9200

Cost and limits:
Runs: 4 replays (1 threads × baseline and candidate × repeat), each replaying the whole thread with a simulated user, then 2 judged pairs.
Models the agents run on: codex/gpt-5.2, codex/gpt-5.3-codex
Billed separately, in neither figure above: the simulated user (codex/gpt-5.2) and the judge (codex/gpt-5.2).

Roles the candidate changes:
  worker: codex/gpt-5.2 → codex/gpt-5.3-codex
Roles the changes can reach: worker

Candidate overlay:
[agents.worker]
profile = \"codex\"
model = \"gpt-5.3-codex\"";

/// A target sample alone, with one role change.
fn start_input() -> String {
    start_input_with(
        SINGLE_SUMMARY,
        json!({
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
        }),
    )
}

/// Two regression samples beside the target, three role changes and a tool description.
fn start_input_with_regressions() -> String {
    let mut overview: serde_json::Value = serde_json::from_str(OVERVIEW).unwrap();
    overview["changed_tool_descriptions"] =
        json!([{"tool": "apply_patch", "model": "codex/gpt-5.3-codex"}]);
    start_input_with(SUMMARY, overview)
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

/// Opens the folded section `header` of the card.
fn unfold(screen: &mut Screen, header: &str) {
    screen.harness.get_by_label(header).click();
    screen.harness.run_steps(3);
}

// Given: thr-1 in a 1024×768 window, waiting on an eval_start approval
// When: its whole input, with the overview, has been read
// Then: the cost with what it leaves out, the target sample, the role change and Approve are
//       in sight together, the request's text and the raw input are folded, and Approve is
//       enabled; unfolded, they show the text with its line breaks and the raw input
#[test]
fn an_evaluation_start_shows_its_cost_samples_and_changes_with_approve() {
    let mut screen = screen_asking("eval_start", egui::vec2(1024.0, 768.0), true);
    settled(&mut screen);
    read(&mut screen, start_input());
    for label in [
        "Samples",
        "What the candidate changes · 1",
        "Models the agents run on: codex/gpt-5.2, codex/gpt-5.3-codex",
    ] {
        screen.harness.get_by_label(label);
    }
    screen
        .harness
        .get_by_label_contains("For 4 replays, baseline and candidate. Replays only: the simulated user and the judge are billed separately");
    assert_in_sight(
        &screen,
        &[
            "Estimated cost",
            "$1.9200",
            "Target · thr-1 — ログイン後のリダイレクトが next を無視する",
            "worker: codex/gpt-5.2 → codex/gpt-5.3-codex",
            "Approve",
        ],
    );
    let raw = start_input();
    for folded in [SINGLE_SUMMARY, raw.as_str()] {
        assert!(screen.harness.query_by_label(folded).is_none());
    }
    assert!(!approve_disabled(&screen));
    screen.capture("eval-start-approval");
    unfold(&mut screen, "Full summary");
    screen.harness.get_by_label(SINGLE_SUMMARY);
    unfold(&mut screen, "Raw input");
    screen.harness.get_by_label(&raw);
}

/// The windows the overview is checked in.
const SIZES: [(f32, f32); 2] = [(1024.0, 768.0), (1440.0, 900.0)];

/// The most the input can put between the estimated amount and the Approve button:
/// the fixed note under the amount (two lines at 1024 pt) and the frame's margins.
const AMOUNT_TO_APPROVE: f32 = 64.0;

fn waiting_on(input: String, (width, height): (f32, f32)) -> Screen {
    let mut screen = screen_asking("eval_start", egui::vec2(width, height), true);
    settled(&mut screen);
    read(&mut screen, input);
    screen
}

// Given: thr-1 in a 1024×768 and a 1440×900 window, waiting on an eval_start approval with
//        two regression samples, three role changes and a tool description change
// When: its whole input has been read
// Then: the cost, the target sample, every change and Approve are in sight together; the
//       regression samples' details are folded and unfold with their costs
#[test]
fn an_evaluation_with_regression_samples_keeps_its_overview_beside_approve() {
    for size in SIZES {
        let mut screen = waiting_on(start_input_with_regressions(), size);
        assert_in_sight(
            &screen,
            &[
                "Estimated cost",
                "$2.8400",
                "Samples · 2 regression",
                "Target · thr-1 — ログイン後のリダイレクトが next を無視する",
                "What the candidate changes · 4",
                "worker: codex/gpt-5.2 → codex/gpt-5.3-codex",
                "roles.reviewer: claude/claude-sonnet-5-5 → codex/gpt-5.3-codex",
                "roles.planner: codex/gpt-5.2 → claude/claude-sonnet-5-5",
                "apply_patch tool description for codex/gpt-5.3-codex",
                "Approve",
            ],
        );
        let regression = "Regression · thr-4 — ランディングページの文言を更新する";
        assert!(screen.harness.query_by_label(regression).is_none());
        assert!(!approve_disabled(&screen));
        if size.0 < 1440.0 {
            screen.capture("eval-start-approval-regressions");
        }
        unfold(&mut screen, "Sample details");
        screen.harness.get_by_label(regression);
        screen.harness.get_by_label(
            "1 × baseline and candidate = 2 replays · original $0.1500 → estimated $0.3000",
        );
    }
}

// Given: thr-1 in a 1024×768 and a 1440×900 window, waiting on an eval_start approval whose
//        candidate changes three roles that each fall back to a second model, and a fourth
//        that keeps its first model and changes only its fallback
// When: its whole input has been read
// Then: the cost, the target sample, each role's line and Approve are in sight together, and
//       each line is drawn uncut with both first models, its fallbacks dropped first, then
//       their counts, where the row is too narrow for them
#[test]
fn roles_with_fallbacks_keep_both_first_models_beside_approve() {
    let mut overview: serde_json::Value = serde_json::from_str(OVERVIEW).unwrap();
    overview["changed_roles"] = json!([
        {"role": "worker", "baseline": ["codex/gpt-5.2", "claude/claude-sonnet-5-5"],
         "candidate": ["codex/gpt-5.3-codex", "claude/claude-opus-5"]},
        {"role": "roles.reviewer", "baseline": ["claude/claude-sonnet-5-5", "codex/gpt-5.2"],
         "candidate": ["codex/gpt-5.3-codex", "claude/claude-sonnet-5-5"]},
        {"role": "roles.planner", "baseline": ["codex/gpt-5.2", "claude/claude-sonnet-5-5"],
         "candidate": ["claude/claude-opus-5", "codex/gpt-5.3-codex"]},
        {"role": "reviewer", "baseline": ["codex/gpt-5.3-codex", "claude/claude-sonnet-5-5"],
         "candidate": ["codex/gpt-5.3-codex", "codex/gpt-5.2"]},
    ]);
    for size in SIZES {
        let mut screen = waiting_on(start_input_with(SUMMARY, overview.clone()), size);
        assert_in_sight(
            &screen,
            &[
                "Estimated cost",
                "$2.8400",
                "Target · thr-1 — ログイン後のリダイレクトが next を無視する",
                "Approve",
            ],
        );
        for (role, baseline, candidate) in [
            ("worker", "codex/gpt-5.2", "codex/gpt-5.3-codex"),
            (
                "roles.reviewer",
                "claude/claude-sonnet-5-5",
                "codex/gpt-5.3-codex",
            ),
            ("roles.planner", "codex/gpt-5.2", "claude/claude-opus-5"),
        ] {
            let line = drawn_uncut(
                &screen,
                &[
                    format!("{role}: {baseline} (+1) → {candidate} (+1)"),
                    format!("{role}: {baseline} → {candidate}"),
                ],
            );
            assert_in_sight(&screen, &[&line]);
        }
        let primary = "codex/gpt-5.3-codex";
        let line = drawn_uncut(
            &screen,
            &[
                format!("reviewer: {primary}, claude/claude-sonnet-5-5 → {primary}, codex/gpt-5.2"),
                format!("reviewer: {primary} (+1) → {primary} (+1)"),
                format!("reviewer: {primary} → {primary}"),
            ],
        );
        assert_in_sight(&screen, &[&line]);
        if size.0 < 1440.0 {
            screen.capture("eval-start-approval-fallbacks");
        }
    }
}

/// The one of `lines` the screen draws, after checking it is drawn whole: its
/// width is the text's own, not cut to the row with "…". A label's accessible
/// name is the whole text even when it is cut, so the name alone proves nothing.
fn drawn_uncut(screen: &Screen, lines: &[String]) -> String {
    let drawn: Vec<&String> = lines
        .iter()
        .filter(|line| screen.harness.query_by_label(line).is_some())
        .collect();
    let [line] = drawn.as_slice() else {
        panic!("one of {lines:?} drawn, found {drawn:?}");
    };
    let ctx = &screen.harness.ctx;
    let font = egui::TextStyle::Body.resolve(&ctx.global_style());
    let natural = ctx.fonts_mut(|fonts| {
        fonts
            .layout_no_wrap((*line).clone(), font, egui::Color32::PLACEHOLDER)
            .size()
            .x
    });
    let width = screen.harness.get_by_label(line).rect().width();
    assert!(
        width + 0.5 >= natural,
        "{line:?} is drawn {width} pt wide, cut from {natural} pt"
    );
    (*line).clone()
}

// Given: thr-1 in a 1024×768 and a 1440×900 window, waiting on an eval_start approval past
//        every limit: six roles with three long model IDs a side, five regression samples,
//        a 200-character problem, ten roles reached and eight models
// When: its whole input has been read
// Then: the amount and Approve are in sight, no more than the fixed note apart, and every
//       line of the overview the input fills is one line high
#[test]
fn an_overview_past_every_limit_keeps_one_line_rows_and_the_cost_beside_approve() {
    let long = |side: &str, n: usize| -> Vec<String> {
        (1..=3)
            .map(|k| {
                format!("{side}-provider-profile/very-long-model-identifier-{n}-{k}-preview-2026")
            })
            .collect()
    };
    let problem = "あ".repeat(200);
    let mut samples = vec![json!({
        "thread_id": "thr-1", "purpose": "target", "problem": problem,
        "repeat": 2, "replays": 4, "original_cost": "$0.4800", "estimated_cost": "$1.9200",
    })];
    samples.extend((1..=5).map(|n| {
        json!({
            "thread_id": format!("thr-r{n}"), "purpose": "regression", "problem": "regression",
            "repeat": 1, "replays": 2, "original_cost": "$0.1000", "estimated_cost": "$0.2000",
        })
    }));
    let overview = json!({
        "estimated_total": "$3.9200",
        "replays": 14,
        "samples": samples,
        "changed_roles": (1..=6)
            .map(|n| json!({"role": format!("roles.role-{n}"), "baseline": long("base", n), "candidate": long("cand", n)}))
            .collect::<Vec<_>>(),
        "changed_tool_descriptions": [],
        "affected_roles": (1..=10).map(|n| format!("roles.role-{n}")).collect::<Vec<_>>(),
        "models": (1..=8).map(|n| format!("provider-{n}/very-long-model-identifier-{n}")).collect::<Vec<_>>(),
        "common_overlay": true,
    });
    let input = start_input_with(SUMMARY, overview);
    let parsed: serde_json::Value = serde_json::from_str(&input).unwrap();
    let roles = parsed["overview"]["changed_roles"].as_array().unwrap();
    let mut rows: Vec<String> = roles[..4]
        .iter()
        .map(|role| {
            let first = |side: &str| role[side][0].as_str().unwrap().to_owned();
            format!(
                "{}: {} → {}",
                role["role"].as_str().unwrap(),
                first("baseline"),
                first("candidate")
            )
        })
        .collect();
    rows.push(format!("Target · thr-1 — {}", "あ".repeat(200)));
    rows.push(format!(
        "Roles the changes can reach: {}",
        (1..=10)
            .map(|n| format!("roles.role-{n}"))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    rows.push(format!(
        "Models the agents run on: {}",
        (1..=8)
            .map(|n| format!("provider-{n}/very-long-model-identifier-{n}"))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    for size in SIZES {
        let screen = waiting_on(input.clone(), size);
        assert_in_sight(&screen, &["$3.9200", "Approve", "+2 more"]);
        let amount = screen.harness.get_by_label("$3.9200").rect();
        let approve = screen.harness.get_by_label("Approve").rect();
        let gap = approve.min.y - amount.max.y;
        assert!(
            (0.0..=AMOUNT_TO_APPROVE).contains(&gap),
            "{size:?}: the amount ends {gap} pt above Approve"
        );
        let line = screen
            .harness
            .get_by_label("Samples · 5 regression")
            .rect()
            .height();
        for row in &rows {
            let height = screen.harness.get_by_label(row).rect().height();
            assert!(
                height <= line + 1.0,
                "{size:?}: {row:?} is {height} pt high, more than one {line} pt line"
            );
        }
    }
}

// Given: an eval_start approval whose candidate changes six roles
// When: its whole input has been read
// Then: the first four changes are listed in full beside Approve and the other two fold
//       under "+2 more", which unfolds them
#[test]
fn changes_beyond_four_fold_under_more() {
    let mut overview: serde_json::Value = serde_json::from_str(OVERVIEW).unwrap();
    overview["changed_roles"] = (1..=6)
        .map(|n| json!({"role": format!("roles.r{n}"), "baseline": ["a/m"], "candidate": [format!("b/m{n}")]}))
        .collect();
    let mut screen = screen_asking("eval_start", egui::vec2(1024.0, 768.0), true);
    settled(&mut screen);
    read(&mut screen, start_input_with(SUMMARY, overview));
    assert_in_sight(
        &screen,
        &[
            "What the candidate changes · 6",
            "roles.r1: a/m → b/m1",
            "roles.r4: a/m → b/m4",
            "+2 more",
            "Approve",
        ],
    );
    assert!(
        screen
            .harness
            .query_by_label("roles.r5: a/m → b/m5")
            .is_none()
    );
    unfold(&mut screen, "+2 more");
    for label in ["roles.r5: a/m → b/m5", "roles.r6: a/m → b/m6"] {
        screen.harness.get_by_label(label);
    }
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
