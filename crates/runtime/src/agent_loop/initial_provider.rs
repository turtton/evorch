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
                // Only whether the catalog is empty is read here.
                image_targets: Default::default(),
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

    /// Whether this run has not sent its first request, in this incarnation or before a
    /// restart. Only what a restart keeps decides it, so the answer is the same on both sides:
    /// the context holds no response (a run forked from another conversation inherits one, so
    /// it is never held), no compaction, and no provider input was recorded.
    pub(super) fn first_request_unsent(&self) -> bool {
        !self.provider_request_started
            && self.context.checkpoints().is_empty()
            && !self
                .context
                .messages
                .iter()
                .any(|message| message.role == providers::Role::Assistant)
    }

    /// The invocation the first request is judged on: the run's own, with its selection now.
    fn first_request_invocation(&self) -> AgentInvocationContext {
        AgentInvocationContext {
            run_id: self.task.run_id.to_string(),
            category: self.task.config.category.clone(),
            review_basis: self.task.config.review_basis.clone(),
            model_preference: self.channels.model_preference_rx.borrow().clone(),
            ..Default::default()
        }
    }

    /// Holds a run that has not sent its first request while the member it is pinned to is
    /// stopped by its quota rule, until the stop lifts. It runs at the top of an iteration,
    /// before anything is prepared, compacted or counted (a goal's request count included), so
    /// that nothing is spent or sent while the run waits, and what follows is built on the
    /// configuration in force when the wait ends. The wait is a safe point of its own: a
    /// restart or a clean stop can park it and acknowledge. It is not part of a provider
    /// request, and the time it takes is not counted against `max_elapsed`. Returns false when
    /// the run ended or must not go on.
    pub(super) async fn hold_first_request_for_quota(&mut self) -> bool {
        if !self.first_request_unsent() {
            return true;
        }
        // Followed before the first safe point and the first check: nothing in between is missed.
        let mut quiesce = self
            .runtime()
            .map(|runtime| runtime.shared.quiesce.subscribe());
        let mut registration = None;
        let mut generation: Option<Arc<dyn AgentModel>> = None;
        let proceed = loop {
            if !self
                .quiesce_safe_point(crate::checkpoint::CheckpointBoundary::BeforeModelRequest)
                .await
            {
                break false;
            }
            if registration.is_some() {
                generation = self.current_generation();
            }
            let model = generation
                .clone()
                .unwrap_or_else(|| Arc::clone(&self.shared.model));
            let invocation = self.first_request_invocation();
            let Some(mut hold) = model.initial_quota_hold(&invocation, self.task.role) else {
                if registration.is_some()
                    && let Some(error) = model.initial_pin_refusal(&invocation, self.task.role)
                {
                    self.finish_error(error.to_string());
                    break false;
                }
                break true;
            };
            if registration.is_none() {
                registration =
                    Some(hold.register(&invocation.run_id, Arc::clone(&self.shared.bus)));
                self.budget.pause();
            }
            self.release_initial_provider_reservation();
            tokio::select! {
                biased;
                changed = self.channels.cancel_rx.changed() => {
                    if changed.is_err() {
                        break false;
                    }
                    if let Some(kind) = self.interrupted() {
                        self.finish_interrupted(kind);
                        break false;
                    }
                }
                () = crate::AgentRuntime::wait_clean_stop_retirement(self.shared.runtime.clone()) => {
                    self.clean_retired = true;
                    break false;
                }
                changed = async {
                    match quiesce.as_mut() {
                        Some(quiesce) => quiesce.changed().await.is_ok(),
                        None => std::future::pending().await,
                    }
                } => {
                    if !changed {
                        break false;
                    }
                }
                () = hold.changed() => {}
            }
        };
        if registration.take().is_some() {
            self.budget.resume();
            if proceed && let Some(generation) = generation {
                self.shared.model = generation;
            }
        }
        proceed
    }

    /// The generation of the model in force now, as one fixed model, for a restored run that
    /// waits. A restored run holds the model of its activation, and this one has sent nothing,
    /// so a reload since then is a new configuration for it: what waits for the stop is judged
    /// on this generation, and when the wait ends the run keeps it, so its preparation, its
    /// first request and every turn after it see the one configuration. The live model is not
    /// kept: it would change the settings of a conversation that has already sent. The stop
    /// itself is read from the shared registry, which is not fixed. A run that is not restored
    /// asks the live model for every invocation, as it always did.
    fn current_generation(&self) -> Option<Arc<dyn AgentModel>> {
        if !self.resumed {
            return None;
        }
        let live = self.runtime()?.shared.model_for(&self.task.config);
        Some(live.invocation_snapshot().unwrap_or(live))
    }

    /// The error a first request ends with when its member is stopped by its quota rule again
    /// just before it is sent: the wait ended, and something in the preparation since stopped the
    /// member. It is decided without waiting, so nothing prepared is counted twice or held while
    /// the run waits. `None` when the request may go.
    pub(super) fn first_request_quota_refusal(
        &self,
        model: &dyn AgentModel,
        invocation: &AgentInvocationContext,
    ) -> Option<RuntimeError> {
        if !self.first_request_unsent() {
            return None;
        }
        model.initial_quota_refusal(invocation, self.task.role)
    }
}
