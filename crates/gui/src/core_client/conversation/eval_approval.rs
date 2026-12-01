//! The Evaluator's `eval_apply_config` approval laid out for reading. Its input is
//! `{"kind", "summary"}`: the summary is drawn as its text, with its line breaks,
//! and the raw input stays one fold away. Anything else is drawn raw, as before.

use egui::Ui;
use serde::Deserialize;

use crate::panes::transcript_widgets::full_input;

/// The tools whose approval input is read without being asked: the card is only
/// readable once the whole input is there.
pub(super) fn reads_input_unasked(tool_name: &str) -> bool {
    tool_name == "eval_apply_config"
}

#[derive(Debug, Deserialize)]
struct Input {
    kind: String,
    summary: String,
}

/// The summary of `input`, when the approval is of the Evaluator tool the input's
/// kind names. Another tool's arguments can carry the same fields, so the shape
/// alone never decides: that input stays raw.
fn parse(tool_name: &str, input: &str) -> Option<String> {
    if !reads_input_unasked(tool_name) {
        return None;
    }
    let input: Input = serde_json::from_str(input).ok()?;
    (input.kind == tool_name).then_some(input.summary)
}

/// Draws `input` as the Evaluator request of an approval of `tool_name`; false when
/// it is not one, so the caller draws it raw.
pub(super) fn show(ui: &mut Ui, tool_name: &str, input: &str) -> bool {
    let Some(summary) = parse(tool_name, input) else {
        return false;
    };
    full_input(ui, &summary);
    egui::CollapsingHeader::new("Raw input")
        .id_salt("raw-input")
        .show(ui, |ui| full_input(ui, input));
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Given: an eval_apply_config input / When: parsed / Then: its summary is read
    #[test]
    fn an_applied_configuration_reads_its_summary() {
        let input = json!({"kind": "eval_apply_config", "summary": "Apply.\n+x"}).to_string();
        assert_eq!(
            parse("eval_apply_config", &input).as_deref(),
            Some("Apply.\n+x")
        );
    }

    // Given: inputs that are not an Evaluator request
    // When: parsed / Then: none is taken, so the card draws them raw
    #[test]
    fn other_inputs_stay_raw() {
        for input in [
            r#"{"command":"cargo test"}"#.to_owned(),
            json!({"kind": "shell", "summary": "x"}).to_string(),
            json!({"kind": "eval_apply_config", "summary": 3}).to_string(),
            "{\"kind\":\"eval_apply_config\",\"summ".to_owned(),
        ] {
            assert_eq!(parse("eval_apply_config", &input), None, "{input}");
        }
    }

    // Given: an Evaluator-shaped input under an approval of another tool, such as an MCP
    //        tool whose arguments the agent chose
    // When: parsed / Then: none is taken, so the tool's real arguments are drawn raw
    #[test]
    fn the_shape_alone_does_not_make_an_evaluator_request() {
        let apply = json!({"kind": "eval_apply_config", "summary": "Apply."}).to_string();
        for tool in ["mcp__notes__write", "shell", "eval_start"] {
            assert_eq!(parse(tool, &apply), None, "{tool}");
        }
    }
}
