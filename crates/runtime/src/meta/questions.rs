use super::{DispatchResult, EmptyArgs, error, parse, serialize};
use crate::{AgentRuntime, agent_loop::LoopState, wake::ExplicitKey};
use event_bus::lane::LaneArtifactRef;
use serde::Deserialize;
use storage::pull_requests::PullRequestKey;
use storage::question_refs::{AskRef, MAX_QUESTION_REFS, QuestionRefOrigin, SupersedeRejection};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ForwardArgs {
    group_id: String,
}

pub(super) fn forward_spec(name: &str) -> providers::ToolSpec {
    providers::ToolSpec { description_overridden: false, codex_nullable_closed_v1: false,
        name: name.into(),
        description: "Forward a direct child's unanswered question group from this current lane root to its lead, all questions of the group at once. Keeps the original IDs, requester and inherited recipients; never grants user permission. Caller, lane, revisions and retry identity are runtime-owned. Use only when this lane cannot resolve the group. No new question or capacity slot is created.".into(),
        input_schema: serde_json::json!({"type":"object","properties":{"group_id":{"type":"string","minLength":1,"maxLength":256}},"required":["group_id"],"additionalProperties":false}),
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
    match runtime.forward_lane_question_group(state.caller_run_id(), &args.group_id, operation_id) {
        Ok(routes) => serialize(&serde_json::json!({
            "group_id":args.group_id,
            "questions":routes.iter().map(|route| serde_json::json!({"question_id":route.question_id,"responder":route.responder,"routing_revision":route.routing_revision})).collect::<Vec<_>>()
        })),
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
    group_id: String,
    answers: Vec<GroupAnswerArg>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GroupAnswerArg {
    question_id: String,
    answer: String,
}
pub(super) const MAX_QUESTIONS: usize = 5;
pub(super) const MAX_TITLE_BYTES: usize = 4096;
pub(super) const MAX_HEADING_BYTES: usize = 128;
pub(super) const MAX_BODY_BYTES: usize = 4096;
pub(super) const MAX_OPTIONS: usize = 3;
pub(super) const MAX_OPTION_BYTES: usize = 256;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AskArgs {
    title: String,
    questions: Vec<crate::runtime::questions::QuestionPrompt>,
    #[serde(default)]
    refs: Vec<serde_json::Value>,
    supersedes: Option<String>,
}

/// One element of `ask_user`'s `refs`.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum AskRefArg {
    LaneReport { lane_id: String, seq: u64 },
    Artifact { id: String },
    PullRequest { repo: String, number: u64 },
    PlanTask { task_id: String },
    Run { run_id: String },
}

impl AskRefArg {
    fn checked(self) -> Option<AskRef> {
        match self {
            Self::LaneReport { lane_id, seq } => {
                ((1..=128).contains(&lane_id.len()) && lane_id.is_ascii() && seq >= 1)
                    .then_some(AskRef::LaneReport { lane_id, seq })
            }
            Self::Artifact { id } => {
                let claim = LaneArtifactRef::Artifact { id };
                claim.validate().ok()?;
                match claim {
                    LaneArtifactRef::Artifact { id } => Some(AskRef::Artifact { id }),
                    _ => None,
                }
            }
            Self::PullRequest { repo, number } => {
                let claim = LaneArtifactRef::PullRequest { repo, number };
                claim.validate().ok()?;
                let LaneArtifactRef::PullRequest { repo, number } = claim else {
                    return None;
                };
                let key = PullRequestKey::github(&repo, number).ok()?;
                Some(AskRef::PullRequest { key })
            }
            Self::PlanTask { task_id } => ((1..=256).contains(&task_id.len())
                && !task_id.chars().any(|c| c.is_whitespace() || c.is_control()))
            .then_some(AskRef::PlanTask { task_id }),
            Self::Run { run_id } => crate::meta::parse_run_id(&run_id)
                .is_ok()
                .then_some(AskRef::Run { run_id }),
        }
    }
}

/// What a `plan_task` refusal starts with; saved results that do are left out of history reads.
pub(crate) const ASK_PLAN_REF_REFUSAL: &str = "invalid_request: plan_task ref";
/// The whole diagnostic for `ask_user` input with `refs` that does not parse: it echoes no value.
const SCHEMA_REFUSAL: &str = "invalid arguments: ask_user input does not match the schema";

/// The pre-validation diagnostic for `ask_user` input with `refs`: instance paths only, with
/// everything below one ref cut to that ref.
pub(crate) fn ask_schema_refusal(paths: &[String]) -> String {
    let mut named = Vec::new();
    for path in paths {
        let name = match path.strip_prefix("/refs/") {
            Some(rest) => format!("refs[{}]", rest.split('/').next().unwrap_or_default()),
            None if path == "/refs" => "refs".into(),
            None if path.is_empty() => "the top level".into(),
            None => path.clone(),
        };
        if !named.contains(&name) {
            named.push(name);
        }
    }
    format!("{SCHEMA_REFUSAL} at {}", named.join(", "))
}

fn parse_refs(values: &[serde_json::Value]) -> Result<Vec<AskRef>, String> {
    if values.len() > MAX_QUESTION_REFS {
        return Err(format!(
            "invalid arguments: refs must contain at most {MAX_QUESTION_REFS} items"
        ));
    }
    let mut refs = Vec::with_capacity(values.len());
    for (index, value) in values.iter().enumerate() {
        let named = AskRefArg::deserialize(value)
            .ok()
            .and_then(AskRefArg::checked)
            .ok_or_else(|| format!("invalid arguments: refs[{index}] is not a valid ref"))?;
        if refs.contains(&named) {
            return Err(format!(
                "invalid arguments: refs[{index}] repeats an earlier ref"
            ));
        }
        refs.push(named);
    }
    Ok(refs)
}

fn parse_batch(input: serde_json::Value) -> Result<(AskArgs, Vec<AskRef>), String> {
    let has_refs = input.get("refs").is_some();
    let args = parse::<AskArgs>(input).map_err(|error| {
        if has_refs {
            SCHEMA_REFUSAL.to_owned()
        } else {
            error
        }
    })?;
    if !(1..=MAX_QUESTIONS).contains(&args.questions.len()) {
        return Err(format!("questions must contain 1..={MAX_QUESTIONS} items"));
    }
    if args.title.trim().is_empty() || args.title.len() > MAX_TITLE_BYTES {
        return Err(format!(
            "title must be nonblank and at most {MAX_TITLE_BYTES} UTF-8 bytes"
        ));
    }
    for (i, question) in args.questions.iter().enumerate() {
        let index = i + 1;
        if question.heading.trim().is_empty() || question.heading.len() > MAX_HEADING_BYTES {
            return Err(format!(
                "question {index}: heading must be nonblank and at most {MAX_HEADING_BYTES} UTF-8 bytes"
            ));
        }
        if question.body.trim().is_empty() || question.body.len() > MAX_BODY_BYTES {
            return Err(format!(
                "question {index}: body must be nonblank and at most {MAX_BODY_BYTES} UTF-8 bytes"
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
    let refs = parse_refs(&args.refs)?;
    if args
        .supersedes
        .as_deref()
        .is_some_and(|group| event_bus::UserQuestion::group_id_prefix(group).is_none())
    {
        return Err("invalid arguments: supersedes is not a question group ID".into());
    }
    Ok((args, refs))
}

pub(super) fn ask_user(
    state: &LoopState,
    runtime: &AgentRuntime,
    input: serde_json::Value,
) -> DispatchResult {
    let (args, refs) = match parse_batch(input) {
        Ok(parsed) => parsed,
        Err(e) => return error(e),
    };
    // What woke this root since its last turn end is stored beside the group. It changes
    // neither the tool's result nor anything the model sees.
    let keys: Vec<_> = refs.iter().map(ExplicitKey::of).collect();
    let (also_woke, wake) = state.wake.attach(&keys);
    let created = if refs.is_empty() && args.supersedes.is_none() {
        match wake {
            Some(wake) => runtime.request_user_questions_with_wake(
                state.caller_run_id(),
                args.title,
                args.questions,
                wake,
            ),
            None => {
                runtime.request_user_questions(state.caller_run_id(), args.title, args.questions)
            }
        }
    } else if !crate::conversation_plan::conversation_root(state) {
        Err("refs and supersedes are available only to a conversation or lane root".into())
    } else if args.supersedes.is_some() && state.run_config().lane_scope.is_some() {
        Err(format!(
            "supersede_rejected: {}",
            SupersedeRejection::LaneRouted.as_str()
        ))
    } else {
        runtime.request_user_question_group(
            &crate::conversation_plan::Caller {
                run: state.caller_run_id(),
                mailbox: &state.task.mailbox,
            },
            args.title,
            args.questions,
            refs.into_iter()
                .zip(also_woke)
                .map(|(named, woke)| {
                    let origin = if woke {
                        QuestionRefOrigin::LeadAndWake
                    } else {
                        QuestionRefOrigin::Lead
                    };
                    (named, origin)
                })
                .collect(),
            args.supersedes,
            wake,
        )
    };
    match created {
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
            serialize(&serde_json::json!({"group_id":questions[0].group_id,"questions":results}))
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

/// Drops the oldest terminal groups beyond the limit. A group is listed whole or not
/// at all, so a half group is never shown as a complete one.
fn listing_window(questions: Vec<event_bus::UserQuestion>) -> Vec<event_bus::UserQuestion> {
    let groups = event_bus::QuestionGroups::assemble(questions).complete;
    let is_terminal = |group: &Vec<event_bus::UserQuestion>| group.iter().all(|q| q.is_terminal());
    let terminal: usize = groups
        .iter()
        .filter(|group| is_terminal(group))
        .map(Vec::len)
        .sum();
    let mut skip = terminal.saturating_sub(TERMINAL_LISTING_LIMIT);
    groups
        .into_iter()
        .filter(|group| {
            if skip > 0 && is_terminal(group) {
                skip = skip.saturating_sub(group.len());
                return false;
            }
            true
        })
        .flatten()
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
    let answers = args
        .answers
        .into_iter()
        .map(|item| (item.question_id, item.answer))
        .collect::<Vec<_>>();
    match runtime
        .answer_subagent_question_group(state.caller_run_id(), &args.group_id, &answers)
        .await
    {
        Ok(questions) => serialize(&questions),
        Err(e) => error(e),
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;
    use serde_json::json;

    fn question(extra: serde_json::Value) -> serde_json::Value {
        let mut base = json!({"heading":"Env","body":"Which environment?"});
        base.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        base
    }

    #[test]
    fn accepts_five_questions_at_the_byte_limits_and_defaults_to_blocking() {
        let title = "界".repeat(1365) + "a";
        let heading = "界".repeat(42) + "ab";
        let body = "界".repeat(1365) + "a";
        let option = "界".repeat(85) + "a";
        let args = parse_batch(json!({"title": title, "questions": [
            {"heading": heading, "body": body, "options": [option, "B", "C"]},
            question(json!({"options": []})),
            question(json!({"blocking": false})),
            question(json!({})),
            question(json!({}))
        ]}))
        .unwrap();
        assert_eq!(args.0.title.len(), 4096);
        assert_eq!(args.0.questions.len(), 5);
        assert_eq!(args.0.questions[0].heading.len(), 128);
        assert_eq!(args.0.questions[0].body.len(), 4096);
        assert_eq!(args.0.questions[0].options[0].len(), 256);
        assert!(args.0.questions[0].blocking);
        assert!(!args.0.questions[2].blocking);
    }

    #[test]
    fn title_and_body_accept_exactly_4096_bytes_and_refuse_one_more() {
        for exact in ["x".repeat(4096), "界".repeat(1365) + "a"] {
            assert_eq!(exact.len(), 4096);
            let over = format!("{exact}a");
            let ask = |title: &str, body: &str| {
                parse_batch(json!({"title":title,"questions":[question(json!({"body":body}))]}))
                    .map(drop)
            };
            assert_eq!(ask(&exact, &exact), Ok(()));
            assert_eq!(
                ask(&over, "b"),
                Err("title must be nonblank and at most 4096 UTF-8 bytes".into())
            );
            assert_eq!(
                ask("t", &over),
                Err("question 1: body must be nonblank and at most 4096 UTF-8 bytes".into())
            );
        }
    }

    #[test]
    fn rejects_old_forms_invalid_counts_and_invalid_fields_in_any_question() {
        for input in [
            json!({"title":"Old form","options":[],"blocking":false}),
            json!({"questions":[{"title":"Q"}]}),
            json!({"title":"T","questions":[{"title":"Old per-question title"}]}),
            json!({"title":"T","questions":[]}),
            json!({"title":"T","questions": vec![question(json!({})); 6]}),
            json!({"title":"T","questions":[question(json!({}))],"extra":true}),
            json!({"questions":[question(json!({}))]}),
        ] {
            assert!(parse_batch(input.clone()).is_err(), "accepted {input}");
        }
        for bad_title in [json!(" \u{3000}"), json!("界".repeat(1366))] {
            assert!(
                parse_batch(json!({"title":bad_title,"questions":[question(json!({}))]})).is_err()
            );
        }
        for invalid in [
            json!({"heading":" \u{3000}"}),
            json!({"heading":"界".repeat(43)}),
            json!({"body":" "}),
            json!({"body":"界".repeat(1366)}),
            json!({"options":["界".repeat(86)]}),
            json!({"options":["A", "B", "C", "D"]}),
            json!({"options":[" \t"]}),
            json!({"extra":true}),
            json!({"blocking":""}),
        ] {
            assert!(
                parse_batch(json!({"title":"T","questions":[question(json!({})), question(invalid.clone())]})).is_err(),
                "accepted {invalid}"
            );
        }
        let mut missing_body = question(json!({}));
        missing_body.as_object_mut().unwrap().remove("body");
        assert!(parse_batch(json!({"title":"T","questions":[missing_body]})).is_err());
    }

    fn group(nonce: &str, size: usize) -> Vec<event_bus::UserQuestion> {
        event_bus::UserQuestion::new_group(
            nonce,
            "run-1",
            "run-1",
            "chat:Worker:t",
            "title",
            1,
            (0..size)
                .map(|i| event_bus::QuestionPrompt {
                    heading: format!("h{i}"),
                    body: format!("b{i}"),
                    options: vec![],
                    blocking: true,
                })
                .collect(),
        )
    }

    #[test]
    fn terminal_listing_drops_whole_oldest_groups_and_keeps_pending_ones() {
        let mut questions = Vec::new();
        for n in 0..8 {
            let mut answered = group(&format!("done{n}"), 5);
            for q in &mut answered {
                q.answer = Some("a".into());
            }
            questions.extend(answered);
        }
        questions.extend(group("open", 2));
        let listed = listing_window(questions);
        // 40 terminal questions exceed 32: whole oldest groups go until at most 32 stay.
        assert_eq!(listed.len(), 30 + 2);
        let dropped = ["qgroup-done0", "qgroup-done1"];
        assert!(
            listed
                .iter()
                .all(|q| !dropped.contains(&q.group_id.as_str()))
        );
        assert!(listed.iter().any(|q| q.group_id == "qgroup-open"));
    }
}
