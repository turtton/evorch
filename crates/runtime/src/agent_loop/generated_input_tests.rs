//! #1601: a user message the host generated (an agent's message, a notice, an injection of
//! rules) records its origin at the position where it is appended, so the idle SDK summary's
//! record of answered input still names the user's latest instruction after it.

use super::super::*;
use super::elapsed_budget_tests::child_fixture;
use crate::compaction::sdk_projection::answered_inputs;
use crate::escalation_review::support::SingleQuestion as _;
use event_bus::{AgentMessage, AgentMessageKind};

const INSTRUCTION: &str = "INSTRUCTION-LATEST";

/// A purpose, the user's latest instruction and the answer to it.
fn seed(state: &mut LoopState) {
    state.context.push_user("PURPOSE");
    state.context.push_user(INSTRUCTION);
    state.context.push_assistant(providers::Message {
        role: providers::Role::Assistant,
        content: vec![ContentBlock::Text {
            text: "working".into(),
        }],
    });
}

/// Closes the turn after the generated message and returns the quoted record the idle summary
/// hands on of the input from the latest instruction on.
fn answered_record(state: &mut LoopState, generated: &str) -> String {
    let appended = state
        .context
        .messages
        .last()
        .is_some_and(|message| message.role == providers::Role::User);
    assert!(appended, "the site appended a user message");
    state.context.push_assistant(providers::Message {
        role: providers::Role::Assistant,
        content: vec![ContentBlock::Text {
            text: "done".into(),
        }],
    });
    let blocks = answered_inputs(
        &state.context.messages,
        (1, state.context.messages.len()),
        &state.context.provenance,
    )
    .unwrap();
    let record = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !record.contains(generated),
        "the generated message is not the record: {record}"
    );
    record
}

#[tokio::test]
async fn an_unrecorded_user_message_would_replace_the_instruction() {
    // The control: a plain user message with no origin is the latest instruction by position.
    let (_cancel, cancel_rx) = watch::channel(RunInterrupt::None);
    let (_runtime, mut state) = super::super::delegate_cleanup_tests::fixture(cancel_rx);
    seed(&mut state);
    state.context.push_user("UNRECORDED-NOTICE");
    state.context.push_assistant(providers::Message {
        role: providers::Role::Assistant,
        content: vec![ContentBlock::Text {
            text: "done".into(),
        }],
    });
    let blocks = answered_inputs(
        &state.context.messages,
        (1, state.context.messages.len()),
        &state.context.provenance,
    )
    .unwrap();
    let shown = format!("{blocks:?}");
    assert!(shown.contains("UNRECORDED-NOTICE") && !shown.contains(INSTRUCTION));
}

#[tokio::test]
async fn an_agent_message_does_not_push_the_instruction_out_of_the_record() {
    let (_cancel, _runtime, mut state) = child_fixture().await;
    seed(&mut state);
    state
        .task
        .mailbox
        .try_push(AgentMessage {
            message_id: "generated-1".into(),
            sender_run_id: state.task.parent.unwrap().to_string(),
            recipient_run_id: state.task.run_id.to_string(),
            kind: AgentMessageKind::Send,
            content: "AGENT-NOTICE".into(),
            reply_to: None,
        })
        .unwrap();
    state.inject_parent_messages();
    let record = answered_record(&mut state, "AGENT-NOTICE");
    assert!(record.contains(INSTRUCTION), "{record}");
}

#[tokio::test]
async fn a_parent_agents_answer_does_not_push_the_instruction_out_of_the_record() {
    let (_cancel, runtime, mut state) = child_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("answers.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let runtime = runtime.with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
    seed(&mut state);
    let question = runtime
        .request_user_question(state.task.run_id, "scope?".into(), vec![], false)
        .unwrap();
    runtime
        .answer_subagent_question(state.task.parent.unwrap(), &question.id, "PARENT-ANSWER")
        .await
        .unwrap();
    assert!(state.flush_user_answers().unwrap());
    let record = answered_record(&mut state, "PARENT-ANSWER");
    assert!(record.contains(INSTRUCTION), "{record}");
}

#[tokio::test]
async fn a_host_answer_is_the_users_input_and_stays_in_the_record() {
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("host-answer.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let store = crate::RunStore::open(&config, storage.handle()).unwrap();
    let (_cancel, cancel_rx) = watch::channel(RunInterrupt::None);
    let (runtime, mut state) =
        super::super::delegate_cleanup_tests::store_fixture(cancel_rx, store);
    seed(&mut state);
    let question = runtime
        .request_user_question(state.task.run_id, "scope?".into(), vec![], false)
        .unwrap();
    runtime
        .answer_user_question_group_from_host(
            &question.group_id,
            &[storage::GroupAnswerItem {
                question_id: question.id.clone(),
                answer: "HOST-ANSWER".into(),
                expected_routing_revision: None,
            }],
        )
        .unwrap();
    assert!(state.flush_user_answers().unwrap());
    state.context.push_assistant(providers::Message {
        role: providers::Role::Assistant,
        content: vec![ContentBlock::Text {
            text: "done".into(),
        }],
    });
    let blocks = answered_inputs(
        &state.context.messages,
        (1, state.context.messages.len()),
        &state.context.provenance,
    )
    .unwrap();
    let shown = format!("{blocks:?}");
    assert!(shown.contains("HOST-ANSWER"), "{shown}");
}

#[tokio::test]
async fn a_file_touch_notice_does_not_push_the_instruction_out_of_the_record() {
    let (_cancel, runtime, mut state) = child_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let file = root.join("shared.rs");
    std::fs::write(&file, "shared").unwrap();
    state.file_touch = runtime.shared.file_touch.subscribe(
        state.task.run_id.to_string(),
        "thread-reader".into(),
        &root,
    );
    let editor = runtime
        .shared
        .file_touch
        .subscribe("run-editor".into(), "thread-editor".into(), &root)
        .unwrap();
    state
        .file_touch
        .as_ref()
        .unwrap()
        .observer()
        .observe(tools::FileAccess::Read(&file));
    editor.observer().observe(tools::FileAccess::Written(&file));
    seed(&mut state);
    state.flush_file_touches();
    let record = answered_record(&mut state, "shared.rs");
    assert!(record.contains(INSTRUCTION), "{record}");
}

#[tokio::test]
async fn an_allowed_directory_listing_does_not_push_the_instruction_out_of_the_record() {
    let (_cancel, _runtime, mut state) = child_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let skill = root.join(".agents/evorch/skills/local");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: local\ndescription: ALLOWED-LISTING steps\n---\nbody\n",
    )
    .unwrap();
    seed(&mut state);
    state.append_allowed_instructions(std::collections::BTreeMap::from([(
        root.clone(),
        vec![root.join("x.rs")],
    )]));
    let record = answered_record(&mut state, "ALLOWED-LISTING");
    assert!(record.contains(INSTRUCTION), "{record}");
}

#[tokio::test]
async fn an_internal_notice_does_not_push_the_instruction_out_of_the_record() {
    let (_cancel, _runtime, mut state) = child_fixture().await;
    seed(&mut state);
    assert!(state.take_user_input((
        "INTERNAL-NOTICE".into(),
        false,
        None,
        0,
        crate::ModelPreferenceUpdate::Keep
    )));
    let record = answered_record(&mut state, "INTERNAL-NOTICE");
    assert!(record.contains(INSTRUCTION), "{record}");
}

#[tokio::test]
async fn a_trusted_follow_up_is_the_users_input_and_stays_in_the_record() {
    let (_cancel, _runtime, mut state) = child_fixture().await;
    seed(&mut state);
    assert!(state.take_user_input((
        "TRUSTED-FOLLOW-UP".into(),
        true,
        None,
        0,
        crate::ModelPreferenceUpdate::Keep
    )));
    state.context.push_assistant(providers::Message {
        role: providers::Role::Assistant,
        content: vec![ContentBlock::Text {
            text: "done".into(),
        }],
    });
    let blocks = answered_inputs(
        &state.context.messages,
        (1, state.context.messages.len()),
        &state.context.provenance,
    )
    .unwrap();
    assert!(format!("{blocks:?}").contains("TRUSTED-FOLLOW-UP"));
}
