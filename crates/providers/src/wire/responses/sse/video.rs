//! The reserved video items of a Responses stream, understood only when the attempt
//! declared native video reading.

use serde_json::Value;

use super::ResponsesStreamInterpreter;
use crate::ResponsesDialect;
use crate::error::ProviderError;
use crate::http::stream::FrameInterpretation;
use crate::message::video::{METADATA_CALL, READ_CALL, is_reserved_name};
use crate::stream::StreamEvent;

fn invalid(detail: &str) -> ProviderError {
    ProviderError::InvalidSse {
        detail: format!("video_read: {detail}"),
    }
}

/// A video call item without an `id` of its own, identified by its `call_id` so the output
/// ordering can keep its position next to reasoning and ordinary calls.
pub(super) fn identified(value: &Value) -> Option<Value> {
    let item = &value["item"];
    if !matches!(
        item["type"].as_str(),
        Some("video_metadata_call" | "video_read_call")
    ) || item["id"].as_str().is_some_and(|id| !id.is_empty())
    {
        return None;
    }
    let call_id = item["call_id"]
        .as_str()
        .filter(|call_id| !call_id.is_empty())?;
    let mut patched = value.clone();
    patched["item"]["id"] = Value::String(call_id.to_owned());
    Some(patched)
}

impl ResponsesStreamInterpreter {
    /// Handles an output item of an attempt that declared video reading. `None` leaves the
    /// item to the ordinary handling; a call that names a reserved name, or an unknown call a
    /// client is meant to run, is refused because only the two video items may be one.
    pub(super) fn video_item(
        &mut self,
        value: &Value,
        done: bool,
    ) -> Result<Option<FrameInterpretation>, ProviderError> {
        let item = &value["item"];
        let kind = item["type"].as_str().unwrap_or_default();
        let name = match kind {
            "function_call" | "custom_tool_call" => {
                if item["name"].as_str().is_some_and(is_reserved_name) {
                    return Err(invalid("reserved_name"));
                }
                return Ok(None);
            }
            "video_metadata_call" => METADATA_CALL,
            "video_read_call" => READ_CALL,
            other => {
                if other.ends_with("_call") && item["execution"].as_str() == Some("client") {
                    return Err(invalid("unknown_client_call"));
                }
                return Ok(None);
            }
        };
        if self.dialect != ResponsesDialect::OpenAi {
            return Err(invalid("unsupported_dialect"));
        }
        if item["execution"].as_str() != Some("client") {
            return Err(invalid("execution"));
        }
        let call_id = item["call_id"]
            .as_str()
            .filter(|call_id| !call_id.is_empty())
            .ok_or_else(|| invalid("call_id"))?;
        if !done {
            return Ok(Some(FrameInterpretation::default()));
        }
        let output_index = value["output_index"]
            .as_u64()
            .and_then(|index| usize::try_from(index).ok())
            .ok_or_else(|| invalid("output_index"))?;
        if !self.video_calls.insert(call_id.to_owned()) {
            return Err(invalid("duplicate_call"));
        }
        self.saw_tool_call = true;
        let index = self.tool_index(item["id"].as_str().unwrap_or(call_id), output_index);
        Ok(Some(FrameInterpretation {
            events: vec![StreamEvent::ToolCallDelta {
                index,
                id: Some(call_id.to_owned()),
                name: Some(name.to_owned()),
                arguments_delta: item.to_string(),
            }],
            completion: None,
            // The item's whole JSON is replayed at its done event, not a received delta.
            generation_excluded: true,
        }))
    }
}

#[cfg(test)]
mod tests;
