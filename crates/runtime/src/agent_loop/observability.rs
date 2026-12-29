use super::LoopState;
use crate::end_cause::EndCause;
use event_bus::{ContextComposition, Event, LifecycleEvent, RunActivity};
use providers::{ContentBlock, Message};

use crate::compaction::estimator::{
    EstimateBasis, estimate_request_with_basis, estimate_tool_tokens,
};

fn tokens(value: &impl serde::Serialize) -> u64 {
    serde_json::to_vec(value).map_or(u64::MAX, |bytes| (bytes.len() as u64).div_ceil(4))
}

impl LoopState {
    /// One effective window for automatic compaction, preflight and telemetry.
    pub(crate) fn resolved_context_window(&self) -> (u64, event_bus::WindowSource) {
        let selected_model = crate::compaction::selected_model(self);
        crate::compaction::policy::resolve_window(
            &self.shared.compaction,
            &selected_model,
            self.shared.model.catalog_context_window(&selected_model),
        )
    }

    pub(crate) fn estimated_context_tokens(&self, messages: &[Message]) -> u64 {
        self.estimated_context(messages).0
    }

    /// The next request's context size and whether it rests on a fresh provider
    /// measurement or on the serialized byte estimate.
    pub(crate) fn estimated_context(&self, messages: &[Message]) -> (u64, EstimateBasis) {
        estimate_request_with_basis(
            messages,
            &self.tool_specs,
            self.last_usage.as_ref(),
            self.compaction.last_usage_estimated_tokens,
        )
    }

    pub(crate) fn estimated_tool_tokens(&self) -> u64 {
        estimate_tool_tokens(&self.tool_specs)
    }

    pub(crate) fn compaction_activity(&self, operation_id: String) {
        self.note_activity(RunActivity::Compaction);
        self.shared
            .bus
            .emit(Event::new(LifecycleEvent::RunProgress {
                run_id: self.task.run_id.to_string(),
                activity: RunActivity::Compaction,
                compaction_operation_id: Some(operation_id),
                context: None,
            }));
    }

    pub(crate) fn activity(&self, activity: RunActivity) {
        self.note_activity(activity);
        self.shared
            .bus
            .emit(Event::new(LifecycleEvent::RunProgress {
                compaction_operation_id: None,
                run_id: self.task.run_id.to_string(),
                activity,
                context: None,
            }));
    }

    pub(crate) fn current_activity(&self) -> RunActivity {
        *self
            .current_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn note_activity(&self, activity: RunActivity) {
        *self
            .current_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = activity;
        if let Some(runtime) = self.runtime() {
            let saved = runtime.shared.quiesce.update_typed(
                self.task.run_id,
                &self.task.publication.incarnation(),
                runtime.shared.run_store.get(),
                |intent| {
                    intent.wait = crate::quiesce::ResumeWait::Activity { activity };
                },
            );
            if let Err(error) = saved {
                // This loop must not dispatch after an unacknowledged update;
                // a different run's sticky storage-health failure is unrelated.
                // The first error is the one reported.
                let _ = self
                    .intent_activity_failed
                    .set(EndCause::from_admission(&error));
            }
        }
    }

    pub(super) fn publish_context(
        &self,
        messages: &[Message],
        projected_tokens: u64,
        window_tokens: u64,
    ) {
        let mut context = ContextComposition {
            tool_definitions: self.estimated_tool_tokens(),
            projected_tokens,
            window_tokens,
            ..Default::default()
        };
        for message in messages {
            if message.role == providers::Role::System {
                context.instructions = context.instructions.saturating_add(tokens(message));
            } else {
                let outputs = message
                    .content
                    .iter()
                    .filter(|b| matches!(b, ContentBlock::ToolResult { .. }))
                    .fold(0_u64, |sum, b| sum.saturating_add(tokens(b)));
                context.tool_outputs = context.tool_outputs.saturating_add(outputs);
                context.conversation = context
                    .conversation
                    .saturating_add(tokens(message).saturating_sub(outputs));
            }
        }
        self.observe_context_usage(projected_tokens, window_tokens);
        self.note_activity(RunActivity::Model);
        self.shared
            .bus
            .emit(Event::new(LifecycleEvent::RunProgress {
                compaction_operation_id: None,
                run_id: self.task.run_id.to_string(),
                activity: RunActivity::Model,
                context: Some(context),
            }));
    }

    pub(super) fn observe_context_usage(&self, used_tokens: u64, window_tokens: u64) {
        self.task
            .publication
            .set_context_usage(crate::RunContextUsage {
                used_tokens,
                window_tokens,
            });
    }
}
