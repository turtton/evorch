//! Answering a group of questions an agent asked.

use runtime::{AnswerQuestionError, GroupAnswerOutcome, Role};

use super::{
    ChatInput, CommandService, ComposerRole, GroupAnswerInput, HostCommand, HostEvent, RejectKind,
};

impl CommandService {
    /// Answers every question of one `ask_user` call or none. The saved result and the
    /// delivery result are reported apart: once the answers are committed, a failure to
    /// reach the agent never asks the user to answer again.
    pub(super) fn answer_user_question_group(
        &mut self,
        thread_id: String,
        group_id: String,
        answers: Vec<GroupAnswerInput>,
    ) -> Vec<HostEvent> {
        let reject =
            |kind: RejectKind, reason: String| vec![HostEvent::CommandRejected { kind, reason }];
        let members = match self.runtime.user_question_group(&group_id) {
            Ok(Some(members)) => members,
            Ok(None) => return reject(RejectKind::NotFound, "Unknown question group".into()),
            Err(reason) => return reject(RejectKind::Failed, reason),
        };
        if members.iter().any(|question| question.cancelled) {
            return reject(
                RejectKind::Conflict,
                "Questions were cancelled without an answer and can no longer be answered".into(),
            );
        }
        let first = &members[0];
        let chat_role = [Role::Worker, Role::Orchestrator]
            .into_iter()
            .find(|role| first.root_name == format!("chat:{}:{thread_id}", role.name()));
        let bound_runs = self
            .bindings
            .goal_runs
            .get(&thread_id)
            .into_iter()
            .chain(self.bindings.chat_runs.get(&thread_id))
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        // Consumer routing is not execution ownership. The shared helper
        // matches UI projection; the caller and live recipients are fenced
        // separately before any durable answer is written.
        if !members
            .iter()
            .all(|question| question.belongs_to_thread(&thread_id, &bound_runs))
        {
            return reject(
                RejectKind::Conflict,
                "Question belongs to a different or inactive conversation; resume its goal first"
                    .into(),
            );
        }
        // A new answer is input to the thread, and the call below both saves and delivers it. An
        // answered group keeps its idempotent reply.
        if !members.iter().all(event_bus::UserQuestion::is_answered)
            && let Some(reason) = crate::github::designation::refusal(
                self.sidebar_path
                    .as_deref()
                    .and_then(std::path::Path::parent),
                &self.runtime,
                &thread_id,
                true,
            )
        {
            return reject(RejectKind::Fenced, reason.into());
        }
        let items: Vec<storage::GroupAnswerItem> = answers
            .into_iter()
            .map(|answer| storage::GroupAnswerItem {
                question_id: answer.question_id,
                answer: answer.answer,
                expected_routing_revision: answer.expected_routing_revision,
            })
            .collect();
        // The storage write decides who answered first, so two answers that arrive
        // together cannot both believe they saved it.
        let (questions, delivery_error, newly_saved) = match self
            .runtime
            .answer_user_question_group_from_host(&group_id, &items)
        {
            Ok(GroupAnswerOutcome::Recorded {
                questions,
                delivery_error,
            }) => (questions, delivery_error, true),
            Ok(GroupAnswerOutcome::Repeated {
                questions,
                delivery_error,
            }) => (questions, delivery_error, false),
            Err(error) => {
                return reject(
                    match &error {
                        AnswerQuestionError::Unknown => RejectKind::NotFound,
                        AnswerQuestionError::Cancelled | AnswerQuestionError::Stale(_) => {
                            RejectKind::Conflict
                        }
                        AnswerQuestionError::AlreadyAnswered => RejectKind::AlreadyResolved,
                        AnswerQuestionError::Storage(_) | AnswerQuestionError::Failed(_) => {
                            RejectKind::Failed
                        }
                    },
                    error.to_string(),
                );
            }
        };
        let saved: Vec<HostEvent> = questions
            .iter()
            .map(|question| HostEvent::UserAnswerSaved {
                question_id: question.id.clone(),
                newly_saved,
            })
            .collect();
        let failed = |mut events: Vec<HostEvent>, reason: String| {
            events.push(HostEvent::CommandRejected {
                kind: RejectKind::Failed,
                reason,
            });
            events
        };
        if let Some(error) = delivery_error {
            return failed(
                saved,
                format!("Answers saved, but they could not be delivered: {error}"),
            );
        }
        if !newly_saved {
            return saved;
        }
        let active = match self.runtime.has_active_question_recipient(&first.id) {
            Ok(active) => active,
            Err(reason) => {
                return failed(
                    saved,
                    format!("Answers saved, but their recipient could not be confirmed: {reason}"),
                );
            }
        };
        if active {
            return saved;
        }
        // The resumed conversation reads every stored answer from the questions it
        // inherits and injects each one once, in creation order, unless its text is already
        // in the history. The chat input carries the first answer, exactly as a single
        // question's resume does, so that answer is not injected a second time and the
        // others follow it; one joined text would match none of them and repeat them all.
        let Some(text) = questions
            .first()
            .and_then(event_bus::UserQuestion::answer_message)
        else {
            return failed(
                saved,
                "Answers saved, but the stored questions have no answer text to resume with".into(),
            );
        };
        let mut events = self.submit_authorized(HostCommand::SendChat(ChatInput {
            submission_id: String::new(),
            fork_seed: None,
            project_root: None,
            thread_id,
            text,
            attachments: Vec::new(),
            model_preference: runtime::ModelPreferenceUpdate::Keep,
            composer_role: if chat_role == Some(Role::Worker) {
                ComposerRole::Worker
            } else {
                ComposerRole::Orchestrator
            },
            skills: Vec::new(),
            thread_review: None,
        }));
        events.splice(0..0, saved);
        for event in &mut events {
            if let HostEvent::ChatRejected { reason, .. } = event {
                *reason = format!(
                    "Answers saved, but the conversation could not resume: {reason}. Fix the cause and resume it."
                );
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use event_bus::QuestionPrompt;

    use super::*;

    // Given: the protocol's answer bound and the core's own
    // When: compared
    // Then: they are equal, so a client never offers an answer the core refuses
    #[test]
    fn the_protocol_and_the_core_bound_an_answer_alike() {
        assert_eq!(
            workbench_protocol::limits::MAX_QUESTION_ANSWER_BYTES,
            storage::MAX_USER_ANSWER_BYTES
        );
    }

    struct HeldModel;

    #[async_trait::async_trait]
    impl runtime::AgentModel for HeldModel {
        async fn complete(
            &self,
            _: &runtime::AgentInvocationContext,
            _: Role,
            _: &[providers::Message],
            _: &[providers::ToolSpec],
        ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
            std::future::pending().await
        }

        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "held".into()
        }
    }

    fn prompt(heading: &str) -> QuestionPrompt {
        QuestionPrompt {
            heading: heading.into(),
            body: format!("{heading}?"),
            options: vec![],
            blocking: true,
        }
    }

    #[tokio::test]
    async fn wrong_thread_cannot_answer_and_first_durable_group_answer_wins() {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("answers.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(event_bus::EventBus::new(64));
        let runtime = runtime::AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(HeldModel),
        )
        .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
        let run = runtime
            .delegate_chat("thread-1", Role::Worker, "Task".into(), Default::default())
            .unwrap();
        let storage::lane_delivery::LaneQuestionCreated::Created(questions) = runtime
            .request_user_questions(run, "Plan".into(), vec![prompt("One"), prompt("Two")])
            .unwrap()
        else {
            panic!("capacity");
        };
        let group_id = questions[0].group_id.clone();
        let mut service = CommandService::new(runtime.clone(), tokio::runtime::Handle::current());
        let answer = |thread: &str, texts: &[&str]| HostCommand::AnswerUserQuestionGroup {
            thread_id: thread.into(),
            group_id: group_id.clone(),
            answers: questions
                .iter()
                .zip(texts)
                .map(|(question, text)| GroupAnswerInput {
                    question_id: question.id.clone(),
                    answer: (*text).into(),
                    expected_routing_revision: None,
                })
                .collect(),
        };
        assert!(matches!(
            service
                .submit_authorized(answer("other-thread", &["a", "b"]))
                .as_slice(),
            [HostEvent::CommandRejected {
                kind: RejectKind::Conflict,
                ..
            }]
        ));
        assert!(
            runtime
                .user_question_group(&group_id)
                .unwrap()
                .unwrap()
                .iter()
                .all(|question| question.answer.is_none())
        );
        // Not every member: nothing is saved.
        let mut partial = answer("thread-1", &["a", "b"]);
        let HostCommand::AnswerUserQuestionGroup { answers, .. } = &mut partial else {
            unreachable!()
        };
        answers.pop();
        assert!(matches!(
            service.submit_authorized(partial).as_slice(),
            [HostEvent::CommandRejected { .. }]
        ));
        assert!(
            runtime
                .user_question_group(&group_id)
                .unwrap()
                .unwrap()
                .iter()
                .all(|question| question.answer.is_none())
        );
        let saved = service.submit_authorized(answer("thread-1", &["a", "b"]));
        assert!(
            matches!(
                saved.as_slice(),
                [
                    HostEvent::UserAnswerSaved {
                        newly_saved: true,
                        ..
                    },
                    HostEvent::UserAnswerSaved {
                        newly_saved: true,
                        ..
                    },
                    ..
                ]
            ),
            "{saved:?}"
        );
        assert!(matches!(
            service
                .submit_authorized(answer("thread-1", &["a", "b"]))
                .as_slice(),
            [
                HostEvent::UserAnswerSaved {
                    newly_saved: false,
                    ..
                },
                HostEvent::UserAnswerSaved {
                    newly_saved: false,
                    ..
                }
            ]
        ));
        assert!(matches!(
            service
                .submit_authorized(answer("thread-1", &["a", "different"]))
                .as_slice(),
            [HostEvent::CommandRejected {
                kind: RejectKind::AlreadyResolved,
                ..
            }]
        ));
        let stored = runtime.user_question_group(&group_id).unwrap().unwrap();
        assert_eq!(
            stored
                .iter()
                .map(|question| question.answer.as_deref())
                .collect::<Vec<_>>(),
            [Some("a"), Some("b")]
        );
        runtime.cancel(run).unwrap();
        runtime.wait(run).await.unwrap();
    }
}
