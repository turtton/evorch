use super::{DispatchResult, EmptyArgs, error, parse, serialize};
use crate::{AgentRuntime, agent_loop::LoopState};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ForwardArgs {
    question_id: String,
}

pub(super) fn forward_spec(name: &str) -> providers::ToolSpec {
    providers::ToolSpec { description_overridden: false, codex_nullable_closed_v1: false,
        name: name.into(),
        description: "Forward an unanswered direct child's question from this current attached lane root to its lead. Keeps the original ID, requester and inherited recipients; never grants user permission. Caller, lane, revisions and retry identity are runtime-owned. Use only when this lane cannot resolve the question. No new question or capacity slot is created.".into(),
        input_schema: serde_json::json!({"type":"object","properties":{"question_id":{"type":"string","minLength":1,"maxLength":256}},"required":["question_id"],"additionalProperties":false}),
    }
}
pub(super) fn forward(
    state: &LoopState,
    runtime: &AgentRuntime,
    input: serde_json::Value,
) -> DispatchResult {
    let args: ForwardArgs = match parse(input) {
        Ok(args) => args,
        Err(e) => return error(e),
    };
    let Some(operation_id) = state.meta_call_id.as_deref() else {
        return error(
            serde_json::json!({"code":"invalid_input","message":"missing tool call identity"})
                .to_string(),
        );
    };
    match runtime.forward_lane_question(state.caller_run_id(), &args.question_id, operation_id) {
        Ok(route) => serialize(
            &serde_json::json!({"question_id":route.question_id,"responder":route.responder,"routing_revision":route.routing_revision}),
        ),
        Err(e) => error(serde_json::json!({"code":e.code,"message":e.message}).to_string()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SubagentQuestionsArgs {
    run_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AnswerSubagentQuestionArgs {
    question_id: String,
    answer: String,
}
pub(super) const MAX_QUESTIONS: usize = 5;
pub(super) const MAX_TITLE_BYTES: usize = 2048;
pub(super) const MAX_OPTIONS: usize = 3;
pub(super) const MAX_OPTION_BYTES: usize = 256;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AskArgs {
    questions: Vec<crate::runtime::questions::QuestionPrompt>,
}

fn parse_batch(input: serde_json::Value) -> Result<AskArgs, String> {
    let args = parse::<AskArgs>(input)?;
    if !(1..=MAX_QUESTIONS).contains(&args.questions.len()) {
        return Err(format!("questions must contain 1..={MAX_QUESTIONS} items"));
    }
    for (i, question) in args.questions.iter().enumerate() {
        let index = i + 1;
        if question.title.trim().is_empty() || question.title.len() > MAX_TITLE_BYTES {
            return Err(format!(
                "question {index}: title must be nonblank and at most {MAX_TITLE_BYTES} UTF-8 bytes"
            ));
        }
        if question.options.len() > MAX_OPTIONS
            || question
                .options
                .iter()
                .any(|option| option.trim().is_empty() || option.len() > MAX_OPTION_BYTES)
        {
            return Err(format!(
                "question {index}: at most {MAX_OPTIONS} choices, each nonblank and at most {MAX_OPTION_BYTES} UTF-8 bytes"
            ));
        }
    }
    Ok(args)
}

pub(super) fn ask_user(
    state: &LoopState,
    runtime: &AgentRuntime,
    input: serde_json::Value,
) -> DispatchResult {
    let args = match parse_batch(input) {
        Ok(a) => a,
        Err(e) => return error(e),
    };
    match runtime.request_user_questions(state.caller_run_id(), args.questions) {
        Ok(storage::lane_delivery::LaneQuestionCreated::Created(questions)) => {
            let results: Vec<_> = questions.iter().map(|q| {
                let delivery = if matches!(
                    q.responder,
                    Some(event_bus::lane::QuestionResponder::Lead { .. })
                ) {
                    "Your lane lead will answer or route this question to the user."
                } else if q.run_id == q.root_run_id {
                    "The user can answer at a turn boundary."
                } else {
                    "Your Orchestrator parent will answer or ask the user."
                };
                serde_json::json!({"question_id":q.id,"status":"pending","blocking":q.blocking,"delivery":delivery})
            }).collect();
            serialize(&serde_json::json!({"questions":results}))
        }
        Ok(storage::lane_delivery::LaneQuestionCreated::CapacityBlocked(diagnostic)) => {
            serialize(&serde_json::json!({
                "status":"question_capacity_blocked", "capacity":diagnostic.capacity,
                "limit":diagnostic.capacity.limit(), "retry_automatically":false,
                "delivery":"No question was created. Capacity is blocked; do not automatically retry."
            }))
        }
        Err(e) => error(e),
    }
}
pub(super) fn user_answers(
    state: &LoopState,
    runtime: &AgentRuntime,
    input: serde_json::Value,
) -> DispatchResult {
    if let Err(e) = parse::<EmptyArgs>(input) {
        return error(e);
    }
    match runtime.user_answers(state.caller_run_id()) {
        Ok(q) => serialize(&listing_window(q)),
        Err(e) => error(e),
    }
}

/// Most recent terminal (answered or cancelled) questions listed beside every pending
/// one. Older answers were already injected into the run (or, for a child's questions,
/// given by the reader itself); runtime logic reads the complete history, only
/// the model-facing listings of `user_answers` and `subagent_questions` are
/// bounded.
const TERMINAL_LISTING_LIMIT: usize = 32;

fn listing_window(questions: Vec<event_bus::UserQuestion>) -> Vec<event_bus::UserQuestion> {
    let terminal = questions.iter().filter(|q| q.is_terminal()).count();
    let mut skip = terminal.saturating_sub(TERMINAL_LISTING_LIMIT);
    questions
        .into_iter()
        .filter(|question| {
            if question.is_terminal() && skip > 0 {
                skip -= 1;
                return false;
            }
            true
        })
        .collect()
}

pub(super) fn subagent_questions(
    state: &mut LoopState,
    runtime: &AgentRuntime,
    input: serde_json::Value,
) -> DispatchResult {
    let args = match parse::<SubagentQuestionsArgs>(input) {
        Ok(args) => args,
        Err(e) => return error(e),
    };
    let child = match super::parse_run_id(&args.run_id) {
        Ok(child) => child,
        Err(e) => return error(e),
    };
    match runtime.subagent_questions(state.caller_run_id(), child) {
        Ok(questions) => {
            let questions = listing_window(questions);
            let ids = questions
                .iter()
                .map(|question| question.id.clone())
                .collect();
            let mut result = serialize(&questions);
            if !result.result.is_error {
                result.observations.questions = ids;
            }
            result
        }
        Err(e) => error(e),
    }
}

pub(super) async fn answer_subagent_question(
    state: &LoopState,
    runtime: &AgentRuntime,
    input: serde_json::Value,
) -> DispatchResult {
    let args = match parse::<AnswerSubagentQuestionArgs>(input) {
        Ok(args) => args,
        Err(e) => return error(e),
    };
    match runtime
        .answer_subagent_question(state.caller_run_id(), &args.question_id, &args.answer)
        .await
    {
        Ok(question) => serialize(&question),
        Err(e) => error(e),
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepts_five_questions_at_the_byte_limits_and_defaults_to_blocking() {
        let title = "界".repeat(682) + "ab";
        let option = "界".repeat(85) + "a";
        let args = parse_batch(json!({"questions": [
            {"title": title, "options": [option, "B", "C"]},
            {"title": "2", "options": []},
            {"title": "3", "blocking": false},
            {"title": "4"},
            {"title": "5"}
        ]}))
        .unwrap();
        assert_eq!(args.questions.len(), 5);
        assert_eq!(args.questions[0].title.len(), 2048);
        assert_eq!(args.questions[0].options[0].len(), 256);
        assert!(args.questions[0].blocking);
        assert!(!args.questions[2].blocking);
    }

    #[test]
    fn rejects_old_form_invalid_counts_and_invalid_fields_in_any_question() {
        for input in [
            json!({"title":"Old form","options":[],"blocking":false}),
            json!({"questions":[]}),
            json!({"questions": vec![json!({"title":"Q"}); 6]}),
            json!({"questions":[{"title":"Q"}],"extra":true}),
        ] {
            assert!(parse_batch(input.clone()).is_err(), "accepted {input}");
        }
        for invalid in [
            json!({"title":" \u{3000}"}),
            json!({"title":"界".repeat(683)}),
            json!({"title":"Q","options":["界".repeat(86)]}),
            json!({"title":"Q","options":["A", "B", "C", "D"]}),
            json!({"title":"Q","options":[" \t"]}),
            json!({"title":"Q","extra":true}),
            json!({"title":"Q","blocking":""}),
        ] {
            assert!(
                parse_batch(json!({"questions":[{"title":"valid"}, invalid]})).is_err(),
                "accepted {invalid}"
            );
        }
    }
}
