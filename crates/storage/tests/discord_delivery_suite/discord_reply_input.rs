//! How the history projection shows the arguments of a conversation's reply to a Discord candidate:
//! the owner's screen recognises a recorded reply by this very text (crates/gui, discord_rows.rs,
//! which reads the same file), so a change of the projection cannot go unnoticed by it.
use serde_json::json;

// Given: the arguments of a reply to a candidate, as the tool receives them
// When: the history projection renders them
// Then: the text is the golden file: one `key: value` line per argument, strings raw
#[test]
fn the_projected_input_of_a_reply_to_a_candidate_is_the_golden_file_the_screen_reads() {
    let input = json!({
        "run_id": "run-intake",
        "kind": "reply",
        "reply_to": "dcand-00000000000000000000000000abcdef",
        "message": "completed",
    });
    let shown = storage::history::rows::tool_input("send", &input, false);
    let text: String = shown.parts.iter().map(|(part, _)| part.as_str()).collect();
    assert_eq!(
        text,
        include_str!("../fixtures/discord_reply_input.txt").trim_end_matches('\n')
    );
}
