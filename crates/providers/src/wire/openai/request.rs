use crate::error::ProviderError;
use crate::message::{
    ChatRequest, ContentBlock, Message, Role, ToolChoice, ToolResultContent, ToolSpec,
};

#[path = "request_content.rs"]
mod content;
use content::{content_blocks, tool_result_content};
#[path = "request_reasoning.rs"]
mod reasoning;

use super::types::{
    WireChatRequest, WireContent, WireFunction, WireFunctionDefinition, WireJsonSchema,
    WireMessage, WireResponseFormat, WireStreamOptions, WireTextPart, WireTool, WireToolCall,
    WireToolChoice,
};

/// canonical リクエストを OpenAI Chat Completions リクエストへ変換します。
///
/// assistant の [`ContentBlock::Reasoning`] は、ブロックごとに
/// `reasoning_replay::sends` で送信を決め、送るものだけを `reasoning_content` として再送します。
/// 同じモデル ID が生成したブロックは生成時の判定に従い、別モデルが生成したブロックと
/// 印のないブロックは、送信先が Kimi / Moonshot 系のときだけ送ります。tool result の `is_error` は
/// 対応フィールドがないため失われます。`stream` が真なら usage-only 最終 chunk を
/// 受け取るため `stream_options.include_usage` も有効にします。
#[must_use]
pub fn to_wire_request(request: &ChatRequest, stream: bool) -> WireChatRequest {
    let dest_legacy = crate::reasoning_replay::legacy(&request.model);
    let mut tools: Vec<_> = request.tools.iter().map(to_wire_tool).collect();
    tools.sort_by(|left, right| left.function.name.cmp(&right.function.name));
    WireChatRequest {
        model: request.model.clone(),
        prompt_cache_key: None,
        messages: request
            .messages
            .iter()
            .flat_map(|message| to_wire_messages(message, &request.model, dest_legacy))
            .collect(),
        tool_choice: (!tools.is_empty() && request.tool_choice == Some(ToolChoice::None))
            .then_some(WireToolChoice::None),
        tools,
        temperature: request.temperature,
        max_tokens: request.max_tokens,
        max_completion_tokens: None,
        reasoning_effort: request.reasoning_effort.clone(),
        service_tier: request.service_tier,
        response_format: request.output_schema.as_ref().map(|schema| {
            WireResponseFormat::JsonSchema {
                json_schema: WireJsonSchema {
                    name: schema.name.clone(),
                    strict: true,
                    schema: schema.schema.clone(),
                },
            }
        }),
        stream,
        stream_options: stream.then_some(WireStreamOptions {
            include_usage: true,
        }),
    }
}

/// OpenAI wire メッセージ列を canonical メッセージ列へ復元します。
///
/// 連続する `tool` メッセージは、canonical の単一 user メッセージ内にある
/// [`ContentBlock::ToolResult`] 列へまとめます。
///
/// # Errors
/// text part 以外の content part が含まれる場合に [`ProviderError::InvalidJson`] を返します。
pub fn from_wire_messages(messages: &[WireMessage]) -> Result<Vec<Message>, ProviderError> {
    let mut canonical = Vec::new();
    for message in messages {
        match message {
            WireMessage::System { content } => canonical.push(Message {
                role: Role::System,
                content: content_blocks(content)?,
            }),
            WireMessage::User { content } => canonical.push(Message {
                role: Role::User,
                content: content_blocks(content)?,
            }),
            WireMessage::Assistant {
                content: wire_content,
                tool_calls,
                reasoning_content: _,
            } => {
                let mut content = wire_content
                    .as_ref()
                    .map(content_blocks)
                    .transpose()?
                    .unwrap_or_default();
                content.extend(
                    tool_calls
                        .iter()
                        .map(|call| {
                            let input = serde_json::from_str(&call.function.arguments).map_err(
                                |error| ProviderError::InvalidJson {
                                    detail: format!(
                                        "tool call '{}' の arguments が不正です: {error}",
                                        call.id
                                    ),
                                },
                            )?;
                            Ok(ContentBlock::ToolUse {
                                id: call.id.clone(),
                                name: call.function.name.clone(),
                                input,
                            })
                        })
                        .collect::<Result<Vec<_>, ProviderError>>()?,
                );
                canonical.push(Message {
                    role: Role::Assistant,
                    content,
                });
            }
            WireMessage::Tool {
                content: wire_content,
                tool_call_id,
            } => {
                let result = ContentBlock::ToolResult {
                    tool_call_id: tool_call_id.clone(),
                    content: tool_result_content(wire_content)?,
                    is_error: false,
                };
                match canonical.last_mut() {
                    Some(Message {
                        role: Role::User,
                        content,
                    }) if content
                        .iter()
                        .all(|block| matches!(block, ContentBlock::ToolResult { .. })) =>
                    {
                        content.push(result);
                    }
                    Some(_) | None => canonical.push(Message {
                        role: Role::User,
                        content: vec![result],
                    }),
                }
            }
        }
    }
    Ok(canonical)
}

fn to_wire_messages(message: &Message, dest: &str, dest_legacy: bool) -> Vec<WireMessage> {
    let text = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            ContentBlock::Compaction { .. } => {
                tracing::warn!("この処理では compaction block をスキップします");
                None
            }
            ContentBlock::Image { .. }
            | ContentBlock::ResponsesReasoning { .. }
            | ContentBlock::Anthropic { .. }
            | ContentBlock::Reasoning { .. }
            | ContentBlock::ToolUse { .. }
            | ContentBlock::ToolResult { .. } => None,
        })
        .collect::<String>();
    let tool_calls = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, name, input } => Some(WireToolCall {
                id: id.clone(),
                kind: "function".to_string(),
                function: WireFunction {
                    name: name.clone(),
                    arguments: input.to_string(),
                },
            }),
            ContentBlock::Compaction { .. } => {
                tracing::warn!("この処理では compaction block をスキップします");
                None
            }
            ContentBlock::Image { .. }
            | ContentBlock::Text { .. }
            | ContentBlock::ResponsesReasoning { .. }
            | ContentBlock::Anthropic { .. }
            | ContentBlock::Reasoning { .. }
            | ContentBlock::ToolResult { .. } => None,
        })
        .collect::<Vec<_>>();
    let tool_results = message.content.iter().filter_map(|block| match block {
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error: _,
        } => Some(WireMessage::Tool {
            content: result_wire_content(content),
            tool_call_id: tool_call_id.clone(),
        }),
        ContentBlock::Compaction { .. } => {
            tracing::warn!("この処理では compaction block をスキップします");
            None
        }
        ContentBlock::Image { .. }
        | ContentBlock::Text { .. }
        | ContentBlock::ResponsesReasoning { .. }
        | ContentBlock::Anthropic { .. }
        | ContentBlock::Reasoning { .. }
        | ContentBlock::ToolUse { .. } => None,
    });
    let primary = match message.role {
        Role::System => (!text.is_empty()).then_some(WireMessage::System {
            content: WireContent::Text(text),
        }),
        Role::User
            if message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Image { .. })) =>
        {
            Some(WireMessage::User {
                content: WireContent::Multimodal(
                    message
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text { text } => {
                                Some(super::types::WireInputPart::Text { text: text.clone() })
                            }
                            ContentBlock::Image { media_type, data } => {
                                Some(super::types::WireInputPart::ImageUrl {
                                    image_url: super::types::WireImageUrl {
                                        url: format!("data:{media_type};base64,{data}"),
                                    },
                                })
                            }
                            ContentBlock::Compaction { .. } => {
                                tracing::warn!("この処理では compaction block をスキップします");
                                None
                            }
                            ContentBlock::ResponsesReasoning { .. }
                            | ContentBlock::Anthropic { .. }
                            | ContentBlock::Reasoning { .. }
                            | ContentBlock::ToolUse { .. }
                            | ContentBlock::ToolResult { .. } => None,
                        })
                        .collect(),
                ),
            })
        }
        Role::User => (!text.is_empty()).then_some(WireMessage::User {
            content: WireContent::Text(text),
        }),
        Role::Assistant => {
            let reasoning_content = reasoning::content(dest, dest_legacy, &message.content);
            (!text.is_empty() || !tool_calls.is_empty() || reasoning_content.is_some()).then(|| {
                WireMessage::Assistant {
                    content: (!text.is_empty()).then_some(WireContent::Text(text)),
                    tool_calls,
                    reasoning_content,
                }
            })
        }
    };
    primary
        .into_iter()
        .chain(tool_results)
        .chain(tool_result_images(&message.content))
        .collect()
}

/// Tool messages carry text only, so images follow every result of the turn
/// in one user message.
fn tool_result_images(content: &[ContentBlock]) -> Option<WireMessage> {
    let mut parts = Vec::new();
    for block in content {
        let ContentBlock::ToolResult {
            tool_call_id,
            content,
            ..
        } = block
        else {
            continue;
        };
        let mut images = content.iter().filter_map(|part| match part {
            ToolResultContent::Image {
                media_type, data, ..
            } => Some(super::types::WireInputPart::ImageUrl {
                image_url: super::types::WireImageUrl {
                    url: format!("data:{media_type};base64,{data}"),
                },
            }),
            ToolResultContent::Text { .. } | ToolResultContent::Video { .. } => None,
        });
        if let Some(first) = images.next() {
            parts.push(super::types::WireInputPart::Text {
                text: format!("Images returned by tool call {tool_call_id}:"),
            });
            parts.push(first);
            parts.extend(images);
        }
    }
    (!parts.is_empty()).then_some(WireMessage::User {
        content: WireContent::Multimodal(parts),
    })
}

fn to_wire_tool(tool: &ToolSpec) -> WireTool {
    WireTool {
        kind: "function".to_string(),
        function: WireFunctionDefinition {
            name: tool.name.clone(),
            description: tool.description.clone(),
            parameters: crate::wire::chat_completions_input_schema(&tool.input_schema),
        },
    }
}

fn result_wire_content(content: &[ToolResultContent]) -> WireContent {
    match content {
        [ToolResultContent::Text { text }] => WireContent::Text(text.clone()),
        parts => WireContent::Parts(
            parts
                .iter()
                .map(|part| WireTextPart {
                    kind: "text".to_string(),
                    text: match part {
                        ToolResultContent::Text { text } => text.clone(),
                        ToolResultContent::Image { media_type, .. } => {
                            format!("[image {media_type} attached in the next user message]")
                        }
                        video @ ToolResultContent::Video { .. } => {
                            video.text_or_image_note().into_owned()
                        }
                    },
                })
                .collect(),
        ),
    }
}
