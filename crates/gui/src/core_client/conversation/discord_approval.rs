//! The approval of a `discord_reply` with one line more in its destination (P5 mock 3/3): which
//! conversation the post it answers was handed to, and what that conversation reported. The line
//! comes from the `handed_off` field of the approval's input, which the core writes only when its
//! ledger ties the reply to one post of the conversation chosen now; without the field, or with one
//! that is not exactly that, nothing is drawn and the input is shown raw as it always was.
use egui::{RichText, Ui};
use workbench_protocol::namespaces::settings::DiscordReplyHandOff;

use super::super::discord_cards::outcome_style;
use crate::theme::icons;
use crate::theme::text::muted;
use crate::theme::tokens::FONT_SMALL;

const TOOL: &str = "discord_reply";

/// Whether the whole input of an approval of `tool_name` is read as soon as the card is up, so the
/// line is there without asking (Approve still waits for the whole input).
pub(super) fn reads_input_unasked(tool_name: &str) -> bool {
    tool_name == TOOL
}

/// The hand-off `input` carries, when it is the input of a `discord_reply` approval.
fn parse(tool_name: &str, input: &str) -> Option<DiscordReplyHandOff> {
    if tool_name != TOOL {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(input).ok()?;
    let hand_off: DiscordReplyHandOff =
        serde_json::from_value(value.as_object()?.get("handed_off")?.clone()).ok()?;
    hand_off.validate().ok()?;
    Some(hand_off)
}

/// **Handed off to** the conversation and what it reported, when the input says so.
pub(super) fn show(ui: &mut Ui, tool_name: &str, input: &str) {
    let Some(hand_off) = parse(tool_name, input) else {
        return;
    };
    let (word, color) = outcome_style(hand_off.reported);
    ui.horizontal_wrapped(|ui| {
        ui.label(
            muted(icons::with_icon(
                icons::ARROW_BEND_UP_RIGHT,
                "Handed off to",
            ))
            .size(FONT_SMALL),
        );
        ui.label(RichText::new(&hand_off.conversation).size(FONT_SMALL));
        ui.label(RichText::new(word).size(FONT_SMALL).color(color));
    })
    .response
    .on_hover_text(format!(
        "This reply is about what {} reported for this post",
        hand_off.conversation
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn input(handed_off: serde_json::Value) -> String {
        json!({"action": "Send one reply to a Discord message", "text": "Thanks!", "handed_off": handed_off})
            .to_string()
    }

    // Given: the hand-off the core writes
    // When: parsed under the reply tool and under another
    // Then: it is read only for the reply tool
    #[test]
    fn the_field_the_core_writes_is_read_for_the_reply_tool_only() {
        let text = input(json!({"conversation": "Release planning", "reported": "done"}));
        let read = parse("discord_reply", &text).unwrap();
        assert_eq!(read.conversation, "Release planning");
        for tool in ["discord_read", "shell", "mcp__notes__write"] {
            assert_eq!(parse(tool, &text), None, "{tool}");
        }
    }

    // Given: inputs whose field is not exactly what the core writes
    // Then: none is read, so the card stays as it was
    #[test]
    fn anything_but_the_exact_field_draws_nothing() {
        for text in [
            r#"{"text":"Thanks!"}"#.to_owned(),
            "[1,2]".to_owned(),
            "{\"handed_off\":{\"conversation\":\"x\"".to_owned(),
            input(json!("Release planning")),
            input(json!({"conversation": "", "reported": "done"})),
            input(json!({"conversation": "two\nlines", "reported": "done"})),
            input(json!({"conversation": "x".repeat(1025), "reported": "done"})),
            input(json!({"conversation": "x", "reported": "finished"})),
            input(json!({"conversation": "x", "reported": "done", "lead": "y"})),
            input(json!({"reported": "done"})),
        ] {
            assert_eq!(parse("discord_reply", &text), None, "{text}");
        }
    }
}
