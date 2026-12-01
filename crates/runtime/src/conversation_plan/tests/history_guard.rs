//! The root that owns a plan reads it back with `plan_read`, while `history_read`
//! of its own history never returns plan input or output.
use super::*;

const CANARY: &str = "PLANCANARY-OWNER-3e8b";

/// Result text of each tool call in the last request, by tool name.
fn results_by_tool(f: &Fixture, request: usize) -> Vec<(String, String)> {
    let messages = f.model.requests.lock().unwrap()[request].clone();
    let mut names = std::collections::HashMap::new();
    let mut results = Vec::new();
    for block in messages.iter().flat_map(|message| &message.content) {
        match block {
            ContentBlock::ToolUse { id, name, .. } => {
                names.insert(id.clone(), name.clone());
            }
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } => results.push((
                tool_call_id.clone(),
                serde_json::to_string(content).unwrap(),
            )),
            _ => {}
        }
    }
    results
        .into_iter()
        .map(|(id, body)| (names[&id].clone(), body))
        .collect()
}

#[tokio::test]
async fn the_owner_reads_its_plan_with_plan_read_but_not_through_history_read() {
    let f = Fixture::new();
    let run = f.start("thread").await;
    f.respond(Action::Tool(
        "plan_update",
        json!({"expected_revision":0,"operations":[{"op":"add","client_ref":"a","title":CANARY}]}),
    ));
    f.model.entered.notified().await;
    f.respond(Action::Tool("plan_read", json!({"view":"tree"})));
    f.model.entered.notified().await;
    f.respond(Action::Tool("history_read", json!({"limit": 4})));
    f.model.entered.notified().await;
    f.respond(Action::Tool(
        "history_read",
        json!({"offset": 4, "limit": 4}),
    ));
    f.model.entered.notified().await;
    let results = results_by_tool(&f, 4);
    let of = |tool: &str| -> Vec<&String> {
        results
            .iter()
            .filter(|(name, _)| name == tool)
            .map(|(_, body)| body)
            .collect()
    };
    assert!(of("plan_read")[0].contains(CANARY), "{results:?}");
    let history = of("history_read");
    assert_eq!(history.len(), 2, "{results:?}");
    for page in &history {
        assert!(!page.contains(CANARY), "{page}");
    }
    // The first page holds the user's request and the placeholders that stand
    // for the plan tools' calls; the call positions are still counted.
    assert!(history[0].contains(r#"work"#), "{}", history[0]);
    assert!(
        history[0].contains("conversation_plan_io"),
        "{}",
        history[0]
    );
    f.stop(run).await;
}
