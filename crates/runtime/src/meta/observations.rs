//! Receipts travel with the exact tool result and are committed only after it
//! enters the caller's context. Peeking, serialization and cancellation are not
//! observations; in particular a phase-only result must not carry output receipts.
use crate::{
    agent_loop::LoopState,
    mailbox::{CompletionNotice, QueuedMessage},
};
use std::sync::Arc;

/// Lifecycle progress uses the same generation identity on either presentation path.
#[derive(Clone)]
pub(crate) struct ChildProgress {
    pub(crate) run_id: String,
    key: String,
}
impl ChildProgress {
    pub(crate) fn new(run_id: &str, generation: Option<u64>) -> Self {
        Self {
            run_id: run_id.into(),
            key: generation.map_or_else(|| run_id.to_owned(), |g| format!("{run_id}:turn-{g}")),
        }
    }
    pub(crate) fn identity(&self) -> String {
        format!("completed:{}", self.key)
    }

    pub(crate) fn presented(&self, budget: &mut crate::budget_tracker::BudgetCounters) {
        budget.mark_child_completed(&self.key);
        budget.observe_wait_event(&self.identity());
    }
}

#[derive(Default)]
pub(crate) struct Observations {
    pub(crate) foreground: Option<crate::runtime::ForegroundCompletion>,
    pub(crate) completions: Vec<Arc<CompletionNotice>>,
    pub(crate) child_progress: Vec<ChildProgress>,
    pub(crate) questions: Vec<String>,
    pub(crate) messages: Vec<QueuedMessage>,
    pub(crate) shell: Vec<tools::ShellJobIdentity>,
    pub(crate) events: Vec<String>,
    pub(crate) evaluations: Vec<String>,
    pub(crate) lane_reports: Vec<String>,
}
impl Observations {
    pub(crate) fn present_result(
        mut self,
        state: &mut LoopState,
        id: String,
        result: tools::ToolResult,
    ) {
        let result = result.prepare_for_agent();
        let unpresented = result.is_error || result.agent_body_bounded();
        let lanes = std::mem::take(&mut self.lane_reports);
        state.context.push_tool_result(id, result);
        if unpresented {
            return;
        }
        if !lanes.is_empty()
            && let Some(body) = state.context.messages.last().and_then(|message| {
                crate::budget_tracker::presentation_texts(std::slice::from_ref(message)).next()
            })
        {
            state
                .budget
                .queue_lane_presentation(body, lanes, Vec::new());
        }
        self.presented(state);
    }

    pub(crate) fn presented(self, state: &mut LoopState) {
        let Some(runtime) = state.runtime() else {
            return;
        };
        state
            .reported_questions
            .extend(self.questions.iter().cloned());
        runtime.observe_questions(self.questions);
        for notice in self.completions {
            runtime.observe_completion(&notice);
        }
        let ids = self
            .messages
            .iter()
            .map(|m| m.message.message_id.as_str())
            .collect::<std::collections::HashSet<_>>();
        if let Ok(mailbox) = runtime.run_mailbox(state.caller_run_id()) {
            mailbox.consume_ids(&ids);
        }
        for queued in self.messages {
            state.wake.note_message(&queued);
            state.observe_parent_input(&queued.message.sender_run_id);
            runtime.observe_queued_message(&queued);
        }
        if !self.shell.is_empty() {
            state.shell_result_batch_open = state.has_open_tool_batch();
        }
        for identity in self.shell {
            if state.presented_shell_results.insert(identity.id().into()) {
                state
                    .pending_shell_acks
                    .insert(identity.id().into(), identity);
            }
        }
        // Keep identity evidence on failure: retry ACK, never re-present the text.
        let _ = state.acknowledge_restart_shell_results();
        for progress in self.child_progress {
            progress.presented(&mut state.budget);
        }
        for event in self.events {
            state.budget.observe_wait_event(&event);
        }
        if !self.evaluations.is_empty() {
            runtime
                .shared
                .evaluation_waits
                .presented(state.caller_run_id(), &self.evaluations);
        }
        drop(self.foreground);
    }
}
