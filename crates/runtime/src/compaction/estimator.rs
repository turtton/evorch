use providers::{ContentBlock, Message, ToolResultContent, ToolSpec, Usage};

pub(super) const BYTES_PER_TOKEN: u64 = 4;
/// Providers bill images by pixel area, not base64 length; this covers a
/// full-size image on the common vision APIs.
pub(super) const IMAGE_TOKENS: u64 = 1600;

/// Estimate serialized UTF-8 bytes / 4. Using bytes avoids undercounting
/// non-ASCII tool output as severely as a character-count heuristic.
pub(crate) fn estimate_tokens(messages: &[Message]) -> u64 {
    if messages.is_empty() {
        return 0;
    }
    let serialized_bytes = serde_json::to_string(messages).map_or(u64::MAX, |serialized| {
        u64::try_from(serialized.len()).unwrap_or(u64::MAX)
    });
    let (image_bytes, images) = image_data(messages);
    let text_tokens = serialized_bytes
        .saturating_sub(image_bytes)
        .div_ceil(BYTES_PER_TOKEN);
    text_tokens.saturating_add(images * IMAGE_TOKENS)
}

fn image_data(messages: &[Message]) -> (u64, u64) {
    let data = messages
        .iter()
        .flat_map(|message| &message.content)
        .flat_map(|block| match block {
            ContentBlock::Image { data, .. } => vec![data],
            ContentBlock::ToolResult { content, .. } => content
                .iter()
                .filter_map(|part| match part {
                    ToolResultContent::Image { data, .. } => Some(data),
                    ToolResultContent::Text { .. } | ToolResultContent::Video { .. } => None,
                })
                .collect(),
            _ => Vec::new(),
        });
    data.fold((0, 0), |(bytes, count), data| {
        (bytes + data.len() as u64, count + 1)
    })
}

/// Usage to charge for a response whose provider reported none: the request-side
/// estimate plus the serialized response. Never a measurement, only a stand-in that
/// keeps budgets and the rules injection budget from treating the call as free.
pub(crate) fn estimated_usage(request_tokens: u64, response: &Message) -> Usage {
    Usage {
        input_tokens: request_tokens,
        output_tokens: estimate_tokens(std::slice::from_ref(response)),
        ..Usage::default()
    }
}

/// Context size of the next request, with the basis it was derived from.
/// Only a complete, fresh measurement replaces the serialized estimate; everything
/// else is sized from the serialized bytes of the whole visible history and the tools.
pub(crate) fn estimate_request_with_basis(
    messages: &[Message],
    tools: &[ToolSpec],
    last_usage: Option<&Usage>,
    baseline_estimate: Option<u64>,
) -> (u64, EstimateBasis) {
    project(
        messages,
        estimate_tool_tokens(tools),
        last_usage,
        baseline_estimate,
    )
}

pub(crate) fn estimate_request(
    messages: &[Message],
    tools: &[ToolSpec],
    last_usage: Option<&Usage>,
    baseline_estimate: Option<u64>,
) -> u64 {
    estimate_request_with_basis(messages, tools, last_usage, baseline_estimate).0
}

/// What an estimated context size is based on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EstimateBasis {
    /// The provider's measurement of the last request plus an estimate of what was
    /// appended since. Tool definitions are already part of the measurement.
    MeasuredUsage,
    /// Serialized UTF-8 bytes / 4 of the visible history and the tool definitions.
    SerializedBytes,
}

impl EstimateBasis {
    pub(crate) const fn describe(self) -> &'static str {
        match self {
            Self::MeasuredUsage => "provider-measured usage plus the estimate of newer messages",
            Self::SerializedBytes => "serialized byte estimate of the history and tool definitions",
        }
    }
}

pub(crate) fn estimate_tool_tokens(tools: &[ToolSpec]) -> u64 {
    if tools.is_empty() {
        return 0;
    }
    serde_json::to_vec(tools).map_or(u64::MAX, |bytes| (bytes.len() as u64).div_ceil(4))
}

/// What the provider reported for its last response.
enum Measurement {
    /// The occupancy, or a positive input together with a positive output: the whole
    /// context of that request including its response.
    Complete(u64),
    /// Only one side of a response that has content. It says something, but not
    /// that the rest of the history is absent, so it stays a floor next to the bytes.
    Partial(u64),
}

fn measurement(usage: &Usage) -> Option<Measurement> {
    if let Some(occupancy) = usage.context_tokens.filter(|occupancy| *occupancy > 0) {
        return Some(Measurement::Complete(occupancy));
    }
    let total = usage.input_tokens.saturating_add(usage.output_tokens);
    match (usage.input_tokens > 0, usage.output_tokens > 0) {
        (true, true) => Some(Measurement::Complete(total)),
        (false, false) => None,
        _ => Some(Measurement::Partial(total)),
    }
}

/// Size `messages` (plus `tool_tokens`, which a measurement already includes). A
/// measurement is used only with a baseline: the baseline is the byte estimate of the
/// history right after that response, and is cleared when the history is replaced
/// (compaction, model or scope switch), so a measurement of replaced history is never
/// applied. Then only what was appended since is estimated and added.
fn project(
    messages: &[Message],
    tool_tokens: u64,
    last_usage: Option<&Usage>,
    baseline_estimate: Option<u64>,
) -> (u64, EstimateBasis) {
    let current = estimate_tokens(messages);
    let bytes = current.saturating_add(tool_tokens);
    let measured = last_usage
        .and_then(measurement)
        .zip(baseline_estimate)
        .map(|(measurement, baseline)| (measurement, current.saturating_sub(baseline)));
    match measured {
        Some((Measurement::Complete(tokens), appended)) => (
            tokens.saturating_add(appended),
            EstimateBasis::MeasuredUsage,
        ),
        Some((Measurement::Partial(tokens), appended))
            if tokens.saturating_add(appended) > bytes =>
        {
            (
                tokens.saturating_add(appended),
                EstimateBasis::MeasuredUsage,
            )
        }
        _ => (bytes, EstimateBasis::SerializedBytes),
    }
}

/// Visible-history size only (no tool definitions); see [`project`].
#[cfg(test)]
pub(crate) fn estimate_projected(
    messages: &[Message],
    last_usage: Option<&Usage>,
    baseline_estimate: Option<u64>,
) -> u64 {
    project(messages, 0, last_usage, baseline_estimate).0
}

#[cfg(test)]
fn estimate_visible(messages: &[Message], last_usage: Option<&Usage>) -> u64 {
    estimate_projected(messages, last_usage, Some(estimate_tokens(messages)))
}

#[cfg(test)]
mod tests {
    use providers::{ContentBlock, Message, Role, ToolResultContent, Usage};
    use serde_json::json;

    use super::{estimate_tokens, estimate_visible};

    fn message(role: Role, content: Vec<ContentBlock>) -> Message {
        Message { role, content }
    }

    #[test]
    fn a_video_reference_is_not_an_image_but_its_frames_are() {
        let result = |content: Vec<ToolResultContent>| {
            vec![message(
                Role::User,
                vec![ContentBlock::ToolResult {
                    tool_call_id: "c".into(),
                    content,
                    is_error: false,
                }],
            )]
        };
        let video = ToolResultContent::Video {
            video_id: "v1".into(),
            media_type: "video/mp4".into(),
            source: None,
        };
        let frame = ToolResultContent::Image {
            media_type: "image/jpeg".into(),
            data: "/9j/AAAA".into(),
            source: None,
        };
        let reference = estimate_tokens(&result(vec![video.clone()]));
        assert!(reference < super::IMAGE_TOKENS, "{reference}");
        let with_frame = estimate_tokens(&result(vec![video, frame]));
        assert!(
            with_frame >= reference + super::IMAGE_TOKENS,
            "{with_frame}"
        );
    }

    #[test]
    fn new_tool_output_is_added_to_reported_usage() {
        let mut messages = vec![message(
            Role::User,
            vec![ContentBlock::Text {
                text: "短い".into(),
            }],
        )];
        let baseline = estimate_tokens(&messages);
        let usage = Usage {
            input_tokens: 1000,
            output_tokens: 100,
            cache_read_tokens: 900,
            ..Usage::default()
        };
        messages.push(message(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_call_id: "call-1".into(),
                content: vec![providers::ToolResultContent::Text {
                    text: "長い出力".repeat(100),
                }],
                is_error: false,
            }],
        ));
        assert_eq!(
            super::estimate_projected(&messages, Some(&usage), Some(baseline)),
            1100 + estimate_tokens(&messages) - baseline
        );
        // Once the history is replaced, neither old usage nor its baseline applies.
        assert_eq!(
            super::estimate_projected(&messages[..1], None, None),
            baseline
        );
    }

    // Given: a provider that reported no usage (zero placeholder) / When: projecting
    // / Then: the serialized byte estimate is the floor, not zero
    #[test]
    fn unreported_zero_usage_falls_back_to_the_serialized_estimate() {
        let messages = [message(
            Role::User,
            vec![ContentBlock::Text {
                text: "長い入力".repeat(100),
            }],
        )];
        let estimate = estimate_tokens(&messages);
        assert!(estimate > 0);
        assert_eq!(
            super::estimate_projected(&messages, Some(&Usage::default()), Some(estimate)),
            estimate
        );
        assert_eq!(
            estimate_visible(&messages, Some(&Usage::default())),
            estimate
        );
    }

    // Given: a provider-side compaction request with very long instructions and tool definitions
    // When: its unreported usage is estimated / Then: they are counted along with the history
    #[test]
    fn official_compaction_estimate_counts_instructions_and_tools() {
        let history = [message(
            Role::User,
            vec![ContentBlock::Text {
                text: "short".into(),
            }],
        )];
        let instructions = [message(
            Role::System,
            vec![ContentBlock::Text {
                text: "rule ".repeat(8_000),
            }],
        )];
        let tools = [providers::ToolSpec {
            description_overridden: false,
            codex_nullable_closed_v1: false,
            name: "big".into(),
            description: "d".repeat(20_000),
            input_schema: json!({"type": "object"}),
        }];
        let bare = super::super::official_request_tokens(&[], &history, &[]);
        let full = super::super::official_request_tokens(&instructions, &history, &tools);
        assert_eq!(bare, estimate_tokens(&history));
        assert!(full >= bare + 10_000 + 5_000, "{bare} -> {full}");
    }

    #[test]
    fn schemas_count_once_when_combining_usage_and_serialized_estimates() {
        let messages = [message(
            Role::User,
            vec![ContentBlock::Text {
                text: "hello".into(),
            }],
        )];
        let tools = [providers::ToolSpec {
            description_overridden: false,
            codex_nullable_closed_v1: false,
            name: "read".into(),
            description: "Read a file with bounded output".into(),
            input_schema: serde_json::json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }];
        let serialized = super::estimate_tokens(&messages) + super::estimate_tool_tokens(&tools);
        assert_eq!(
            super::estimate_request(&messages, &tools, None, None),
            serialized
        );
        let usage = Usage {
            input_tokens: serialized * 2,
            output_tokens: 100,
            ..Usage::default()
        };
        assert_eq!(
            super::estimate_request(
                &messages,
                &tools,
                Some(&usage),
                Some(super::estimate_tokens(&messages))
            ),
            usage.input_tokens + usage.output_tokens
        );
        assert_eq!(super::estimate_tool_tokens(&[]), 0);
    }

    // Given: 4 文字の平文メッセージ / When: トークン数を推定 / Then: serialized representation の 4 文字単位切り上げになる
    #[test]
    fn estimates_serialized_plain_text() {
        let messages = [message(
            Role::User,
            vec![ContentBlock::Text {
                text: "abcd".to_string(),
            }],
        )];

        assert_eq!(estimate_tokens(&messages), 15);
    }

    // Given: JSON 引数を持つ tool call / When: トークン数を推定 / Then: tool 名と serialized JSON 引数が推定量へ含まれる
    #[test]
    fn tool_call_estimate_counts_name_and_json_input() {
        let small = [message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "call-1".to_string(),
                name: "read".to_string(),
                input: json!({}),
            }],
        )];
        let large = [message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "call-1".to_string(),
                name: "read_a_very_long_file".to_string(),
                input: json!({ "path": "/a/considerably/longer/path/to/input.txt" }),
            }],
        )];

        assert!(estimate_tokens(&large) > estimate_tokens(&small));
    }

    // Given: base64 サイズの異なる画像 / When: トークン数を推定 / Then: 画像は base64 長ではなく固定量で数える
    #[test]
    fn images_count_a_fixed_budget_regardless_of_encoded_size() {
        let image = |data: &str| {
            [message(
                Role::User,
                vec![ContentBlock::ToolResult {
                    tool_call_id: "call-1".to_string(),
                    content: vec![ToolResultContent::Image {
                        media_type: "image/png".to_string(),
                        data: data.to_string(),
                        source: None,
                    }],
                    is_error: false,
                }],
            )]
        };

        let small = estimate_tokens(&image("AAAA"));
        assert_eq!(small, estimate_tokens(&image(&"A".repeat(1_000_000))));
        assert!(small >= super::IMAGE_TOKENS);
    }

    // Given: 空の履歴 / When: トークン数を推定 / Then: 0 を返す
    #[test]
    fn empty_messages_estimate_zero() {
        assert_eq!(estimate_tokens(&[]), 0);
    }

    // Given: 推定値より大きい provider usage / When: visible token 数を計算 / Then: usage 合計を下限として使う
    #[test]
    fn provider_usage_wins_when_larger_than_estimate() {
        let messages = [message(
            Role::User,
            vec![ContentBlock::Text {
                text: "short".to_string(),
            }],
        )];
        let usage = Usage {
            context_tokens: None,
            input_tokens: 100,
            output_tokens: 30,
            cache_read_tokens: 20,
            cache_write_tokens: u64::MAX,
            reasoning_tokens: None,
        };

        assert_eq!(estimate_visible(&messages, Some(&usage)), 130);
    }

    // Given: a turn whose input sums several model calls (Cursor) next to the
    // conversation's reported occupancy / When: the context is projected /
    // Then: the occupancy is used, so the summed input cannot force compaction.
    #[test]
    fn reported_context_occupancy_replaces_summed_turn_input() {
        let messages = [message(
            Role::User,
            vec![ContentBlock::Text {
                text: "short".to_string(),
            }],
        )];
        let usage = Usage {
            input_tokens: 272_377,
            output_tokens: 3_914,
            context_tokens: Some(31_000),
            ..Usage::default()
        };

        assert_eq!(estimate_visible(&messages, Some(&usage)), 31_000);
    }
}

#[cfg(test)]
mod responses_tests {
    use super::*;
    use crate::context::responses_replay_tests::{opaque, scope};

    #[test]
    fn b3_opaque_estimate_counts_utf8_json_bytes_rounding_and_images() {
        for length in [0, 1, 2, 3, 4, 5, 100_001] {
            let mut message = opaque("R1", scope("A"));
            if let ContentBlock::ResponsesReasoning { item, .. } = &mut message.content[0] {
                item["encrypted_content"] = serde_json::json!("a".repeat(length));
                item["summary"] = serde_json::json!([{"type":"summary_text","text":"日本語\\\""}]);
            }
            let bytes = serde_json::to_vec(&[&message]).unwrap().len() as u64;
            assert_eq!(estimate_tokens(&[message.clone()]), bytes.div_ceil(4));
            message.content.push(ContentBlock::Image {
                media_type: "image/png".into(),
                data: "abcdef".into(),
            });
            let bytes = serde_json::to_vec(&[&message]).unwrap().len() as u64;
            assert_eq!(estimate_tokens(&[message]), (bytes - 6).div_ceil(4) + 1600);
        }
    }
}

#[cfg(test)]
mod fresh_measurement_tests {
    use providers::{ContentBlock, Message, Role, ToolSpec, Usage};

    use super::{
        EstimateBasis, estimate_request_with_basis, estimate_tokens, estimate_tool_tokens,
    };
    use crate::context::responses_replay_tests::{opaque, scope};

    fn text(value: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: value.into() }],
        }
    }

    fn tools() -> [ToolSpec; 1] {
        [ToolSpec {
            description_overridden: false,
            codex_nullable_closed_v1: false,
            name: "read".into(),
            description: "Read a file".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }]
    }

    /// A history whose byte estimate is dominated by an opaque encrypted payload.
    fn heavy_history() -> Vec<Message> {
        let mut reasoning = opaque("R1", scope("A"));
        if let ContentBlock::ResponsesReasoning { item, .. } = &mut reasoning.content[0] {
            item["encrypted_content"] = serde_json::json!("a".repeat(400_000));
        }
        vec![text("goal"), reasoning]
    }

    // Given: a fresh measurement far below the byte estimate of encrypted reasoning
    // When: the request is sized, before and after newer messages / Then: the measurement
    // plus only the newer messages is used, tools are not added again
    #[test]
    fn fresh_measurement_replaces_the_byte_estimate_and_adds_only_newer_messages() {
        let messages = heavy_history();
        let baseline = estimate_tokens(&messages);
        assert!(baseline > 90_000, "{baseline}");
        let usage = Usage {
            input_tokens: 5_000,
            output_tokens: 1_000,
            ..Usage::default()
        };

        assert_eq!(
            estimate_request_with_basis(&messages, &tools(), Some(&usage), Some(baseline)),
            (6_000, EstimateBasis::MeasuredUsage)
        );
        let mut longer = messages;
        longer.push(text(&"newer ".repeat(100)));
        assert_eq!(
            estimate_request_with_basis(&longer, &tools(), Some(&usage), Some(baseline)),
            (
                6_000 + estimate_tokens(&longer) - baseline,
                EstimateBasis::MeasuredUsage
            )
        );
    }

    // Given: the provider's reported occupancy next to input and output
    // When: the request is sized / Then: the occupancy is used
    #[test]
    fn reported_occupancy_is_preferred_over_input_plus_output() {
        let messages = heavy_history();
        let usage = Usage {
            context_tokens: Some(7_000),
            input_tokens: 90_000,
            output_tokens: 1_000,
            ..Usage::default()
        };

        assert_eq!(
            estimate_request_with_basis(
                &messages,
                &[],
                Some(&usage),
                Some(estimate_tokens(&messages))
            ),
            (7_000, EstimateBasis::MeasuredUsage)
        );
    }

    // Given: usage that is not a fresh measurement of the current history
    // When: the request is sized / Then: the whole history and the tools are estimated
    // from bytes, with no reasoning discount
    #[test]
    fn stale_or_unmeasured_usage_falls_back_to_the_byte_estimate_with_tools() {
        let messages = heavy_history();
        let bytes = estimate_tokens(&messages) + estimate_tool_tokens(&tools());
        let measured = Usage {
            input_tokens: 5_000,
            output_tokens: 1_000,
            ..Usage::default()
        };
        let partial = Usage {
            output_tokens: 1_000,
            ..Usage::default()
        };
        let input_only = Usage {
            input_tokens: 5_000,
            ..Usage::default()
        };
        let baseline = Some(estimate_tokens(&messages));

        for (usage, baseline) in [
            (Some(&measured), None),
            (None, baseline),
            (Some(&Usage::default()), baseline),
            (Some(&partial), baseline),
            (Some(&input_only), baseline),
        ] {
            assert_eq!(
                estimate_request_with_basis(&messages, &tools(), usage, baseline),
                (bytes, EstimateBasis::SerializedBytes)
            );
        }
    }

    // Given: a response whose usage reports only its input side (the output is 0 although
    // it has content) / When: the request is sized / Then: it is a floor beside the bytes,
    // never a replacement of them
    #[test]
    fn partial_usage_is_a_floor_next_to_the_byte_estimate() {
        let small = vec![text("goal")];
        let baseline = Some(estimate_tokens(&small));
        let bytes = estimate_tokens(&small) + estimate_tool_tokens(&tools());
        let above = Usage {
            input_tokens: bytes + 1_000,
            ..Usage::default()
        };
        let below = Usage {
            input_tokens: 1,
            ..Usage::default()
        };

        assert_eq!(
            estimate_request_with_basis(&small, &tools(), Some(&above), baseline),
            (bytes + 1_000, EstimateBasis::MeasuredUsage)
        );
        assert_eq!(
            estimate_request_with_basis(&small, &tools(), Some(&below), baseline),
            (bytes, EstimateBasis::SerializedBytes)
        );
    }
}
