//! The Evaluator's approval requests laid out for reading. Their input is
//! `{"kind", "summary"}`, and `eval_start` adds an `overview` of what the
//! evaluation costs, which samples replay and what the candidate changes. The
//! overview is drawn at a glance, the summary as its text, and the raw input
//! stays one fold away. Anything else is drawn raw, as before.

use egui::{RichText, Ui};
use serde::Deserialize;

use crate::panes::transcript_widgets::full_input;
use crate::theme::text::muted;
use crate::theme::tokens::*;

/// The tools whose approval input is read without being asked: the card is only
/// readable once the whole input is there.
pub(super) fn reads_input_unasked(tool_name: &str) -> bool {
    matches!(tool_name, "eval_start" | "eval_apply_config")
}

#[derive(Debug, Deserialize)]
struct Input {
    kind: String,
    summary: String,
    #[serde(default)]
    overview: Option<serde_json::Value>,
}

#[derive(Debug, PartialEq, Deserialize)]
struct Overview {
    estimated_total: String,
    replays: u64,
    samples: Vec<Sample>,
    changed_roles: Vec<ChangedRole>,
    changed_tool_descriptions: Vec<ToolDescription>,
    affected_roles: Vec<String>,
    models: Vec<String>,
    common_overlay: bool,
}

#[derive(Debug, PartialEq, Deserialize)]
struct Sample {
    thread_id: String,
    purpose: String,
    problem: String,
    repeat: u64,
    replays: u64,
    original_cost: String,
    estimated_cost: String,
}

#[derive(Debug, PartialEq, Deserialize)]
struct ChangedRole {
    role: String,
    baseline: Vec<String>,
    candidate: Vec<String>,
}

#[derive(Debug, PartialEq, Deserialize)]
struct ToolDescription {
    tool: String,
    model: String,
}

#[derive(Debug, PartialEq)]
struct Parsed {
    summary: String,
    /// `None` when the request has none or it is not the shape this client knows.
    overview: Option<Overview>,
}

/// How many changes are listed; the rest fold under "+N more".
const CHANGES_SHOWN: usize = 4;

/// What the estimate leaves out, as the request's own cost section says.
const BILLED_SEPARATELY: &str = "Replays only: the simulated user and the judge are billed \
separately (see Cost and limits in the full summary)";

/// The Evaluator request of `input`, when the approval is of the Evaluator tool it
/// names. Another tool's arguments can carry the same fields, so the shape alone
/// never decides: that input stays raw.
fn parse(tool_name: &str, input: &str) -> Option<Parsed> {
    if !reads_input_unasked(tool_name) {
        return None;
    }
    let input: Input = serde_json::from_str(input).ok()?;
    if input.kind != tool_name {
        return None;
    }
    let overview = (input.kind == "eval_start")
        .then_some(input.overview)
        .flatten()
        .and_then(|value| serde_json::from_value(value).ok());
    Some(Parsed {
        summary: input.summary,
        overview,
    })
}

/// Draws `input` as the Evaluator request of an approval of `tool_name`; false when
/// it is not one, so the caller draws it raw.
///
/// With an overview, the folded request text and raw input come first and the
/// overview ends with the cost, so the cost sits right above the Approve button
/// whatever the input holds and whichever fold is open.
pub(super) fn show(ui: &mut Ui, tool_name: &str, input: &str) -> bool {
    let Some(parsed) = parse(tool_name, input) else {
        return false;
    };
    match &parsed.overview {
        Some(overview) => {
            egui::CollapsingHeader::new("Full summary")
                .id_salt("full-summary")
                .show(ui, |ui| full_input(ui, &parsed.summary));
            raw_input(ui, input);
            overview_panel(ui, overview);
        }
        None => {
            full_input(ui, &parsed.summary);
            raw_input(ui, input);
        }
    }
    true
}

fn raw_input(ui: &mut Ui, input: &str) {
    egui::CollapsingHeader::new("Raw input")
        .id_salt("raw-input")
        .show(ui, |ui| full_input(ui, input));
}

fn models(list: &[String]) -> String {
    if list.is_empty() {
        "-".into()
    } else {
        list.join(", ")
    }
}

/// One side of a role's change in short: its first model and how many follow.
fn side(list: &[String]) -> String {
    match list {
        [] => "-".into(),
        [only] => only.clone(),
        [first, rest @ ..] => format!("{first} (+{})", rest.len()),
    }
}

/// A role's change in one line, the longest first: both sides' first models with
/// how many follow, then without. When the first models are the same the
/// difference is in the rest, so every model is named first.
fn role_lines(role: &ChangedRole) -> Vec<String> {
    let line =
        |baseline: String, candidate: String| format!("{}: {baseline} → {candidate}", role.role);
    let first = |list: &[String]| list.first().cloned().unwrap_or_else(|| "-".into());
    let mut lines = Vec::new();
    if role.baseline.first() == role.candidate.first() {
        lines.push(line(models(&role.baseline), models(&role.candidate)));
    }
    lines.push(line(side(&role.baseline), side(&role.candidate)));
    lines.push(line(first(&role.baseline), first(&role.candidate)));
    lines.dedup();
    lines
}

fn wrapped(ui: &mut Ui, text: RichText) {
    ui.add(egui::Label::new(text).wrap());
}

/// `text` in one line, cut with "…" when it does not fit; `full` on hover.
/// A cut label senses hover and would take the hovered widget's color, so `text`
/// brings its own.
fn one_line(ui: &mut Ui, text: RichText, full: &str) {
    ui.add(egui::Label::new(text).truncate())
        .on_hover_text(full);
}

fn plain(text: &str) -> RichText {
    RichText::new(text).color(palette().TEXT)
}

/// The first of `lines` that fits the row uncut, else the last, which
/// [`one_line`] cuts.
fn fitting<'a>(ui: &Ui, lines: &'a [String]) -> &'a str {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let room = ui.available_width();
    lines
        .iter()
        .find(|line| {
            ui.painter()
                .layout_no_wrap((*line).clone(), font.clone(), palette().TEXT)
                .size()
                .x
                <= room
        })
        .or(lines.last())
        .map_or("", String::as_str)
}

fn purpose(sample: &Sample) -> &str {
    match sample.purpose.as_str() {
        "target" => "Target",
        "regression" => "Regression",
        other => other,
    }
}

/// A change of the candidate: the ways to say it in one line, the longest first,
/// and in full.
struct Change {
    lines: Vec<String>,
    full: String,
}

/// Each change: a role's models before and after, or a tool whose description
/// changes for a model.
fn change_lines(overview: &Overview) -> Vec<Change> {
    let roles = overview.changed_roles.iter().map(|role| Change {
        lines: role_lines(role),
        full: format!(
            "{}: {} → {}",
            role.role,
            models(&role.baseline),
            models(&role.candidate)
        ),
    });
    let tools = overview.changed_tool_descriptions.iter().map(|change| {
        let line = format!("{} tool description for {}", change.tool, change.model);
        Change {
            lines: vec![line.clone()],
            full: line,
        }
    });
    roles.chain(tools).collect()
}

fn overview_panel(ui: &mut Ui, overview: &Overview) {
    egui::Frame::new()
        .fill(palette().CANVAS)
        .corner_radius(R_SM)
        .inner_margin(SP_2)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            samples(ui, overview);
            ui.add_space(SP_1);
            changes(ui, overview);
            ui.add_space(SP_2);
            cost(ui, overview);
        });
}

/// The estimate and what it leaves out, in a height no input changes.
fn cost(ui: &mut Ui, overview: &Overview) {
    ui.horizontal(|ui| {
        ui.label(muted("Estimated cost"));
        one_line(
            ui,
            plain(&overview.estimated_total).strong().size(FONT_H3),
            &overview.estimated_total,
        );
    });
    wrapped(
        ui,
        muted(format!(
            "For {} replays, baseline and candidate. {BILLED_SEPARATELY}",
            overview.replays
        )),
    );
}

/// The target sample in one line; every sample with its replays and costs folds below.
fn samples(ui: &mut Ui, overview: &Overview) {
    let regression = overview
        .samples
        .iter()
        .filter(|sample| sample.purpose == "regression")
        .count();
    ui.label(
        RichText::new(match regression {
            0 => "Samples".to_owned(),
            count => format!("Samples · {count} regression"),
        })
        .strong(),
    );
    if let Some(target) = overview
        .samples
        .iter()
        .find(|sample| sample.purpose == "target")
    {
        let line = format!("Target · {} — {}", target.thread_id, target.problem);
        one_line(ui, plain(&line), &line);
    }
    egui::CollapsingHeader::new("Sample details")
        .id_salt("sample-details")
        .show(ui, |ui| {
            for sample in &overview.samples {
                wrapped(
                    ui,
                    RichText::new(format!(
                        "{} · {} — {}",
                        purpose(sample),
                        sample.thread_id,
                        sample.problem
                    )),
                );
                wrapped(
                    ui,
                    muted(format!(
                        "{} × baseline and candidate = {} replays · original {} → estimated {}",
                        sample.repeat, sample.replays, sample.original_cost, sample.estimated_cost
                    )),
                );
            }
        });
}

/// The first [`CHANGES_SHOWN`] changes, one line each, the rest under "+N more",
/// then what they reach and the models the agents run on, one line each.
fn changes(ui: &mut Ui, overview: &Overview) {
    let lines = change_lines(overview);
    ui.label(
        RichText::new(match lines.len() {
            0 => "What the candidate changes".to_owned(),
            count => format!("What the candidate changes · {count}"),
        })
        .strong(),
    );
    if lines.is_empty() {
        wrapped(ui, muted("No role moves to another model, route or preset"));
    }
    for change in lines.iter().take(CHANGES_SHOWN) {
        let line = fitting(ui, &change.lines);
        one_line(ui, plain(line), &change.full);
    }
    if lines.len() > CHANGES_SHOWN {
        egui::CollapsingHeader::new(format!("+{} more", lines.len() - CHANGES_SHOWN))
            .id_salt("more-changes")
            .show(ui, |ui| {
                for change in &lines[CHANGES_SHOWN..] {
                    wrapped(ui, RichText::new(&change.full));
                }
            });
    }
    let reach = format!(
        "Roles the changes can reach: {}",
        models(&overview.affected_roles)
    );
    one_line(ui, muted(reach.as_str()), &reach);
    let agents = format!("Models the agents run on: {}", models(&overview.models));
    one_line(ui, muted(agents.as_str()), &agents);
    if overview.common_overlay {
        wrapped(
            ui,
            muted("A common overlay applies to both baseline and candidate"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn start_input(overview: serde_json::Value) -> String {
        json!({"kind": "eval_start", "summary": "Start an evaluation.\nEstimated total: $8.0000", "overview": overview})
            .to_string()
    }

    fn overview() -> serde_json::Value {
        json!({
            "estimated_total": "$8.0000",
            "replays": 4,
            "samples": [{
                "thread_id": "thread-1", "purpose": "target", "problem": "skipped the failing test",
                "repeat": 2, "replays": 4, "original_cost": "$2.0000", "estimated_cost": "$8.0000",
            }],
            "changed_roles": [{"role": "worker", "baseline": ["main/a"], "candidate": ["main/b"]}],
            "changed_tool_descriptions": [],
            "affected_roles": ["worker"],
            "models": ["main/a", "main/b"],
            "common_overlay": false,
        })
    }

    // Given: an eval_start input with the overview the Evaluator sends
    // When: parsed / Then: the overview and the summary text are both read
    #[test]
    fn an_evaluation_start_reads_its_overview_and_summary() {
        let parsed = parse("eval_start", &start_input(overview())).unwrap();
        assert_eq!(
            parsed.summary,
            "Start an evaluation.\nEstimated total: $8.0000"
        );
        let overview = parsed.overview.unwrap();
        assert_eq!(overview.estimated_total, "$8.0000");
        assert_eq!(overview.samples[0].thread_id, "thread-1");
        assert_eq!(overview.changed_roles[0].candidate, ["main/b"]);
    }

    // Given: an eval_start input whose overview is missing or of another shape
    // When: parsed / Then: the summary is still read, with no overview
    #[test]
    fn an_unknown_overview_leaves_the_summary() {
        for overview in [json!(null), json!({"estimated_total": 8})] {
            let parsed = parse("eval_start", &start_input(overview)).unwrap();
            assert_eq!(parsed.overview, None);
        }
        let without = json!({"kind": "eval_start", "summary": "Start an evaluation."}).to_string();
        assert_eq!(parse("eval_start", &without).unwrap().overview, None);
    }

    // Given: an eval_apply_config input carrying an overview-shaped field
    // When: parsed / Then: only its summary is read
    #[test]
    fn an_applied_configuration_shows_only_its_summary() {
        let input =
            json!({"kind": "eval_apply_config", "summary": "Apply.\n+x", "overview": overview()})
                .to_string();
        let parsed = parse("eval_apply_config", &input).unwrap();
        assert_eq!(parsed.summary, "Apply.\n+x");
        assert_eq!(parsed.overview, None);
    }

    // Given: inputs that are not an Evaluator request
    // When: parsed / Then: none is taken, so the card draws them raw
    #[test]
    fn other_inputs_stay_raw() {
        for input in [
            r#"{"command":"cargo test"}"#.to_owned(),
            json!({"kind": "shell", "summary": "x"}).to_string(),
            json!({"kind": "eval_start", "summary": 3}).to_string(),
            "{\"kind\":\"eval_start\",\"summ".to_owned(),
        ] {
            assert_eq!(parse("eval_start", &input), None, "{input}");
        }
    }

    // Given: an Evaluator-shaped input under an approval of another tool, such as an MCP
    //        tool whose arguments the agent chose, or of the other Evaluator tool
    // When: parsed / Then: none is taken, so the tool's real arguments are drawn raw
    #[test]
    fn the_shape_alone_does_not_make_an_evaluator_request() {
        let start = start_input(overview());
        for tool in ["mcp__notes__write", "shell", "eval_apply_config"] {
            assert_eq!(parse(tool, &start), None, "{tool}");
        }
    }

    fn role(baseline: &[&str], candidate: &[&str]) -> ChangedRole {
        ChangedRole {
            role: "worker".into(),
            baseline: baseline.iter().map(|m| (*m).to_owned()).collect(),
            candidate: candidate.iter().map(|m| (*m).to_owned()).collect(),
        }
    }

    // Given: role changes with one model a side, with fallbacks, and with fallbacks only
    // When: said in one line
    // Then: the ways run from longest to shortest: every model when the first models are
    //       the same, then each side's first model with the count of the rest, then without
    #[test]
    fn a_role_change_keeps_both_sides_in_one_line() {
        for (change, lines) in [
            (role(&["a/x"], &["b/y"]), vec!["worker: a/x → b/y"]),
            (
                role(&["a/x", "c/z"], &["b/y", "c/z", "d/w"]),
                vec!["worker: a/x (+1) → b/y (+2)", "worker: a/x → b/y"],
            ),
            (
                role(&["a/x", "c/z"], &["a/x", "d/w"]),
                vec![
                    "worker: a/x, c/z → a/x, d/w",
                    "worker: a/x (+1) → a/x (+1)",
                    "worker: a/x → a/x",
                ],
            ),
            (role(&[], &["b/y"]), vec!["worker: - → b/y"]),
        ] {
            assert_eq!(role_lines(&change), lines);
        }
    }
}
