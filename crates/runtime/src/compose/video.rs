//! Which members read video natively, and what a request carries for one member.
//!
//! Nothing here is stored: the declaration and the projection of a request are decided from
//! the member the request goes to and the classification of the run's raw history
//! ([`providers::message::video::classify_history`]).

use config::model_capabilities::{self, Capability, Overrides, Support};
use providers::message::video::{self, HistoryVideo};
use providers::{Message, ToolSpec};

use crate::RuntimeError;

/// The saved log target of the one line a run writes when video reading is not offered to it
/// because its history already holds an earlier call under a reserved video name.
pub const UNAVAILABLE_HISTORY_LOG_TARGET: &str = "runtime::video::unavailable_history";

/// Whether a member can carry the native `video_read` items: the OpenAI Responses protocol
/// (only the `openai` provider type serves it) and a wire model the capability table lists as
/// reading video.
pub(crate) fn member_reads_video(protocol: model::ApiProtocol, wire_model: &str) -> bool {
    let reads = || {
        model_capabilities::resolve(
            Capability::NativeVideoRead,
            wire_model,
            None,
            &Overrides::default(),
        )
    };
    protocol == model::ApiProtocol::OpenAiResponses && reads().support == Support::Supported
}

/// The facts of one request that decide what it carries for a video.
pub(crate) struct RequestFacts<'a> {
    pub protocol: model::ApiProtocol,
    pub wire_model: &'a str,
    pub purpose: event_bus::RequestPurpose,
    pub benchmark: bool,
    pub history: HistoryVideo,
}

/// Puts the declaration into `tools` when this request offers video reading, or else
/// projects `messages` for a member that cannot carry it. `None` leaves the messages as
/// they are. A request that copies an already sent one never comes through here.
///
/// # Errors
/// [`RuntimeError::Model`] when the history cannot be projected.
pub(crate) fn shape(
    facts: &RequestFacts<'_>,
    tools: &mut Vec<ToolSpec>,
    messages: &[Message],
) -> Result<Option<Vec<Message>>, RuntimeError> {
    if facts.history != HistoryVideo::Eligible {
        return Ok(None);
    }
    let offered = member_reads_video(facts.protocol, facts.wire_model)
        && facts.purpose == event_bus::RequestPurpose::Agent
        && !facts.benchmark
        && tools.iter().any(|tool| tool.name == "read");
    if offered {
        tools.push(video::declaration());
        return Ok(None);
    }
    video::project_for_unsupported_member(messages)
        .map(Some)
        .map_err(|error| RuntimeError::Model {
            reason: format!("video_read: {} call_id={}", error.code(), error.call_id()),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_tool() -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description: String::new(),
            description_overridden: false,
            codex_nullable_closed_v1: false,
            input_schema: serde_json::json!({}),
        }
    }

    fn facts(protocol: model::ApiProtocol, model: &str) -> RequestFacts<'_> {
        RequestFacts {
            protocol,
            wire_model: model,
            purpose: event_bus::RequestPurpose::Agent,
            benchmark: false,
            history: HistoryVideo::Eligible,
        }
    }

    fn declared(facts: &RequestFacts<'_>, tools: Vec<ToolSpec>) -> bool {
        let mut tools = tools;
        shape(facts, &mut tools, &[]).unwrap();
        video::declares(&tools)
    }

    #[test]
    fn only_the_openai_responses_astra_member_is_offered_the_declaration() {
        let astra = model::ApiProtocol::OpenAiResponses;
        assert!(declared(&facts(astra, "gpt-6.3-astra"), vec![read_tool()]));
        assert!(!declared(&facts(astra, "gpt-6.3"), vec![read_tool()]));
        for other in [
            model::ApiProtocol::OpenAiCodexResponses,
            model::ApiProtocol::OpenAiCompletions,
        ] {
            assert!(!declared(&facts(other, "gpt-6.3-astra"), vec![read_tool()]));
        }
    }

    #[test]
    fn the_declaration_needs_an_agent_request_with_read_outside_a_benchmark_and_an_eligible_history()
     {
        let astra = model::ApiProtocol::OpenAiResponses;
        let base = || facts(astra, "gpt-6.3-astra");
        assert!(!declared(&base(), vec![]));
        let mut other_purpose = base();
        other_purpose.purpose = event_bus::RequestPurpose::Compaction;
        assert!(!declared(&other_purpose, vec![read_tool()]));
        let mut benchmark = base();
        benchmark.benchmark = true;
        assert!(!declared(&benchmark, vec![read_tool()]));
        let mut unclassified = base();
        unclassified.history = HistoryVideo::Unavailable;
        assert!(!declared(&unclassified, vec![read_tool()]));
    }

    #[test]
    fn an_unavailable_history_is_never_projected() {
        let history = vec![Message {
            role: providers::Role::User,
            content: vec![providers::ContentBlock::Text { text: "hi".into() }],
        }];
        let mut facts = facts(model::ApiProtocol::OpenAiResponses, "other");
        facts.history = HistoryVideo::Unavailable;
        assert_eq!(shape(&facts, &mut Vec::new(), &history).unwrap(), None);
        facts.history = HistoryVideo::Eligible;
        assert_eq!(
            shape(&facts, &mut Vec::new(), &history).unwrap(),
            Some(history)
        );
    }

    // Frozen copy of the member rule as it was before the capability table (#1992).
    fn legacy_member_reads_video(protocol: model::ApiProtocol, wire_model: &str) -> bool {
        protocol == model::ApiProtocol::OpenAiResponses && ["gpt-6.3-astra"].contains(&wire_model)
    }

    #[test]
    fn video_reading_members_are_those_of_the_frozen_rule() {
        for protocol in [
            model::ApiProtocol::AnthropicMessages,
            model::ApiProtocol::OpenAiResponses,
            model::ApiProtocol::OpenAiCompletions,
            model::ApiProtocol::OpenAiCodexResponses,
            model::ApiProtocol::CursorAgent,
        ] {
            for wire_model in crate::model_id_corpus::model_ids() {
                assert_eq!(
                    member_reads_video(protocol, wire_model),
                    legacy_member_reads_video(protocol, wire_model),
                    "{protocol:?} {wire_model:?}"
                );
            }
        }
    }
}
