//! Setup is an explicit start command and a typed review notification, not
//! an instruction or tool result interpreted by the desktop.
use super::initial_routing::InitialRouting;
use super::*;
use crate::core_client::features::{FeatureError, Navigation};
use workbench_protocol::{
    commands::CommandReply,
    conversation::{
        ConversationCommand, ConversationQuery, ConversationReply, ConversationResult,
        SETUP_PROJECT_ID, StartSetup,
    },
    ids::{ProjectId, SubmissionId, ThreadId},
    namespaces::settings::{ModelKind, PrepareInitialRouting},
    queries::ThreadQuery,
};

#[derive(Default)]
pub(super) struct SetupState {
    pub(super) open: bool,
    /// Opened for a failure chosen in Usage: the summary is required and no credential check runs by itself.
    pub(super) from_failure: bool,
    /// The failure picker is the one asking for the summary view.
    pub(super) picker: bool,
    pub(super) chosen: Option<(String, String)>,
    availability: Option<bool>,
    asked_availability: bool,
    starting: bool,
    navigation: Option<(ProjectId, ThreadId)>,
    viewed: Option<ThreadId>,
    pub(super) review_notice: Option<ThreadId>,
    pub(super) reviewing: Option<ThreadId>,
    previous_id: Option<OperationId>,
    pub(super) ordinary_project: Option<ProjectId>,
}

impl SetupState {
    pub(super) fn reset_connection(&mut self) {
        self.asked_availability = false;
        self.availability = None;
        self.starting = false;
        self.viewed = None;
        self.reviewing = None;
        self.previous_id = None;
        self.review_notice = None;
        self.navigation = None;
    }
}

impl SettingsFeature {
    pub(in crate::core_client) fn open_setup(&mut self) {
        self.open_modal(SettingsTab::Providers);
        self.show_setup();
    }

    pub(super) fn maintain_setup(&mut self, ctx: &mut FeatureContext<'_>) {
        if !ctx.connected() || !ctx.has(Capability::SetupAssistant) {
            return;
        }
        if self.setup.open && !self.setup.asked_availability {
            self.setup.asked_availability = true;
            let tag = self.tag(Pending::SetupAvailability);
            ctx.query(
                tag,
                Query::Conversation(ConversationQuery::GetSetupAvailability {}),
            );
        }
        if let Some((project, thread)) = self.setup.navigation.take() {
            ctx.navigate(Navigation::SelectThread { project, thread });
        }
        let selected = ctx.selection();
        let current = selected
            .project
            .as_ref()
            .filter(|p| p.as_str() == SETUP_PROJECT_ID)
            .and(selected.thread.clone());
        if let Some(project) = &selected.project
            && project.as_str() != SETUP_PROJECT_ID
        {
            self.setup.ordinary_project = Some(project.clone());
        }
        let changed = self.setup.viewed != current;
        if changed {
            self.setup.viewed.clone_from(&current);
            self.setup.previous_id = None;
            if self.setup.reviewing.take().is_some() {
                self.initial_routing = InitialRouting::Idle;
                self.read_initial_routing = None;
            }
        }
        let notice = self.setup.review_notice.take();
        if let Some(thread) = current
            && (changed || notice.as_ref() == Some(&thread))
        {
            let tag = self.tag(Pending::SetupReview(thread.clone()));
            ctx.query(
                tag,
                Query::Conversation(ConversationQuery::GetSetupReview(ThreadQuery {
                    thread,
                    page: Default::default(),
                })),
            );
        }
    }

    pub(super) fn setup_availability(&mut self, result: Result<QueryReply, FeatureError>) {
        match result {
            Ok(QueryReply::Conversation(ConversationReply::SetupAvailability {
                started_without_providers,
            })) => {
                self.setup.availability = Some(started_without_providers);
            }
            Err(error) => self.status = error.message,
            _ => {}
        }
    }

    pub(super) fn setup_started(&mut self, result: Result<CommandReply, FeatureError>) {
        self.setup.starting = false;
        match result {
            Ok(reply) => {
                if let Some(CommandResult::Conversation(ConversationResult::SetupStarted {
                    project,
                    thread,
                })) = reply.result.map(|result| *result)
                {
                    self.setup.navigation = Some((project, thread));
                    self.setup.open = false;
                    self.close_modal();
                }
            }
            Err(error) => self.status = error.message,
        }
    }

    pub(super) fn setup_review(
        &mut self,
        asked: ThreadId,
        result: Result<QueryReply, FeatureError>,
    ) {
        if self.setup.viewed.as_ref() != Some(&asked) {
            return;
        }
        let Ok(QueryReply::Conversation(ConversationReply::SetupReview { review })) = result else {
            return;
        };
        let Some(review) = review else {
            if self.setup.reviewing.as_ref() == Some(&asked)
                && !matches!(
                    self.initial_routing,
                    InitialRouting::Written { .. } | InitialRouting::Resolving { .. }
                )
            {
                self.initial_routing = InitialRouting::Closed(
                    "The routing proposal expired. Ask the Settings assistant to propose it again."
                        .into(),
                );
                self.read_initial_routing = None;
            }
            return;
        };
        if review.thread != asked
            || self.setup.previous_id.as_ref() == Some(&review.prepare_id)
            || self.modal_dirty()
        {
            return;
        }
        self.open_modal(SettingsTab::Providers);
        self.setup.reviewing = Some(asked);
        self.setup.previous_id = Some(review.prepare_id.clone());
        self.read_initial_routing = Some(review.prepare_id.clone());
        self.initial_routing = InitialRouting::Preparing {
            id: review.prepare_id,
            provider: review.provider,
            revision: review.revision,
        };
    }

    pub(super) fn setup_panel(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
        if !self.setup.open {
            if ui.button("Settings assistant…").clicked() {
                self.show_setup();
            }
            return;
        }
        ui.heading(
            egui::RichText::new("Settings assistant").color(crate::theme::tokens::palette().TEXT),
        );
        self.setup_summary_section(ui, ctx);
        if !ctx.has(Capability::SetupAssistant) {
            ui.label(
                "This core can't start the Settings assistant: its support workspace is unavailable. The setup summary still works.",
            );
            if ui.button("Later").clicked() {
                self.setup.open = false;
            }
            return;
        }
        let from_failure = self.setup.from_failure;
        let summary_ref = self.attachable_summary();
        let Some(snapshot) = self.snapshot.clone() else {
            return;
        };
        if snapshot.providers.is_empty() {
            ui.label("Add a provider to start the Settings assistant.");
            return;
        }
        let choices = snapshot
            .providers
            .iter()
            .flat_map(|provider| {
                provider
                    .models
                    .iter()
                    .filter(|model| model.enabled && model.kind == ModelKind::Chat)
                    .map(move |model| (provider, model))
            })
            .collect::<Vec<_>>();
        if choices.is_empty() {
            ui.label("Enable a chat model to start the Settings assistant.");
            return;
        }
        let selected = self
            .setup
            .chosen
            .as_ref()
            .and_then(|(name, model)| {
                choices
                    .iter()
                    .copied()
                    .find(|(p, m)| &p.name == name && &m.id == model)
            })
            .or_else(|| {
                choices.iter().copied().find(|(p, m)| {
                    self.selected.as_ref() == Some(&p.name) && p.default_model == m.id
                })
            })
            .unwrap_or(choices[0]);
        let mut choice = (selected.0.name.clone(), selected.1.id.clone());
        egui::ComboBox::from_id_salt("setup-model")
            .selected_text(format!("{} / {}", choice.0, choice.1))
            .show_ui(ui, |ui| {
                for (provider, model) in &choices {
                    ui.selectable_value(
                        &mut choice,
                        (provider.name.clone(), model.id.clone()),
                        format!("{} / {}", provider.name, model.id),
                    );
                }
            });
        self.setup.chosen = Some(choice.clone());
        let Some((provider, model)) = choices
            .into_iter()
            .find(|(p, m)| p.name == choice.0 && m.id == choice.1)
        else {
            return;
        };
        if provider.kind
            == workbench_protocol::namespaces::settings::ProviderKind::AnthropicSubscription
            && !provider_policy::offers_claude(&snapshot)
        {
            ui.label(auth_controller::CLAUDE_UNAVAILABLE);
            return;
        }
        let ready = ctx.connected()
            && self.current_routing_snapshot(&snapshot.revision, Some(&provider.name))
            && !self.running()
            && !self.modal_dirty()
            && !self.draft.as_ref().is_some_and(Draft::dirty)
            && !self.auth.busy()
            && !self.auth.login_of(&provider.name)
            && !self.setup.starting;
        let verified = self.auth.sdk_config_file_settled(&provider.name)
            || (self.auth.state_of(&provider.name).2
                && matches!(
                    self.auth
                        .credential_of(&provider.name, &provider.credential),
                    auth_controller::CredentialNow::Settled(_)
                ));
        if from_failure && !verified && self.setup.availability == Some(false) {
            ui.label(
                "Use Refresh credentials to check the selected provider before starting the Settings assistant.",
            );
        }
        let summary_reading = self.summary_reading();
        if self.auth.needs_sdk_sign_in(&provider.name) {
            let name = provider.name.clone();
            let mut go = false;
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("Sign in to {name} to start the Settings assistant"));
                let sign_in = ui.button(icons::with_icon(icons::SIGN_IN, "Sign in"));
                accessible(&sign_in, "Sign in to start the Settings assistant");
                go = sign_in.clicked();
            });
            if go {
                // The same switch as choosing the provider in the list: edits that were not
                // saved are never dropped for it.
                self.open_modal(SettingsTab::Providers);
                let snapshot = self.snapshot.clone();
                let state = self.provider_state(snapshot.as_ref());
                let switch = self.provider_decision(
                    &state,
                    ProviderOperation::Select(&name),
                    self.form.as_ref(),
                );
                if switch.allowed() {
                    self.setup.open = false;
                    self.apply_provider_action(ctx, ProviderAction::Select(name));
                } else {
                    self.status =
                        "Save or discard the changes in the open provider first, then sign in."
                            .into();
                }
                return;
            }
        }
        ui.horizontal_wrapped(|ui| {
            if self.setup.availability == Some(true) {
                ui.label("Restart the core to start the Settings assistant");
                if !from_failure && ctx.has(Capability::SafeRestart) {
                    if ui
                        .add_enabled(ready, egui::Button::new("Restart now"))
                        .clicked()
                    {
                        self.close_modal();
                        ctx.settings(SettingsIntent::RestartCore);
                    }
                } else {
                    ui.label("Restart the core manually, then return here.");
                }
            } else if ui
                .add_enabled(
                    ready
                        && verified
                        && self.setup.availability == Some(false)
                        && !summary_reading
                        && (!from_failure || summary_ref.is_some()),
                    egui::Button::new("Start with this model"),
                )
                .clicked()
            {
                let tag = self.tag(Pending::SetupStart);
                self.setup.starting = true;
                ctx.command(
                    tag,
                    Command::Conversation(ConversationCommand::StartSetup(StartSetup {
                        summary_ref,
                        thread: ThreadId::new(uuid::Uuid::new_v4().to_string()).unwrap(),
                        submission_id: SubmissionId::new(uuid::Uuid::new_v4().to_string()).unwrap(),
                        expected_revision: snapshot.revision.clone(),
                        provider: provider.name.clone(),
                        model: model.id.clone(),
                    })),
                );
            }
            if ui
                .add_enabled(ready, egui::Button::new("Review initial routing"))
                .clicked()
            {
                let id = new_operation();
                let provider = provider.name.clone();
                let revision = snapshot.revision.clone();
                self.initial_routing = InitialRouting::Preparing {
                    id: id.clone(),
                    provider: provider.clone(),
                    revision: revision.clone(),
                };
                self.send(
                    ctx,
                    SettingsCommand::PrepareInitialRouting(PrepareInitialRouting {
                        operation_id: id,
                        expected_revision: revision,
                        provider,
                    }),
                );
            }
            if ui.button("Later").clicked() {
                self.setup.open = false;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::conversation::SetupReview;

    #[test]
    fn setup_review_is_read_by_thread_and_cannot_open_from_an_older_selection() {
        let mut feature = SettingsFeature::default();
        let thread = ThreadId::new("chosen").unwrap();
        let other = ThreadId::new("another").unwrap();
        let notice = SetupReview {
            thread: thread.clone(),
            prepare_id: OperationId::new("prepare").unwrap(),
            provider: "local".into(),
            revision: SettingsRevision::from_bytes(&[0; 32]),
        };
        let reply = |review| {
            Ok(QueryReply::Conversation(ConversationReply::SetupReview {
                review,
            }))
        };
        feature.setup.viewed = Some(other.clone());
        feature.setup_review(thread.clone(), reply(Some(notice.clone())));
        assert!(matches!(feature.initial_routing, InitialRouting::Idle));
        feature.setup.viewed = Some(thread.clone());
        feature.setup_review(
            thread.clone(),
            reply(Some(SetupReview {
                thread: other,
                ..notice.clone()
            })),
        );
        assert!(matches!(feature.initial_routing, InitialRouting::Idle));
        feature.setup_review(thread.clone(), reply(Some(notice.clone())));
        assert!(
            matches!(&feature.initial_routing, InitialRouting::Preparing { id, .. } if id == &notice.prepare_id)
        );
        assert_eq!(
            feature.read_initial_routing.as_ref(),
            Some(&notice.prepare_id)
        );
        feature.setup_review(thread, reply(None));
        assert!(matches!(feature.initial_routing, InitialRouting::Closed(_)));
    }
}
