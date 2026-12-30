//! Durable, non-blocking clarification requests. These never grant tool permissions.
use crate::{AgentRuntime, RunId};
use event_bus::{AgentRunPhase, AnswerOrigin, Event, ToolEvent, UserQuestion};
use storage::{
    StorageError,
    lane_delivery::{LaneQuestionCreated, QuestionCapacityBlocked},
    question_refs::{AskExtras, AskRef, QuestionRefOrigin, WakeAttachment},
};

pub(crate) use event_bus::QuestionPrompt;

#[cfg(test)]
#[path = "questions_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "questions/ask_group_tests.rs"]
mod ask_group_tests;
#[cfg(test)]
#[path = "questions/ask_wake_tests.rs"]
mod ask_wake_tests;
mod continuation;
pub(super) mod delivery;
mod forwarding;
#[cfg(test)]
#[path = "questions/lane_tests.rs"]
mod lane_tests;
pub(crate) mod routing;
#[cfg(test)]
pub(crate) mod single_tests;

/// How [`AgentRuntime::wait_or_blocked_on_user`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunWait {
    /// The run reached a terminal phase.
    Ended(AgentRunPhase),
    /// The run is `Waiting` while blocking questions to the user have no answer.
    BlockedOnUser(Vec<UserQuestion>),
}

/// How a group answer submitted with [`AgentRuntime::answer_user_question_group_from_host`]
/// ended. In both cases the answers are stored; `delivery_error` reports only that a live
/// recipient could not be updated afterwards, which never asks the submitter to answer again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupAnswerOutcome {
    /// This call stored every answer.
    Recorded {
        questions: Vec<UserQuestion>,
        delivery_error: Option<String>,
    },
    /// Every question already held exactly these answers from the same answerer; nothing
    /// was stored.
    Repeated {
        questions: Vec<UserQuestion>,
        delivery_error: Option<String>,
    },
}

impl GroupAnswerOutcome {
    pub fn into_questions(self) -> Vec<UserQuestion> {
        match self {
            Self::Recorded { questions, .. } | Self::Repeated { questions, .. } => questions,
        }
    }
    pub fn questions(&self) -> &[UserQuestion] {
        match self {
            Self::Recorded { questions, .. } | Self::Repeated { questions, .. } => questions,
        }
    }
    pub fn delivery_error(&self) -> Option<&str> {
        match self {
            Self::Recorded { delivery_error, .. } | Self::Repeated { delivery_error, .. } => {
                delivery_error.as_deref()
            }
        }
    }
}

/// An answer failure, preserving ownership errors for host refusal classification.
/// Nothing was stored for any of them.
#[derive(Debug, thiserror::Error)]
pub enum AnswerQuestionError {
    /// The group was cancelled by offline maintenance: terminal, never answered.
    #[error("question cancelled: it was closed without an answer and can no longer be answered")]
    Cancelled,
    #[error("unknown question group")]
    Unknown,
    /// Answered before, differently or by another answerer.
    #[error("question group was already answered")]
    AlreadyAnswered,
    /// The routing changed since the submitter looked; the group has to be read again.
    #[error("{0}")]
    Stale(#[source] StorageError),
    /// Storage refused or failed; nothing was stored.
    #[error(transparent)]
    Storage(StorageError),
    #[error("{0}")]
    Failed(String),
}

impl From<String> for AnswerQuestionError {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

impl From<&str> for AnswerQuestionError {
    fn from(reason: &str) -> Self {
        Self::Failed(reason.into())
    }
}

/// What a creation leaves to publish.
enum CommittedQuestions {
    Created {
        questions: Vec<UserQuestion>,
        /// The members of the group this one closed.
        replaced: Vec<UserQuestion>,
    },
    Blocked {
        diagnostic: QuestionCapacityBlocked,
        /// Set for a lane root, whose lane shows the refusal.
        lane_thread: Option<String>,
    },
}

/// The model-facing text of a refused creation; it never carries a named target.
fn creation_error(error: StorageError) -> String {
    match error {
        StorageError::QuestionRef {
            index,
            kind: "plan_task",
            ..
        } => format!(
            "{} {} cannot be used: it does not name a task of this conversation's plan",
            crate::meta::ASK_PLAN_REF_REFUSAL,
            index + 1
        ),
        StorageError::QuestionRef { index, kind, .. } => format!(
            "ref_rejected: ref {} ({kind}) is not in this conversation's scope, does not exist or cannot be read",
            index + 1
        ),
        StorageError::Supersede(reason) => format!("supersede_rejected: {}", reason.as_str()),
        error => error.to_string(),
    }
}

impl AgentRuntime {
    /// Waits for the run like [`AgentRuntime::wait`], but also returns when the run is
    /// `Waiting` with a blocking question unanswered: a host with no one to answer
    /// (a headless run) would otherwise wait for ever.
    ///
    /// This reads state, not events: the run's phase and the persisted questions, woken
    /// by changes of either. Events can be dropped for a slow subscriber; neither of
    /// these can be missed, and a caller that starts waiting late still sees the state.
    ///
    /// # Errors
    /// [`crate::RuntimeError::UnknownRun`] when the run is not registered.
    pub async fn wait_or_blocked_on_user(
        &self,
        run_id: RunId,
    ) -> Result<RunWait, crate::RuntimeError> {
        self.wait_admission(run_id).await?;
        let mut phase_rx = self.entry(run_id)?.phase_rx.clone();
        let mut question_changes = self.shared.question_version.subscribe();
        loop {
            // Mark both as seen before reading the state they announce, so a change
            // after the read wakes the wait again.
            let phase = *phase_rx.borrow_and_update();
            question_changes.borrow_and_update();
            match phase {
                AgentRunPhase::Stopped | AgentRunPhase::Done | AgentRunPhase::Error => {
                    // Terminal publication holds runs until its completion relay finishes.
                    drop(self.entry(run_id)?);
                    return Ok(RunWait::Ended(phase));
                }
                AgentRunPhase::Waiting => {
                    if let Ok(questions) = self.user_answers(run_id) {
                        let pending: Vec<UserQuestion> = questions
                            .into_iter()
                            .filter(|question| question.blocking && question.is_pending())
                            .collect();
                        if !pending.is_empty() {
                            return Ok(RunWait::BlockedOnUser(pending));
                        }
                    }
                }
                AgentRunPhase::Pending | AgentRunPhase::Running => {}
            }
            tokio::select! {
                changed = phase_rx.changed() => {
                    if changed.is_err() {
                        return Ok(RunWait::Ended(*phase_rx.borrow()));
                    }
                }
                _ = question_changes.changed() => {}
            }
        }
    }

    /// Creates a group of one question. For callers that ask a single thing: the
    /// question text is also the group's title.
    pub fn request_user_question(
        &self,
        run: RunId,
        title: String,
        options: Vec<String>,
        blocking: bool,
    ) -> Result<UserQuestion, String> {
        let _retention_admission = self.retention_run_admission(run);
        match self.request_user_question_outcome(run, title, options, blocking)? {
            storage::lane_delivery::LaneQuestionCreated::Created(question) => Ok(*question),
            storage::lane_delivery::LaneQuestionCreated::CapacityBlocked(diagnostic) => {
                Err(format!(
                    "question_capacity_blocked: {:?} limit {}",
                    diagnostic.capacity,
                    diagnostic.capacity.limit()
                ))
            }
        }
    }

    pub(crate) fn request_user_question_outcome(
        &self,
        run: RunId,
        title: String,
        options: Vec<String>,
        blocking: bool,
    ) -> Result<LaneQuestionCreated, String> {
        let _retention_admission = self.retention_run_admission(run);
        self.request_question_with_binding(
            run,
            title,
            options,
            blocking,
            routing::LaneQuestionBindingSource::lane_question_binding(self),
        )
    }

    fn request_question_with_binding(
        &self,
        run: RunId,
        title: String,
        options: Vec<String>,
        blocking: bool,
        binding: event_bus::lane::LaneDeliveryBinding,
    ) -> Result<LaneQuestionCreated, String> {
        let mut heading_end = title.len().min(128);
        while !title.is_char_boundary(heading_end) {
            heading_end -= 1;
        }
        Ok(
            match self.request_questions_with_binding(
                run,
                title.clone(),
                vec![QuestionPrompt {
                    heading: title[..heading_end].to_owned(),
                    body: title,
                    options,
                    blocking,
                }],
                binding,
            )? {
                LaneQuestionCreated::Created(mut questions) => {
                    LaneQuestionCreated::Created(Box::new(questions.remove(0)))
                }
                LaneQuestionCreated::CapacityBlocked(diagnostic) => {
                    LaneQuestionCreated::CapacityBlocked(diagnostic)
                }
            },
        )
    }

    /// Model-facing creation: one `ask_user` call is one group with one requester and
    /// one durable commit.
    pub fn request_user_questions(
        &self,
        run: RunId,
        group_title: String,
        prompts: Vec<QuestionPrompt>,
    ) -> Result<LaneQuestionCreated<Vec<UserQuestion>>, String> {
        let _retention_admission = self.retention_run_admission(run);
        self.request_questions_with_binding(
            run,
            group_title,
            prompts,
            routing::LaneQuestionBindingSource::lane_question_binding(self),
        )
    }

    /// [`Self::request_user_questions`] with references or a replaced group, for a
    /// conversation or lane root. The thread's plan authority gate is held from the root
    /// check through the writer commit, so the root binding cannot move between them.
    pub(crate) fn request_user_question_group(
        &self,
        caller: &crate::conversation_plan::Caller<'_>,
        group_title: String,
        prompts: Vec<QuestionPrompt>,
        refs: Vec<(AskRef, QuestionRefOrigin)>,
        supersedes: Option<String>,
        wake: Option<WakeAttachment>,
    ) -> Result<LaneQuestionCreated<Vec<UserQuestion>>, String> {
        let _retention_admission = self.retention_run_admission(caller.run);
        let binding = routing::LaneQuestionBindingSource::lane_question_binding(self);
        let committed = self.with_plan_authority(caller, |_, thread| {
            let extras = AskExtras {
                asking_thread: thread.into(),
                caller_run: caller.run.to_string(),
                refs,
                supersedes,
                wake,
            };
            self.commit_questions(caller.run, group_title, prompts, binding, Some(extras))
        })?;
        Ok(self.publish_questions(caller.run, committed))
    }

    /// [`Self::request_user_questions`] with what woke the asking root. The sources are the
    /// host's own observations and grant nothing, so no plan authority is taken; a group with
    /// references or a replaced group goes through [`Self::request_user_question_group`].
    pub(crate) fn request_user_questions_with_wake(
        &self,
        run: RunId,
        group_title: String,
        prompts: Vec<QuestionPrompt>,
        wake: WakeAttachment,
    ) -> Result<LaneQuestionCreated<Vec<UserQuestion>>, String> {
        // The sources are stored against the asking thread; without one there is no group to
        // attach them to.
        let Some(asking_thread) = self.goal_thread(run) else {
            return self.request_user_questions(run, group_title, prompts);
        };
        let _retention_admission = self.retention_run_admission(run);
        let extras = AskExtras {
            asking_thread,
            caller_run: run.to_string(),
            refs: Vec::new(),
            supersedes: None,
            wake: Some(wake),
        };
        let binding = routing::LaneQuestionBindingSource::lane_question_binding(self);
        let committed = self.commit_questions(run, group_title, prompts, binding, Some(extras))?;
        Ok(self.publish_questions(run, committed))
    }

    fn request_questions_with_binding(
        &self,
        run: RunId,
        group_title: String,
        prompts: Vec<QuestionPrompt>,
        binding: event_bus::lane::LaneDeliveryBinding,
    ) -> Result<LaneQuestionCreated<Vec<UserQuestion>>, String> {
        let committed = self.commit_questions(run, group_title, prompts, binding, None)?;
        Ok(self.publish_questions(run, committed))
    }

    /// Writes one group and nothing else.
    fn commit_questions(
        &self,
        run: RunId,
        group_title: String,
        prompts: Vec<QuestionPrompt>,
        binding: event_bus::lane::LaneDeliveryBinding,
        extras: Option<AskExtras>,
    ) -> Result<CommittedQuestions, String> {
        self.validate_run_mutation(run).map_err(|e| e.to_string())?;
        let store = self
            .shared
            .run_store
            .get()
            .ok_or("durable question storage is not configured")?;
        let (root, name) = {
            let mut root = run;
            loop {
                let entry = self.entry(root).map_err(|e| e.to_string())?;
                match entry.parent {
                    Some(parent) => root = parent,
                    None => break (root, entry.name.clone()),
                }
            }
        };
        let at_ns = crate::run_store::review_time_ns();
        let questions = {
            let mut random = [0_u8; 16];
            getrandom::fill(&mut random).map_err(|e| e.to_string())?;
            let nonce = random
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>();
            UserQuestion::new_group(
                &nonce,
                &run.to_string(),
                &root.to_string(),
                &name,
                &group_title,
                at_ns,
                prompts,
            )
        };
        self.validate_run_mutation(run).map_err(|e| e.to_string())?;
        let lane = {
            let entry = self.entry(run).map_err(|e| e.to_string())?;
            let is_lane_root = entry.parent.is_none() && entry.config.lane_scope.is_some();
            drop(entry);
            if is_lane_root {
                let thread = self
                    .goal_thread(run)
                    .ok_or("lane requester has no thread")?;
                let lane = store
                    .handle
                    .lane_by_thread(&thread)
                    .map_err(|e| e.to_string())?
                    .ok_or("lane record is missing")?;
                if lane.root_run_id.as_deref() != Some(&run.to_string()) {
                    return Err("not the current lane root".into());
                }
                Some(lane)
            } else {
                None
            }
        };
        #[cfg(test)]
        if let Ok(execution) = self.execution_snapshot(run) {
            self.execution_hook(super::cancellation::HookPoint::AskBeforeCommit, &execution);
        }
        if let Some(lane) = lane {
            let lane_thread = lane.thread_id.clone();
            let requester = event_bus::lane::QuestionRequester {
                run_id: run.to_string(),
                root_run_id: root.to_string(),
                thread_id: lane.thread_id,
            };
            return match store
                .handle
                .create_lane_question_group(
                    lane.lane_id,
                    questions,
                    requester,
                    binding,
                    at_ns,
                    extras,
                )
                .map_err(creation_error)?
            {
                LaneQuestionCreated::Created(questions) => Ok(CommittedQuestions::Created {
                    questions,
                    replaced: Vec::new(),
                }),
                LaneQuestionCreated::CapacityBlocked(diagnostic) => {
                    Ok(CommittedQuestions::Blocked {
                        diagnostic,
                        lane_thread: Some(lane_thread),
                    })
                }
            };
        }
        match store
            .handle
            .create_user_question_group(questions.clone(), extras)
        {
            Ok(created) => Ok(CommittedQuestions::Created {
                questions,
                replaced: created.replaced,
            }),
            Err(StorageError::QuestionCapacity(capacity)) => Ok(CommittedQuestions::Blocked {
                diagnostic: QuestionCapacityBlocked {
                    requester_run_id: run.to_string(),
                    capacity,
                    attempts: 1,
                    first_at_ns: at_ns,
                    last_at_ns: at_ns,
                },
                lane_thread: None,
            }),
            Err(error) => Err(creation_error(error)),
        }
    }

    /// What follows a committed group, with no lock held.
    fn publish_questions(
        &self,
        run: RunId,
        committed: CommittedQuestions,
    ) -> LaneQuestionCreated<Vec<UserQuestion>> {
        let (questions, replaced) = match committed {
            CommittedQuestions::Blocked {
                diagnostic,
                lane_thread,
            } => {
                if let Some(lane_thread) = lane_thread {
                    self.lane_state_changed(
                        &lane_thread,
                        event_bus::DiagnosticSeverity::Warning,
                        "question_capacity_blocked",
                        &run.to_string(),
                    );
                }
                return LaneQuestionCreated::CapacityBlocked(diagnostic);
            }
            CommittedQuestions::Created {
                questions,
                replaced,
            } => (questions, replaced),
        };
        #[cfg(test)]
        if let Ok(execution) = self.execution_snapshot(run) {
            self.execution_hook(super::cancellation::HookPoint::AskAfterCommit, &execution);
        }
        for question in replaced.iter().chain(&questions) {
            self.cache_wait_question(question);
        }
        self.queue_subagent_question(&questions);
        for question in replaced.iter().chain(&questions) {
            self.shared
                .bus
                .emit(Event::new(ToolEvent::UserQuestionUpdated {
                    question: question.clone(),
                }));
        }
        self.shared
            .question_version
            .send_modify(|version| *version = version.wrapping_add(1));
        // A lane batch uses one routing snapshot, so it has at most one lead to wake.
        if let Some(event_bus::lane::QuestionResponder::Lead { thread_id }) = questions
            .first()
            .and_then(|question| question.responder.as_ref())
        {
            routing::LaneQuestionBindingSource::schedule_lane_question_delivery(self, thread_id);
        }
        LaneQuestionCreated::Created(questions)
    }

    /// Read clarification requests owned by one direct child. The parent can
    /// answer from task context or ask the user on its own run.
    pub fn subagent_questions(
        &self,
        caller: RunId,
        child: RunId,
    ) -> Result<Vec<UserQuestion>, String> {
        self.validate_question_parent(caller, child)?;
        // Explicit parent resumption can precede lazy child restoration. The
        // durable direct-parent check above authorizes this bounded lookup.
        let store = self
            .shared
            .run_store
            .get()
            .ok_or("question storage is not configured")?;
        self.filter_handoff_questions(
            child,
            store.user_questions(child).map_err(|e| e.to_string())?,
        )
    }

    /// Answer every question of a direct child's group without granting any tool
    /// permission. The host-facing answer API remains the only way to answer root
    /// questions. If the child is finalizing, wait for cleanup before continuing its
    /// history. The child continues once for the whole group, not once per question.
    pub async fn answer_subagent_question_group(
        &self,
        caller: RunId,
        group_id: &str,
        answers: &[(String, String)],
    ) -> Result<Vec<UserQuestion>, String> {
        let _retention_admission = self.retention_run_admission(caller);
        let (child, outcome) = self.persist_subagent_answer(caller, group_id, answers)?;
        let questions = outcome.into_questions();
        // A repeated answer still drives the continuation: it is how a saved answer
        // whose continuation failed is recovered, and a child that already holds the
        // answers in its history is left alone.
        self.resume_answered_child(caller, child, &questions[0])
            .await
            .map_err(|error| error.to_string())?;
        Ok(questions)
    }

    fn persist_subagent_answer(
        &self,
        caller: RunId,
        group_id: &str,
        answers: &[(String, String)],
    ) -> Result<(RunId, GroupAnswerOutcome), String> {
        let store = self
            .shared
            .run_store
            .get()
            .ok_or("question storage is not configured")?;
        // finish_success holds this same gate for its final answer check and
        // mailbox closure. An accepted answer is either live work or a restore.
        let _completion = store
            .restore_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let group = self
            .user_question_group(group_id)?
            .ok_or("unknown question group")?;
        self.deny_deleted_run(&group[0].run_id)
            .map_err(|deleted| deleted.to_string())?;
        let child = crate::meta::parse_run_id(&group[0].run_id)?;
        self.validate_question_parent(caller, child)?;
        self.validate_run_mutation(caller)
            .map_err(|e| e.to_string())?;
        let items = answers
            .iter()
            .map(|(question_id, answer)| storage::GroupAnswerItem {
                question_id: question_id.clone(),
                answer: answer.clone(),
                expected_routing_revision: None,
            })
            .collect::<Vec<_>>();
        let outcome = self
            .answer_group_with_origin(
                group_id,
                &items,
                AnswerOrigin::ParentAgent {
                    answered_by_run_id: caller.to_string(),
                },
            )
            .map_err(|error| error.to_string())?;
        Ok((child, outcome))
    }

    fn validate_question_parent(&self, caller: RunId, child: RunId) -> Result<(), String> {
        self.validate_run_mutation(caller)
            .map_err(|e| e.to_string())?;
        let parent = self.entry(caller).map_err(|e| e.to_string())?;
        if parent.role != crate::Role::Orchestrator {
            return Err("only an orchestrator can resolve subagent questions".into());
        }
        drop(parent);
        let direct_parent = match self.entry(child) {
            Ok(entry) => entry.parent,
            Err(_) => self
                .shared
                .run_store
                .get()
                .ok_or("question storage is not configured")?
                .restore_parent(child)
                .map_err(|e| e.to_string())?
                .flatten()
                .and_then(|id| id.parse().ok()),
        };
        if direct_parent != Some(caller) {
            return Err("question requester is not a direct child of this orchestrator".into());
        }
        Ok(())
    }

    pub fn user_question(&self, id: &str) -> Result<Option<UserQuestion>, String> {
        self.shared
            .run_store
            .get()
            .ok_or("question storage is not configured")?
            .user_question(id)
            .map_err(|e| e.to_string())
    }

    /// The questions of one `ask_user` call in slot order; `None` for an unknown group.
    pub fn user_question_group(&self, group_id: &str) -> Result<Option<Vec<UserQuestion>>, String> {
        self.shared
            .run_store
            .get()
            .ok_or("question storage is not configured")?
            .user_question_group(group_id)
            .map_err(|e| e.to_string())
    }

    /// Host-facing answer API: every question of a group in one call, or none. A live run
    /// must still have current mutation authority. Offline answers are persisted for
    /// explicit conversation resumption, never replaying tools.
    ///
    /// The result separates what was saved from what could be delivered: once the
    /// answers are committed, a failed reflection to a live recipient is reported in
    /// the outcome and never as a failed answer.
    ///
    /// # Errors
    /// Unknown group, a set of answers that is not exactly the group, a stale routing
    /// revision, a cancelled or differently answered group, missing storage and
    /// persistence failures. Nothing is stored for any of them.
    pub fn answer_user_question_group_from_host(
        &self,
        group_id: &str,
        answers: &[storage::GroupAnswerItem],
    ) -> Result<GroupAnswerOutcome, AnswerQuestionError> {
        let _retention_admission = self.retention_admission();
        self.answer_group_with_origin(
            group_id,
            answers,
            AnswerOrigin::Host {
                channel: Default::default(),
            },
        )
    }

    fn answer_group_with_origin(
        &self,
        group_id: &str,
        items: &[storage::GroupAnswerItem],
        origin: AnswerOrigin,
    ) -> Result<GroupAnswerOutcome, AnswerQuestionError> {
        // Only a host answer is the user's word and becomes review evidence; a
        // parent agent's answer never does, whatever it relays.
        let trusted_user = origin
            == AnswerOrigin::Host {
                channel: Default::default(),
            };
        let members = self
            .user_question_group(group_id)?
            .ok_or(AnswerQuestionError::Unknown)?;
        if members.iter().any(|question| question.cancelled) {
            // Before any evidence, routing or idempotent-retry handling: a cancelled
            // group is not an answered one, whatever was sent earlier.
            return Err(AnswerQuestionError::Cancelled);
        }
        let store = self
            .shared
            .run_store
            .get()
            .ok_or("question storage is not configured")?;
        let mut recipients: Vec<String> = Vec::new();
        for member in &members {
            for recipient in self.handoff_answer_recipients(
                member,
                store
                    .user_question_recipients(&member.id)
                    .map_err(|e| e.to_string())?,
            )? {
                if !recipients.contains(&recipient) {
                    recipients.push(recipient);
                }
            }
        }
        // Serialize host evidence writes and resync with the same map fence as chat.
        let reviews = self
            .shared
            .review_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let recipient_roots: Result<Vec<_>, String> = if trusted_user {
            recipients
                .iter()
                .map(|recipient| {
                    let registered = reviews.contains_key(&crate::meta::parse_run_id(recipient)?);
                    let root = answer_evidence_root(store, recipient, registered)?;
                    Ok((recipient, root))
                })
                .collect()
        } else {
            Ok(Vec::new())
        };
        // The recipient may be offline even though descendants hold its review
        // evidence. Match the durable root and keep the original recipient as the
        // evidence target, rather than granting it to every run of that root.
        let mut targets: Vec<(&str, &crate::escalation_review::ReviewRunContext)> = Vec::new();
        if let Ok(recipient_roots) = &recipient_roots {
            for (recipient, root) in recipient_roots {
                for review in reviews.values().filter(|review| {
                    review.root_run_id == *root && review.lineage_run_ids.contains(recipient)
                }) {
                    if let Some((addressed, _)) = targets.iter_mut().find(|(_, existing)| {
                        std::sync::Arc::ptr_eq(&existing.user_requests, &review.user_requests)
                    }) {
                        // Linked recipients share one answer. If it was addressed to the
                        // root, keep that address so every descendant can see it.
                        if recipient.as_str() == root.as_str() {
                            *addressed = recipient;
                        }
                    } else {
                        targets.push((recipient, review));
                    }
                }
            }
        }
        let resync = |review: &crate::escalation_review::ReviewRunContext| {
            let lineage = reviews
                .values()
                .filter(|candidate| {
                    std::sync::Arc::ptr_eq(&candidate.user_requests, &review.user_requests)
                })
                .flat_map(|candidate| candidate.lineage_run_ids.iter().cloned())
                .collect::<Vec<_>>();
            crate::run_store::resync_review_context(store, review, &lineage)
                .map_err(|error| error.to_string())
        };
        // Re-read under the fence: a concurrent identical host answer must not be
        // reflected twice. The writer's checked UPDATEs fence conflicting answers,
        // atomically with the evidence. The synced/resync protocol below repairs live
        // recipients after a failed post-commit reflection; an unsynced context cannot
        // approve.
        let members = store
            .user_question_group(group_id)
            .map_err(|error| error.to_string())?
            .ok_or("question group disappeared")?;
        let answered = members
            .iter()
            .filter(|question| question.answer.is_some())
            .count();
        let repeated = |this: &Self, questions: Vec<UserQuestion>| {
            let mut delivery_error = recipient_roots.as_ref().err().cloned();
            let mut repaired = false;
            for (_, review) in &targets {
                if !review.stamp().synced {
                    match resync(review) {
                        Ok(()) => repaired = true,
                        Err(error) => delivery_error = Some(error),
                    }
                }
            }
            // A failed post-commit reflection may not have published the answers.
            for question in &questions {
                this.cache_wait_question(question);
            }
            if repaired {
                for question in &questions {
                    this.shared
                        .bus
                        .emit(Event::new(ToolEvent::UserQuestionUpdated {
                            question: question.clone(),
                        }));
                }
                this.shared
                    .question_version
                    .send_modify(|version| *version = version.wrapping_add(1));
            }
            GroupAnswerOutcome::Repeated {
                questions,
                delivery_error,
            }
        };
        let map_storage = |error: StorageError| match error {
            StorageError::QuestionAlreadyAnswered => AnswerQuestionError::AlreadyAnswered,
            StorageError::QuestionCancelled => AnswerQuestionError::Cancelled,
            StorageError::StaleRevision { .. } => AnswerQuestionError::Stale(error),
            other => AnswerQuestionError::Storage(other),
        };
        if answered == members.len() {
            // Even an identical retry must not bypass the canonical responder check
            // after a different responder answered. No evidence is written here.
            return match store
                .handle
                .answer_user_question_group(group_id, items, &origin, &[])
                .map_err(map_storage)?
            {
                storage::GroupAnswered::Repeated(questions) => Ok(repeated(self, questions)),
                storage::GroupAnswered::Saved(_) => {
                    Err("a fully answered group stored an answer".into())
                }
            };
        }
        let by_id = items
            .iter()
            .map(|item| (item.question_id.as_str(), item.answer.as_str()))
            .collect::<std::collections::HashMap<_, _>>();
        let mut evidence = Vec::new();
        let recipient_roots = recipient_roots.as_ref().map_err(Clone::clone)?;
        if !recipient_roots.is_empty() {
            for question in &members {
                let Some(answer) = by_id.get(question.id.as_str()) else {
                    // Storage names the exact mismatch; nothing is written for it.
                    continue;
                };
                for (recipient, root) in recipient_roots {
                    let mut row =
                        crate::run_store::evidence_row(root, recipient, "user_answer", answer);
                    row.id =
                        crate::run_store::answer_evidence_id(root, recipient, answer, &question.id);
                    row.in_reply_to_question_id = Some(question.id.clone());
                    row.in_reply_to_title = Some(question.prompt_text());
                    evidence.push(row);
                }
            }
        }
        let saved = match store
            .handle
            .answer_user_question_group(group_id, items, &origin, &evidence)
            .map_err(map_storage)?
        {
            storage::GroupAnswered::Saved(questions) => questions,
            storage::GroupAnswered::Repeated(questions) => {
                return Ok(repeated(self, questions));
            }
        };
        self.observe_questions(saved.iter().map(|question| question.id.clone()));
        let mut delivery_error = None;
        for (recipient, review) in &targets {
            if review.user_requests.is_poisoned() {
                review.mark_unsynced();
                delivery_error = Some("review context lock is poisoned".to_string());
            } else if !review.stamp().synced {
                if let Err(error) = resync(review) {
                    review.mark_unsynced();
                    delivery_error = Some(error);
                }
            } else {
                for question in &saved {
                    if let Some(answer) = by_id.get(question.id.as_str()) {
                        review.add_user_answer(recipient, question, answer);
                    }
                }
            }
        }
        drop(reviews);
        // The answers are committed. A read after that which fails is not a failed answer:
        // the members the writer returned are what was stored, and the failure is reported
        // as the delivery's, so nobody is asked to type the answers again.
        let questions = match store.user_question_group(group_id) {
            Ok(Some(questions)) => questions,
            Ok(None) => {
                delivery_error.get_or_insert("the answered group could not be read back".into());
                saved.clone()
            }
            Err(error) => {
                delivery_error.get_or_insert(error.to_string());
                saved.clone()
            }
        };
        for question in &questions {
            self.cache_wait_question(question);
        }
        let route = if trusted_user {
            match store.handle.lane_question_routing(questions[0].id.clone()) {
                Ok(route) => route,
                Err(error) => {
                    delivery_error.get_or_insert(error.to_string());
                    None
                }
            }
        } else {
            None
        };
        if let Some(route) = route {
            routing::LaneQuestionBindingSource::schedule_lane_question_delivery(
                self,
                &route.requester.thread_id,
            );
            // Only delivery is scheduled here; the lead's reference notice was stored
            // with the answer. A read failure must not fail the committed answer: the
            // durable outbox is rescanned on resume.
            if let Some(lead) = store
                .handle
                .lane(&route.lane_id)
                .ok()
                .flatten()
                .filter(|lane| lane.policy.is_managed())
                .and_then(|lane| lane.lead_thread_id)
            {
                routing::LaneQuestionBindingSource::schedule_lane_question_delivery(self, &lead);
            }
        }
        for question in &questions {
            self.shared
                .bus
                .emit(Event::new(ToolEvent::UserQuestionUpdated {
                    question: question.clone(),
                }));
        }
        self.shared
            .question_version
            .send_modify(|version| *version = version.wrapping_add(1));
        Ok(GroupAnswerOutcome::Recorded {
            questions,
            delivery_error,
        })
    }

    /// True if the original requester or an explicitly linked continuation is live.
    pub fn has_active_question_recipient(&self, id: &str) -> Result<bool, String> {
        let store = self
            .shared
            .run_store
            .get()
            .ok_or("question storage is not configured")?;
        for run in store
            .user_question_recipients(id)
            .map_err(|e| e.to_string())?
        {
            if self.is_live_question_recipient(crate::meta::parse_run_id(&run)?) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn has_pending_question_with_live_recipient(&self) -> Result<bool, StorageError> {
        let Some(store) = self.shared.run_store.get() else {
            return Ok(false);
        };
        let candidates = store.with_database(|db| {
            Ok(db
                .pending_user_questions()?
                .into_iter()
                .flat_map(|question| {
                    std::iter::once(question.run_id).chain(question.recipient_run_ids)
                })
                .collect::<std::collections::BTreeSet<_>>())
        })?;
        Ok(candidates.iter().any(|run| {
            crate::meta::parse_run_id(run).is_ok_and(|run| self.is_live_question_recipient(run))
        }))
    }

    fn is_live_question_recipient(&self, run: RunId) -> bool {
        self.entry(run).is_ok_and(|entry| {
            matches!(
                *entry.phase_rx.borrow(),
                AgentRunPhase::Pending | AgentRunPhase::Running | AgentRunPhase::Waiting
            )
        }) || self
            .admission_snapshot(run)
            .is_some_and(|admission| admission.result.is_none())
    }

    pub(crate) fn inherit_user_questions(
        &self,
        source: RunId,
        target: RunId,
        messages: &[providers::Message],
    ) -> Result<(), String> {
        let _retention_admission = self.retention_run_admission(target);
        let Some(store) = self.shared.run_store.get() else {
            return Ok(());
        };
        let questions = self.filter_handoff_questions(
            source,
            store.user_questions(source).map_err(|e| e.to_string())?,
        )?;
        // Pending and cancelled questions are carried as they are; an answer already in
        // the history is not handed on again. A group is inherited whole or not at all,
        // so the target never holds part of one.
        let carried_groups = questions
            .iter()
            .filter(|question| {
                question.answer.is_none() || !Self::answer_is_in_history(messages, question)
            })
            .map(|question| question.group_id.as_str())
            .collect::<std::collections::HashSet<_>>();
        let ids = questions
            .iter()
            .filter(|question| carried_groups.contains(question.group_id.as_str()))
            .map(|question| question.id.clone())
            .collect::<Vec<_>>();
        if ids.is_empty() {
            return Ok(());
        }
        store
            .handle
            .bind_user_questions(&source.to_string(), &target.to_string(), &ids)
            .map_err(|e| e.to_string())
    }

    pub(crate) fn answer_is_in_history(
        messages: &[providers::Message],
        question: &UserQuestion,
    ) -> bool {
        let Some(text) = question.answer_message() else {
            return false;
        };
        messages.iter().any(|message| message.role == providers::Role::User && message.content.iter().any(|block| matches!(block, providers::ContentBlock::Text {text:existing} if existing == &text)))
    }

    /// Blocking child questions that require this parent to make a decision.
    pub(crate) fn pending_direct_child_questions(
        &self,
        parent: RunId,
    ) -> Result<Vec<RunId>, String> {
        let children = {
            let runs = super::lock_runs(&self.shared.runs);
            runs.iter()
                .filter_map(|(id, entry)| {
                    (entry.parent == Some(parent)
                        && !matches!(
                            *entry.phase_rx.borrow(),
                            AgentRunPhase::Done | AgentRunPhase::Error
                        ))
                    .then_some(*id)
                })
                .collect::<Vec<_>>()
        };
        let mut pending = Vec::new();
        for child in children {
            if self
                .user_answers(child)?
                .iter()
                .any(|question| question.blocking && question.is_pending())
            {
                pending.push(child);
            }
        }
        pending.sort();
        Ok(pending)
    }

    /// Models can inspect their own questions and explicitly inherited questions.
    pub fn user_answers(&self, run: RunId) -> Result<Vec<UserQuestion>, String> {
        self.entry(run).map_err(|e| e.to_string())?;
        let questions = match self.shared.run_store.get() {
            Some(store) => self.filter_handoff_questions(
                run,
                store.user_questions(run).map_err(|e| e.to_string())?,
            ),
            None => Ok(Vec::new()),
        }?;
        self.shared
            .question_delivery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .wait_questions
            .insert(run, questions.clone());
        Ok(questions)
    }
    /// Whether the saved history of a restored run leaves a blocking question open, or cannot
    /// prove that it does not: an unreadable row or an incomplete group counts as open. Unlike
    /// [`Self::user_answers`], which hides those, it changes no cache and no delivery.
    pub(crate) fn restored_questions_open(
        &self,
        run: RunId,
        history: &[providers::Message],
    ) -> bool {
        let Some(store) = self.shared.run_store.get() else {
            return false;
        };
        let read = store
            .with_database(|db| db.user_questions_with_order_for_run_lenient(&run.to_string()));
        let Ok(read) = read else {
            return true;
        };
        if read.skipped > 0 {
            return true;
        }
        let questions: Vec<_> = read
            .value
            .into_iter()
            .map(|(_, question)| question)
            .collect();
        let stored = questions.len();
        let mut whole = crate::run_store::whole_groups_only(questions);
        if whole.len() != stored {
            return true;
        }
        whole.retain(|question| question.blocking);
        let Ok(visible) = self.filter_handoff_questions(run, whole) else {
            return true;
        };
        visible.iter().any(|question| {
            question.is_pending()
                || (question.answer.is_some() && !Self::answer_is_in_history(history, question))
        })
    }
    pub(crate) fn has_pending_user_questions(&self, run: RunId) -> bool {
        self.user_answers(run)
            .is_ok_and(|questions| questions.iter().any(|q| q.blocking && q.is_pending()))
    }
    pub(crate) fn has_unanswered_questions(&self, run: RunId) -> bool {
        self.user_answers(run)
            .is_ok_and(|questions| questions.iter().any(UserQuestion::is_pending))
    }
}

/// Resolve only explicit edges, rejecting an absent legacy lineage rather than
/// treating the question's cached root as authority.
fn answer_evidence_root(
    store: &crate::RunStore,
    recipient: &str,
    registered: bool,
) -> Result<String, String> {
    let mut lineage = store
        .review_lineage_ancestors(recipient)
        .map_err(|error| error.to_string())?;
    if !registered
        && lineage.is_empty()
        && store
            .review_evidence_for_lineage(&[recipient.to_string()])
            .map_err(|error| error.to_string())?
            .is_empty()
        && store
            .restore_record(crate::meta::parse_run_id(recipient)?)
            .map_err(|error| error.to_string())?
            .is_none()
    {
        return Err("review lineage is unavailable for question recipient".into());
    }
    lineage.push(recipient.to_string());
    let mut roots = Vec::new();
    for run in lineage {
        if store
            .review_lineage_edges(&run)
            .map_err(|error| error.to_string())?
            .is_empty()
        {
            roots.push(run);
        }
    }
    if roots.len() != 1 {
        return Err("review lineage has no unique root".into());
    }
    Ok(roots.remove(0))
}
