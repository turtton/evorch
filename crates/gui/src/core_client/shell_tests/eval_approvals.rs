//! The Evaluator's `eval_apply_config` approval: its whole input is read without the Show
//! full input button, and once it is there the card shows the request's text with the raw
//! input folded. Only an approval of the Evaluator tool the input names is laid out.
use egui_kittest::kittest::{NodeT, Queryable};
use serde_json::json;

use super::*;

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

// Given: thr-1 waiting on an eval_apply_config approval, its input not read yet, while
//        the core is not connected
// When: the core connects and the conversation is drawn over several frames
// Then: nothing is asked before the connection, the whole input is asked for once after it
//       without a click, Approve stays disabled until it arrives, and if it never does,
//       Show full input still asks for it again
#[test]
fn an_evaluation_approval_reads_its_whole_input_unasked_once() {
    let tool = "eval_apply_config";
    let mut screen = screen_asking(tool, egui::vec2(1440.0, 900.0), false);
    screen.harness.run_steps(3);
    assert_eq!(input_reads(&drained(&mut screen)), Vec::<String>::new());
    screen.shared.lock().unwrap().connected = true;
    assert_eq!(input_reads(&settled(&mut screen)), ["ap-1"]);
    screen.harness.run_steps(3);
    assert_eq!(input_reads(&drained(&mut screen)), Vec::<String>::new());
    assert!(approve_disabled(&screen));
    screen
        .harness
        .get_by_label_contains("Show full input")
        .click();
    screen.harness.run_steps(2);
    assert_eq!(input_reads(&drained(&mut screen)), ["ap-1"]);
}

// Given: an eval_apply_config approval whose input was asked for and never arrived
// When: a reconnect brings a new projection that still has the approval pending
// Then: its input is asked for again, once
#[test]
fn a_new_projection_reads_a_pending_evaluation_input_again() {
    let (mut screen, actions) = asking("eval_apply_config");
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

// Given: thr-1 waiting on a shell approval, and on an eval_start one (which no longer asks
//        the user), whose input is not read yet
// When: the conversation is drawn / Then: nothing is read until Show full input is pressed
#[test]
fn another_approval_waits_for_show_full_input() {
    for tool in ["shell", "eval_start"] {
        let (screen, actions) = asking(tool);
        assert_eq!(input_reads(&actions), Vec::<String>::new(), "{tool}");
        assert!(approve_disabled(&screen), "{tool}");
    }
}

fn apply_input() -> serde_json::Value {
    json!({"kind": "eval_apply_config", "summary": "Apply the adopted configuration.\n+[agents.worker]"})
}

// Given: an eval_apply_config approval
// When: its whole input has been read
// Then: it shows the request's text with the raw input folded, and Approve is enabled
#[test]
fn an_applied_configuration_shows_its_text_with_the_raw_input_folded() {
    let (mut screen, _) = asking("eval_apply_config");
    read(&mut screen, apply_input().to_string());
    screen
        .harness
        .get_by_label("Apply the adopted configuration.\n+[agents.worker]");
    screen.harness.get_by_label("Raw input");
    assert!(!approve_disabled(&screen));
}

// Given: an eval_apply_config-shaped input under an approval of another tool: an MCP tool
//        whose arguments the agent chose
// When: the input has been read
// Then: it is drawn raw, as the tool's own arguments, with nothing folded
#[test]
fn an_evaluation_shaped_input_of_another_tool_stays_raw() {
    let (mut screen, _) = asking("mcp__notes__write");
    let raw = apply_input().to_string();
    read(&mut screen, raw.clone());
    screen.harness.get_by_label(&raw);
    assert!(screen.harness.query_by_label("Raw input").is_none());
}

// Given: a read input that is not an Evaluator request
// When: drawn / Then: it is shown raw, as before
#[test]
fn an_input_of_another_shape_stays_raw() {
    let (mut screen, _) = asking("eval_apply_config");
    let raw = r#"{"kind":"eval_apply_config","summary":3}"#;
    read(&mut screen, raw.into());
    screen.harness.get_by_label(raw);
    assert!(screen.harness.query_by_label("Raw input").is_none());
}

// Given: a Discord reply confirmation whose input the core built with the destination by name
// When: its whole input has been read
// Then: the card says where the reply goes by guild, channel and thread name, shows the exact
//       text, shows no ID, and the frame is saved to `EVORCH_CORE_CLIENT_CAPTURE` for the pull
//       request
#[test]
fn a_discord_reply_card_names_where_the_reply_goes_and_shows_no_id() {
    let (mut screen, _) = asking("discord_reply");
    read(
        &mut screen,
        json!({
            "action": "Send one reply to a Discord message",
            "destination": "Acme Community › support › Question about invoices",
            "replying_to": "alice: \u{201c}How do I get the invoice for last month?\u{201d}",
            "text": "Thanks! This is fixed in the next release.",
            "digest": "9f1c0d",
            "mentions": "none: @everyone, @here, roles, users and the replied user are not pinged",
            "link_previews": "suppressed",
            "decide_within_minutes": 10,
        })
        .to_string(),
    );
    let h = &screen.harness;
    h.get_by_label_contains("Acme Community › support › Question about invoices");
    h.get_by_label_contains("alice: \u{201c}How do I get the invoice for last month?\u{201d}");
    h.get_by_label_contains("Thanks! This is fixed in the next release.");
    for key in ["guild_id", "channel_id", "reply_to_message_id", "thread_id"] {
        assert!(h.query_by_label_contains(key).is_none(), "{key} is shown");
    }
    assert!(!approve_disabled(&screen));
    screen.capture("discord-reply-card");
}
