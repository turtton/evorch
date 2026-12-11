//! A run's first choice of provider member and the slot taken with it.
use super::*;
use crate::RuntimeError;

impl LoopState {
    /// Lets the model choose the member of this new run's first request while providers have
    /// request limits, before anything that depends on the member (tool descriptions, family,
    /// the initial System prompt) is built. Returns whether the model chose, which pins the
    /// run to the chosen member; the slot taken with the choice is kept for the first request.
    pub(super) async fn select_initial_provider(&mut self) -> Result<bool, RuntimeError> {
        let model = Arc::clone(&self.shared.startup_model);
        let role = self.task.role;
        let category = self.task.config.category.clone();
        // Whether the run offers tools decides which members are eligible. The real catalog is
        // built after the member is known (its family shapes the descriptions), but whether it
        // is empty does not depend on the family.
        let run_js_settings = self
            .runtime()
            .map(|runtime| runtime.run_js_settings())
            .unwrap_or_default();
        let provisional = tool_catalog::compose(
            standard_tool_specs(&self.shared.executor),
            &self.policy,
            tool_catalog::CatalogOptions {
                descriptions: None,
                skills: self.skills().is_some(),
                child: self.task.parent.is_some(),
                web: self.runtime().is_some_and(|r| r.web_tools_enabled()),
                artifacts: self.runtime().is_some_and(|r| r.artifact_pages().is_some()),
                run_js: self
                    .runtime()
                    .is_some_and(|r| r.run_js_offered_to(role, category.as_deref())),
                run_js_settings: &run_js_settings,
                family: classify(&model.selected_model(role, category.as_deref())),
                candidate_send: tool_catalog::candidate_send_class(
                    role,
                    self.task.parent.is_none(),
                    Some(self.run_config()),
                ),
            },
        );
        let invocation = AgentInvocationContext {
            run_id: self.task.run_id.to_string(),
            category,
            ..Default::default()
        };
        let selection = model
            .select_initial_provider(&invocation, role, !provisional.is_empty())
            .await?;
        Ok(selection.is_some_and(|selection| {
            self.initial_provider_reservation = selection.reservation;
            true
        }))
    }

    /// Gives the slot taken at the first choice back. Called before anything that needs a
    /// request of its own (a compaction, a model-switch preparation) or waits for something
    /// else (a park, input), so the run never holds a slot while waiting on another.
    pub(crate) fn release_initial_provider_reservation(&mut self) {
        self.initial_provider_reservation = None;
    }
}
