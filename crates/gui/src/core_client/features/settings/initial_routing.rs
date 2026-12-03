//! The Settings-only review flow. Commands never wait for a human response.
use super::*;
use workbench_protocol::namespaces::settings::{
    InitialRoutingPreview, InitialRoutingStatus, PrepareInitialRouting, ResolveInitialRouting,
};

#[derive(Default)]
pub(super) enum InitialRouting {
    #[default]
    Idle,
    Offered {
        save: OperationId,
        provider: String,
        revision: SettingsRevision,
    },
    Preparing {
        id: OperationId,
        provider: String,
        revision: SettingsRevision,
    },
    Review(InitialRoutingPreview),
    Resolving {
        id: OperationId,
        preview: InitialRoutingPreview,
    },
    Written {
        revision: SettingsRevision,
        restart: bool,
        failure: Option<String>,
    },
    Closed(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Prepare,
    Approve,
    Decline,
    Dismiss,
    RetryReload,
    Restart,
    TryOrdinary,
    ReviewRoles,
}

impl SettingsFeature {
    pub(super) fn initial_offer(
        &mut self,
        save: OperationId,
        provider: String,
        revision: SettingsRevision,
    ) {
        self.initial_routing = InitialRouting::Offered {
            save,
            provider,
            revision,
        };
    }

    pub(super) fn current_routing_snapshot(
        &self,
        revision: &SettingsRevision,
        provider: Option<&str>,
    ) -> bool {
        !self.stale
            && !self.snapshot_in_flight
            && self.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot.revision == *revision
                    && snapshot.applied_revision.as_ref() == Some(revision)
                    && snapshot.problem.is_none()
                    && snapshot.apply_failure.is_none()
                    && provider.is_none_or(|name| snapshot.providers.iter().any(|p| p.name == name))
            })
    }

    fn offer_ready(&self) -> bool {
        let InitialRouting::Offered {
            save,
            provider,
            revision,
        } = &self.initial_routing
        else {
            return false;
        };
        self.operations
            .get(save)
            .is_some_and(|op| op.operation.state == OperationState::Ready)
            && self.selected.as_ref() == Some(provider)
            && self.saved_write.is_none()
            && self.login_after_save.is_none()
            && !self.modal_dirty()
            && self.current_routing_snapshot(revision, Some(provider))
    }

    fn preview_current(&self, preview: &InitialRoutingPreview) -> bool {
        self.selected.as_ref() == Some(&preview.provider)
            && self.current_routing_snapshot(&preview.revision, Some(&preview.provider))
    }

    pub(super) fn initial_operation_ended(
        &mut self,
        id: &OperationId,
        state: OperationState,
        revision: Option<SettingsRevision>,
        message: Option<&str>,
    ) {
        if !state.is_final() {
            return;
        }
        match &self.initial_routing {
            InitialRouting::Preparing { id: prepare_id, .. } if prepare_id == id => {
                if state == OperationState::Ready {
                    self.read_initial_routing = Some(id.clone());
                } else {
                    self.close_initial_operation(
                        id,
                        operation_failure(&state, message).unwrap_or_default(),
                    );
                }
            }
            InitialRouting::Resolving {
                id: resolve_id,
                preview,
            } if resolve_id == id => {
                self.initial_routing = if let Some(revision) = revision {
                    InitialRouting::Written {
                        revision,
                        restart: preview.started_without_providers,
                        failure: operation_failure(&state, message),
                    }
                } else if state == OperationState::Ready {
                    InitialRouting::Idle
                } else {
                    InitialRouting::Closed(operation_failure(&state, message).unwrap_or_default())
                };
                self.stale = true;
            }
            _ => {}
        }
    }

    pub(super) fn close_initial_operation(&mut self, id: &OperationId, reason: String) {
        if matches!(&self.initial_routing, InitialRouting::Preparing { id: active, .. } | InitialRouting::Resolving { id: active, .. } if active == id)
        {
            self.initial_routing = InitialRouting::Closed(reason);
        }
    }

    pub(super) fn initial_preview_arrived(
        &mut self,
        asked: &OperationId,
        result: Result<InitialRoutingPreview, String>,
    ) {
        let InitialRouting::Preparing {
            id,
            provider,
            revision,
        } = &self.initial_routing
        else {
            return;
        };
        if asked != id {
            return;
        }
        self.initial_routing = match result {
            Ok(view)
                if view.prepare_id == *id
                    && view.provider == *provider
                    && view.revision == *revision =>
            {
                InitialRouting::Review(view)
            }
            Ok(_) => {
                InitialRouting::Closed("The preview no longer matches this provider save.".into())
            }
            Err(reason) => InitialRouting::Closed(reason),
        };
    }

    pub(super) fn apply_initial_action(&mut self, ctx: &mut FeatureContext<'_>, action: Action) {
        if self.modal_tab() != Some(SettingsTab::Providers) || !ctx.connected() || self.running() {
            return;
        }
        match action {
            Action::Prepare if self.offer_ready() => {
                let InitialRouting::Offered {
                    provider, revision, ..
                } = &self.initial_routing
                else {
                    return;
                };
                let id = new_operation();
                let command = PrepareInitialRouting {
                    operation_id: id.clone(),
                    expected_revision: revision.clone(),
                    provider: provider.clone(),
                };
                self.initial_routing = InitialRouting::Preparing {
                    id,
                    provider: provider.clone(),
                    revision: revision.clone(),
                };
                self.send(ctx, SettingsCommand::PrepareInitialRouting(command));
            }
            Action::Approve | Action::Decline => {
                if self
                    .setup
                    .reviewing
                    .as_ref()
                    .is_some_and(|thread| ctx.selection().thread.as_ref() != Some(thread))
                {
                    return;
                }
                let InitialRouting::Review(preview) = &self.initial_routing else {
                    return;
                };
                let approved = action == Action::Approve;
                if approved && (!preview.can_approve() || !self.preview_current(preview)) {
                    return;
                }
                let id = new_operation();
                let command = ResolveInitialRouting {
                    operation_id: id.clone(),
                    prepare_id: preview.prepare_id.clone(),
                    approved,
                };
                self.initial_routing = InitialRouting::Resolving {
                    id,
                    preview: preview.clone(),
                };
                self.send(ctx, SettingsCommand::ResolveInitialRouting(command));
            }
            Action::TryOrdinary => {
                self.close_modal();
                if let Some(project) = self.setup.ordinary_project.clone() {
                    ctx.navigate(super::super::Navigation::NewConversation(project));
                } else {
                    ctx.settings(SettingsIntent::ChooseNormalProject);
                }
            }
            Action::ReviewRoles => self.open_modal(SettingsTab::AgentRoles),
            Action::Dismiss => self.initial_routing = InitialRouting::Idle,
            Action::RetryReload if self.initial_retry_available() => self.reload_models(ctx),
            Action::Restart
                if ctx.has(Capability::SafeRestart) && self.initial_restart_available() =>
            {
                self.close_modal();
                ctx.settings(SettingsIntent::RestartCore);
            }
            _ => {}
        }
    }

    fn initial_restart_available(&self) -> bool {
        matches!(&self.initial_routing, InitialRouting::Written { revision, restart: true, .. } if self.current_routing_snapshot(revision, None))
            || matches!(&self.initial_routing, InitialRouting::Review(preview) if preview.started_without_providers
                && preview.problems.is_empty()
                && preview.rows.iter().all(|row| row.status == InitialRoutingStatus::Keep)
                && self.current_routing_snapshot(&preview.revision, None))
    }

    fn initial_retry_available(&self) -> bool {
        matches!(&self.initial_routing, InitialRouting::Written { revision, failure: Some(_), .. }
             if !self.stale && !self.snapshot_in_flight && self.snapshot.as_ref().is_some_and(|snapshot| snapshot.revision == *revision && snapshot.problem.is_none() && snapshot.applied_revision.is_none()))
    }

    pub(super) fn showing_initial_review(&self) -> bool {
        !matches!(
            self.initial_routing,
            InitialRouting::Idle | InitialRouting::Offered { .. }
        )
    }

    pub(super) fn initial_offer_ui(&self, ui: &mut egui::Ui, enabled: bool) -> Option<Action> {
        if !self.offer_ready() {
            return None;
        }
        ui.horizontal(|ui| {
            if ui
                .add_enabled(enabled, egui::Button::new("Review initial routing"))
                .clicked()
            {
                Some(Action::Prepare)
            } else if ui.button("Later").clicked() {
                Some(Action::Dismiss)
            } else {
                None
            }
        })
        .inner
    }

    pub(super) fn initial_review_body(&self, ui: &mut egui::Ui, height: f32, connected: bool) {
        egui::ScrollArea::vertical()
            .id_salt("initial-routing-review")
            .max_height(height)
            .show(ui, |ui| match &self.initial_routing {
                InitialRouting::Preparing { .. } => {
                    ui.label("Preparing initial routing…");
                }
                InitialRouting::Resolving { .. } => {
                    ui.label("Resolving initial routing review…");
                }
                InitialRouting::Review(preview) => self.show_preview(ui, preview),
                InitialRouting::Written {
                    revision,
                    restart,
                    failure,
                } => {
                    self.show_written(ui, revision, *restart, failure.as_deref(), connected);
                }
                InitialRouting::Closed(reason) => {
                    ui.colored_label(palette().WARNING_FG, reason);
                }
                _ => {}
            });
    }

    fn show_preview(&self, ui: &mut egui::Ui, preview: &InitialRoutingPreview) {
        ui.heading("Review initial routing");
        ui.label(format!("Write to: {}", preview.destination));
        ui.label(format!(
            "Provider: {} · Default model: {}",
            preview.provider, preview.default_model
        ));
        ui.label(concat!(
            "Only missing routes in the default role profile can be added. ",
            "Named profiles and opposing review models are not changed."
        ));
        if !self.preview_current(preview) {
            ui.label("The preview does not match the current applied settings.");
        } else if preview.problems.is_empty()
            && preview
                .rows
                .iter()
                .all(|row| row.status == InitialRoutingStatus::Keep)
        {
            ui.label("All default roles already have routing. Nothing needs to be saved.");
        }
        for problem in &preview.problems {
            ui.colored_label(palette().WARNING_FG, problem);
        }
        for (status, label) in [
            (InitialRoutingStatus::Add, "Routes to add"),
            (InitialRoutingStatus::Keep, "Existing assignments"),
            (
                InitialRoutingStatus::Conflict,
                "Conflicts requiring manual changes",
            ),
        ] {
            let mut rows = preview
                .rows
                .iter()
                .filter(|row| row.status == status)
                .peekable();
            if rows.peek().is_none() {
                continue;
            }
            ui.separator();
            ui.strong(label);
            for row in rows {
                ui.label(format!("{}: {} → {}", row.role, row.before, row.after));
                ui.label(&row.reason);
            }
        }
    }

    fn show_written(
        &self,
        ui: &mut egui::Ui,
        revision: &SettingsRevision,
        restart: bool,
        failure: Option<&str>,
        connected: bool,
    ) {
        if connected && !self.running() && self.current_routing_snapshot(revision, None) {
            ui.heading("Initial routing applied");
            if restart {
                ui.label(concat!(
                    "This core started without providers and runs with a reduced tool setup. ",
                    "Restart the core to use the normal roles."
                ));
            } else {
                ui.label("The routes are saved and the running core has reloaded them.");
            }
        } else if let Some(reason) = failure {
            ui.label(
                "The file was saved, but applying it to the running core could not be confirmed.",
            );
            let latest = self
                .snapshot
                .as_ref()
                .filter(|snapshot| &snapshot.revision == revision)
                .and_then(|snapshot| snapshot.apply_failure.as_deref());
            ui.colored_label(palette().WARNING_FG, latest.unwrap_or(reason));
        } else if !self.stale
            && !self.snapshot_in_flight
            && self
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| &snapshot.revision != revision)
        {
            ui.label(
                "The file was saved, but the current settings no longer match the saved revision.",
            );
        } else {
            ui.label("The file was saved. Waiting for the core to confirm that this revision is applied.");
        }
    }

    pub(super) fn initial_review_footer(
        &self,
        ui: &mut egui::Ui,
        ctx: &FeatureContext<'_>,
        busy: bool,
    ) -> Option<Action> {
        ui.horizontal(|ui| {
            let enabled = !busy && ctx.connected();
            match &self.initial_routing {
                InitialRouting::Review(preview) => {
                    if self.initial_restart_available() {
                        if ctx.has(Capability::SafeRestart) {
                            if ui
                                .add_enabled(enabled, egui::Button::new("Restart now"))
                                .clicked()
                            {
                                return Some(Action::Restart);
                            }
                        } else {
                            ui.label("Restart the core manually to use the normal roles.");
                        }
                    }
                    if ui
                        .add_enabled(
                            enabled && preview.can_approve() && self.preview_current(preview),
                            egui::Button::new("Approve and save"),
                        )
                        .clicked()
                    {
                        return Some(Action::Approve);
                    }
                    if ui
                        .add_enabled(enabled, egui::Button::new("Later"))
                        .clicked()
                    {
                        return Some(Action::Decline);
                    }
                }
                InitialRouting::Written { .. } | InitialRouting::Closed(_) => {
                    if matches!(&self.initial_routing, InitialRouting::Written { revision, restart:false, failure: None } if self.current_routing_snapshot(revision, None)) {
                        if ui.add_enabled(enabled, egui::Button::new("Try a normal conversation")).clicked() { return Some(Action::TryOrdinary); }
                        if ui.add_enabled(enabled, egui::Button::new("Review agent roles")).clicked() { return Some(Action::ReviewRoles); }
                    }
                    if self.initial_restart_available()
                        && ctx.has(Capability::SafeRestart)
                        && ctx.connected()
                        && ui
                            .add_enabled(enabled, egui::Button::new("Restart now"))
                            .clicked()
                    {
                        return Some(Action::Restart);
                    }
                    if self.initial_retry_available()
                        && ui
                            .add_enabled(enabled, egui::Button::new("Reload models"))
                            .clicked()
                    {
                        return Some(Action::RetryReload);
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Later")).clicked() {
                        return Some(Action::Dismiss);
                    }
                }
                _ => {}
            }
            None
        })
        .inner
    }
}
