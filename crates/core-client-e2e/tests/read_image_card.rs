//! A `read` call that returned an image is shown in its tool card from what the client really
//! gets: the details of the tool's own result, written as display text by the history projection
//! of the core. (The card once read them as JSON, which only a hand-made fixture has.)
use event_bus::{EventKind, ToolEvent};
use tools::{Read, Tool};
use workbench_protocol::views::ToolCallView;

/// The card of a `read` of `path`: the real tool's result, committed to a run's history, as the
/// projection makes the row of the call.
async fn projected(path: &str) -> ToolCallView {
    let result = Read
        .execute(serde_json::json!({ "path": path }))
        .await
        .unwrap();
    assert!(!result.is_error, "{}", result.content);
    let kind = EventKind::Tool(ToolEvent::ToolCompleted {
        tool_name: "read".into(),
        call_id: "c1".into(),
        is_error: false,
        output: Some(result.content),
        detail: result.detail,
        run_id: Some("r".into()),
        parent_call_id: None,
    });
    let committed = storage::history::rows::committed(&kind, false, None).expect("a row");
    let text: String = committed
        .tool
        .expect("a tool row")
        .detail
        .expect("details")
        .into_iter()
        .map(|(part, _)| part)
        .collect();
    serde_json::from_value(serde_json::json!({
        "tool_name": "read", "call_id": "c1", "status": "succeeded",
        "detail": {"type": "inline", "payload": {"text": text}},
    }))
    .unwrap()
}

// Given: the result of the real `read` tool for an image file, committed to a run's history
// When: the history projection makes the row of the call, and the client reads it as a card
// Then: the card names the file, and a relative path is still not shown
#[tokio::test]
async fn the_card_finds_the_image_in_the_details_the_history_projection_gives() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shot.png");
    image::RgbaImage::new(4, 3).save(&path).unwrap();
    let absolute = projected(path.to_str().unwrap()).await;
    assert_eq!(
        gui::core_client::read_image_path(&absolute).as_deref(),
        Some(path.as_path())
    );
    std::env::set_current_dir(dir.path()).unwrap();
    let relative = projected("shot.png").await;
    assert_eq!(gui::core_client::read_image_path(&relative), None);
}
