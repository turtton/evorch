//! The native `video_read` items of a Responses request: the output a reserved call is
//! answered with, and the shapes the canonical results are checked against.

use serde_json::{Map, Value, json};

use crate::message::ToolResultContent;
use crate::message::video::NativeCallKind;

/// A reserved call or its output, sent as the JSON value the history holds.
#[derive(Clone, PartialEq, serde::Serialize)]
#[serde(transparent)]
pub(super) struct NativeItem(pub(super) Value);

impl std::fmt::Debug for NativeItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeItem")
            .field("type", &self.0["type"])
            .field("call_id", &self.0["call_id"])
            .finish_non_exhaustive()
    }
}

/// The `*_output` item for the result of the reserved call `call_id`. A success in a
/// canonical shape carries its structured output; anything else is passed on as a string.
pub(super) fn output_item(
    kind: NativeCallKind,
    call_id: &str,
    content: &[ToolResultContent],
    is_error: bool,
) -> NativeItem {
    let structured = if is_error {
        None
    } else {
        match kind {
            NativeCallKind::Metadata => metadata(content),
            NativeCallKind::Read => frames(content),
        }
    };
    let output = structured.unwrap_or_else(|| Value::String(plain(content)));
    let mut item = Map::new();
    item.insert(
        "type".into(),
        match kind {
            NativeCallKind::Metadata => "video_metadata_call_output",
            NativeCallKind::Read => "video_read_call_output",
        }
        .into(),
    );
    item.insert("call_id".into(), call_id.into());
    item.insert("execution".into(), "client".into());
    // The guide asks for `status: "completed"` on an explanation string; a structured
    // metadata output is sent as it was observed, without a status.
    if kind == NativeCallKind::Read || output.is_string() {
        item.insert("status".into(), "completed".into());
    }
    item.insert("output".into(), output);
    NativeItem(Value::Object(item))
}

fn plain(content: &[ToolResultContent]) -> String {
    content
        .iter()
        .map(ToolResultContent::text_or_image_note)
        .collect::<Vec<_>>()
        .join("\n")
}

fn only_text(content: &[ToolResultContent]) -> Option<Value> {
    match content.first()? {
        ToolResultContent::Text { text } => serde_json::from_str(text).ok(),
        _ => None,
    }
}

fn has_exactly(object: &Map<String, Value>, keys: &[&str]) -> bool {
    object.len() == keys.len() && keys.iter().all(|key| object.contains_key(*key))
}

fn metadata(content: &[ToolResultContent]) -> Option<Value> {
    if content.len() != 1 {
        return None;
    }
    let value = only_text(content)?;
    let object = value.as_object()?;
    let valid = has_exactly(
        object,
        &[
            "duration_seconds",
            "width",
            "height",
            "source_fps",
            "has_audio",
        ],
    ) && object["duration_seconds"].is_number()
        && object["width"].is_u64()
        && object["height"].is_u64()
        && object["source_fps"].is_number()
        && object["has_audio"].is_boolean();
    valid.then_some(value)
}

fn frames(content: &[ToolResultContent]) -> Option<Value> {
    let value = only_text(content)?;
    let object = value.as_object()?;
    if !has_exactly(object, &["frames"]) {
        return None;
    }
    let listed = object["frames"].as_array()?;
    let images = &content[1..];
    if listed.is_empty() || listed.len() != images.len() {
        return None;
    }
    let mut previous = f64::NEG_INFINITY;
    let mut out = Vec::with_capacity(listed.len());
    for (frame, image) in listed.iter().zip(images) {
        let frame = frame.as_object()?;
        if !has_exactly(frame, &["timestamp_seconds"]) {
            return None;
        }
        let timestamp = frame["timestamp_seconds"].as_f64()?;
        if timestamp <= previous {
            return None;
        }
        previous = timestamp;
        let ToolResultContent::Image {
            media_type, data, ..
        } = image
        else {
            return None;
        };
        if !matches!(media_type.as_str(), "image/jpeg" | "image/png") {
            return None;
        }
        out.push(json!({
            "timestamp_seconds": frame["timestamp_seconds"],
            "image_url": format!("data:{media_type};base64,{data}"),
        }));
    }
    Some(json!({ "frames": out }))
}
