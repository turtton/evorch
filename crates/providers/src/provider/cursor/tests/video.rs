use super::*;

// Given: a request that declares native video reading
// When: it is sent to Cursor, which cannot carry it
// Then: it is refused before the session, the token or any request is touched
#[tokio::test]
async fn a_declared_request_is_refused_before_anything_leaves() {
    let server = MockServer::start().await;
    let client = client(&server);
    let mut declared = request();
    declared.tools.push(crate::message::video::declaration());
    let expected = ProviderError::Request("video_read: declaration_unsupported".into());
    assert_eq!(
        client
            .send(&ProviderAuth::new(""), &declared)
            .await
            .unwrap_err(),
        expected
    );
    assert_eq!(
        client.stream(&ProviderAuth::new(""), &declared).await.err(),
        Some(expected)
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

const FIXTURE: &str = include_str!("../../../../tests/fixtures/video_mixed_history.json");

fn mixed_history() -> Vec<Message> {
    let mut all: Value = serde_json::from_str(FIXTURE).unwrap();
    serde_json::from_value(all["A"].take()).unwrap()
}

/// Every blob `build_run` stored for `messages`: the JSON ones as values, and all as text.
fn replayed(messages: Vec<Message>) -> (Vec<Value>, String) {
    let mut request = request();
    request.messages.extend(messages);
    let mut state = history::Conversation::new(Some("test"));
    history::build_run(
        &request,
        &mut state,
        &crate::provider::cursor::models::ModelRoute::for_test("model-1"),
    )
    .unwrap();
    let mut blobs: Vec<_> = state.blobs.values().collect();
    blobs.sort();
    let json = blobs
        .iter()
        .filter_map(|blob| serde_json::from_slice(blob).ok())
        .collect();
    let text = blobs
        .iter()
        .map(|blob| String::from_utf8_lossy(blob).into_owned())
        .collect();
    (json, text)
}

fn reserved_to_plain(messages: &[Message]) -> Vec<Message> {
    use crate::message::video::is_reserved_name;
    let mut plain = messages.to_vec();
    for block in plain.iter_mut().flat_map(|message| &mut message.content) {
        if let ContentBlock::ToolUse { name, .. } = block
            && is_reserved_name(name)
        {
            *name = "plain_tool".into();
        }
    }
    plain
}

// Given: a history with ordinary calls named like the reserved video items
// When: Cursor replays it
// Then: those pairs are replayed exactly like a pair with any other name
#[test]
fn a_pair_named_like_a_reserved_item_is_replayed_like_any_other() {
    use crate::message::video::{METADATA_CALL, READ_CALL};
    let messages = mixed_history();
    let (reserved, _) = replayed(messages.clone());
    let (plain, _) = replayed(reserved_to_plain(&messages));
    let renamed: Vec<Value> = reserved
        .iter()
        .map(|value| {
            serde_json::from_str(
                &value
                    .to_string()
                    .replace(METADATA_CALL, "plain_tool")
                    .replace(READ_CALL, "plain_tool"),
            )
            .unwrap()
        })
        .collect();
    let mut left: Vec<String> = renamed.iter().map(Value::to_string).collect();
    let mut right: Vec<String> = plain.iter().map(Value::to_string).collect();
    left.sort();
    right.sort();
    assert_eq!(left, right);
    assert!(
        reserved
            .iter()
            .any(|value| value.to_string().contains(READ_CALL)),
        "the pair is really replayed"
    );
}

// Given: a mixed history projected to text for a fork that cannot carry video
// When: Cursor replays the projection
// Then: no executable video item remains, and the one PNG left is sent only as an image
#[test]
fn a_projected_history_leaves_no_video_item_and_keeps_its_png_as_an_image() {
    use crate::message::video::{TextProjectionUse, is_reserved_name, textualize_batches};
    let mut messages = mixed_history();
    messages.extend([
        serde_json::from_value::<Message>(json!({"role":"assistant","content":[
            {"type":"tool_use","id":"call_png2","name":"read","input":{"path":"d.png"}}]}))
        .unwrap(),
        serde_json::from_value::<Message>(json!({"role":"user","content":[
            {"type":"tool_result","tool_call_id":"call_png2","is_error":false,"content":[
                {"type":"image","media_type":"image/png","data":"DDDD"}]}]}))
        .unwrap(),
    ]);
    let projected = textualize_batches(&messages, &[], TextProjectionUse::UnsupportedFork).unwrap();
    let (json, text) = replayed(projected);
    // The evidence may name a reserved item as text; what must be gone is a call or a result
    // that Cursor could replay as one.
    let mut tools = Vec::new();
    fn names(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Array(items) => items.iter().for_each(|item| names(item, out)),
            Value::Object(fields) => {
                for key in ["toolName", "name"] {
                    if let Some(name) = fields.get(key).and_then(Value::as_str) {
                        out.push(name.to_owned());
                    }
                }
                fields.values().for_each(|item| names(item, out));
            }
            _ => {}
        }
    }
    json.iter().for_each(|value| names(value, &mut tools));
    assert!(
        tools.contains(&"read".to_owned()),
        "ordinary calls are still replayed"
    );
    assert!(
        tools.iter().all(|name| !is_reserved_name(name)),
        "{tools:?}"
    );
    let mut kinds = Vec::new();
    fn types(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Array(items) => items.iter().for_each(|item| types(item, out)),
            Value::Object(fields) => {
                if let Some(kind) = fields.get("type").and_then(Value::as_str) {
                    out.push(kind.to_owned());
                }
                fields.values().for_each(|item| types(item, out));
            }
            _ => {}
        }
    }
    json.iter().for_each(|value| types(value, &mut kinds));
    assert!(
        kinds
            .iter()
            .all(|kind| !kind.starts_with("video_") && kind != "input_video_reference"),
        "{kinds:?}"
    );

    fn walk(value: &Value, in_image: bool, images: &mut Vec<String>) {
        match value {
            Value::String(text) if text.contains("data:") => {
                assert!(in_image, "data outside an image part: {text}");
                images.push(text.clone());
            }
            Value::Array(items) => items.iter().for_each(|item| walk(item, false, images)),
            Value::Object(fields) => {
                let image = fields.get("type").and_then(Value::as_str) == Some("image");
                fields
                    .iter()
                    .for_each(|(key, item)| walk(item, image && key == "image", images));
            }
            _ => {}
        }
    }
    let mut images = Vec::new();
    json.iter()
        .for_each(|value| walk(value, false, &mut images));
    assert_eq!(images, ["data:image/png;base64,DDDD"]);
    for data in ["iVBORw0KGgo=", "/9j/AAAA", "/9j/BBBB", "/9j/CCCC"] {
        assert!(!text.contains(data), "{data}");
    }
}
