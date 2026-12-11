//! The modals the Projects tab opens: registering a project and a project's settings.
//! Changes to the core are sent as typed intents. Hiding a project only changes this window.
use egui::Ui;
use workbench_protocol::namespaces::workspace::{ProjectAccessView, TrustLevel};

use super::folder_picker::{Choosing, FolderPicker};
use super::{
    Dialog, ProjectForms, ProjectIntent, Requests, RoleProfileState, WorkspaceFeature, discord,
    discord_form,
};
use crate::theme::icons;
use crate::theme::text::{h3, muted, section};
use crate::theme::tokens::{PROVIDER_MODAL_MAX_WIDTH, ROW_DENSE, SP_2, SP_4, palette};
use crate::theme::widgets::{badge, icon_button, primary_button, reason_label, surface_frame};

const NAME_LABEL: &str = "Project name";
const PATH_LABEL: &str = "Project path";
const FOLDER_BUTTON_LABEL: &str = "Select folder";

impl WorkspaceFeature {
    /// Draws the open modal, if any. Called only on a visible pass.
    pub(super) fn draw_dialog(&mut self, ctx: &egui::Context, requests: &mut Requests) {
        for project in self.discord_form.take_scrub() {
            discord_form::forget_token(ctx, &project);
        }
        let Some(dialog) = self.dialog.clone() else {
            return;
        };
        let mut close = false;
        let mut scroll_id = None;
        let modal = egui::Modal::new(egui::Id::new("core-project-dialog"))
            .backdrop_color(palette().OVERLAY)
            .frame(surface_frame(palette().SURFACE_RAISED))
            .show(ctx, |ui| {
                ui.set_width(
                    (ctx.viewport_rect().width() * 0.6).min(PROVIDER_MODAL_MAX_WIDTH) - SP_4 * 4.0,
                );
                ui.spacing_mut().item_spacing = egui::vec2(SP_2, SP_2);
                match &dialog {
                    Dialog::AddProject => {
                        add_project(
                            ui,
                            &mut self.forms,
                            self.host.picker.as_ref(),
                            requests,
                            &mut close,
                        );
                    }
                    Dialog::Settings(project) => {
                        let id = project.as_str();
                        let access = self.model.access.get(id);
                        let role_busy = self.role_profile_busy(id);
                        let role = self.role_profile_state(id).cloned();
                        let card = discord::card(
                            self.discord_state(id),
                            self.discord_form.editing(),
                            self.discord_form.resume_blocked(),
                        );
                        // The body scrolls inside a window shorter than the settings.
                        let height = (ctx.viewport_rect().height() * 0.8).max(ROW_DENSE * 4.0);
                        let scrolled = egui::ScrollArea::vertical()
                            .id_salt("project-settings-scroll")
                            .max_height(height)
                            // The modal is as tall as it was a frame ago, so content that grows
                            // after the first frame (the Discord form is read from the core)
                            // would stay as short as that frame: ask for the room the window has.
                            .min_scrolled_height(height)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                settings(
                                    ui,
                                    id,
                                    access,
                                    Panel {
                                        role: role.as_ref(),
                                        role_busy,
                                        card: &card,
                                        editor: &mut self.discord_form,
                                    },
                                    &mut self.forms,
                                    requests,
                                    &mut close,
                                )
                            });
                        scroll_id = Some(scrolled.id);
                        let hide = scrolled.inner;
                        if hide {
                            self.view.hidden_projects.insert(project.clone());
                            close = true;
                        }
                    }
                }
                if let Some(notice) = &self.notice {
                    reason_label(ui, palette().ERROR_FG, notice);
                }
                if let Some(confirmation) = &self.confirmation {
                    ui.label(muted(confirmation));
                }
            });
        if close || modal.should_close() {
            if let Some(Dialog::Settings(project)) = &self.dialog {
                discord_form::forget_token(ctx, project.as_str());
            }
            // The scroll area keeps its offset under its id: a later opening starts at the top,
            // and only the Discord icon scrolls to the card.
            if let Some(id) = scroll_id {
                egui::scroll_area::State::default().store(ctx, id);
            }
            self.dialog = None;
            self.forms.choosing = Choosing::default();
        }
    }
}

fn field(ui: &mut Ui, text: &mut String, label: &str) -> egui::Response {
    let response = ui.add(
        egui::TextEdit::singleline(text)
            .hint_text(label)
            .desired_width(ui.available_width()),
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::TextEdit, true, label));
    response
}

fn add_project(
    ui: &mut Ui,
    forms: &mut ProjectForms,
    picker: &dyn FolderPicker,
    requests: &mut Requests,
    close: &mut bool,
) {
    ui.label(h3("New project"));
    field(ui, &mut forms.register_name, NAME_LABEL);
    if let Some(folder) = forms.choosing.take() {
        forms.register_path = folder.to_string_lossy().into_owned();
    }
    let path = ui
        .horizontal(|ui| {
            let width = (ui.available_width() - ROW_DENSE - SP_2).max(80.0);
            let path = ui.add(
                egui::TextEdit::singleline(&mut forms.register_path)
                    .hint_text(PATH_LABEL)
                    .desired_width(width),
            );
            path.widget_info(|| {
                egui::WidgetInfo::labeled(egui::WidgetType::TextEdit, true, PATH_LABEL)
            });
            let choose = ui
                .add_enabled_ui(!forms.choosing.is_open(), |ui| {
                    icon_button(ui, icons::FOLDER_OPEN, FOLDER_BUTTON_LABEL)
                })
                .inner;
            if choose.clicked() {
                forms.choosing.open(picker, ui.ctx());
            }
            path
        })
        .inner;
    let submitted = path.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
    let ready = !forms.register_name.trim().is_empty() && !forms.register_path.trim().is_empty();
    ui.horizontal(|ui| {
        let add = ui
            .add_enabled_ui(ready, |ui| primary_button(ui, "Add"))
            .inner;
        if (add.clicked() || submitted) && ready {
            requests.register = Some((forms.register_name.clone(), forms.register_path.clone()));
        }
        if ui.button("Cancel").clicked() {
            *close = true;
        }
    });
}

/// What the settings of a project draw besides its name, trust and directories.
struct Panel<'a> {
    role: Option<&'a RoleProfileState>,
    role_busy: bool,
    card: &'a discord::Card,
    editor: &'a mut discord_form::Editor,
}

/// Returns whether to hide the project from this window's list.
fn settings(
    ui: &mut Ui,
    project: &str,
    access: Option<&ProjectAccessView>,
    panel: Panel<'_>,
    forms: &mut ProjectForms,
    requests: &mut Requests,
    close: &mut bool,
) -> bool {
    let approved = access.is_some_and(|access| access.trust == TrustLevel::Approved);
    ui.horizontal(|ui| {
        ui.label(h3("Project settings"));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if icon_button(ui, icons::X, "Close").clicked() {
                *close = true;
            }
            if access.is_none() {
                // Same height as the trust row it stands in for, so a read that ends does not
                // move the controls below under the pointer.
                ui.add_enabled(false, egui::Button::new("…").small());
                ui.label(muted("Trust: …"));
                return;
            }
            let (button, next) = if approved {
                ("Revoke trust", TrustLevel::Unapproved)
            } else {
                ("Approve project", TrustLevel::Approved)
            };
            if ui.small_button(button).clicked() {
                requests.trust.push((project.to_owned(), next));
            }
            let (icon, text, color) = if approved {
                (icons::SHIELD_CHECK, "Trusted", palette().SUCCESS)
            } else {
                (icons::SHIELD, "Not trusted", palette().WARNING_FG)
            };
            chip(ui, &icons::with_icon(icon, text), color);
        });
    });
    if ui.button("Hide from project list").clicked() {
        return true;
    }
    let Some(access) = access else {
        return false;
    };
    ui.label(muted("Name"));
    ui.horizontal(|ui| {
        let width = (ui.available_width() - ROW_DENSE - SP_2).max(80.0);
        ui.add(
            egui::TextEdit::singleline(&mut forms.rename)
                .hint_text(access.name.as_str())
                .desired_width(width),
        );
        let name = forms.rename.trim().to_owned();
        let rename = ui
            .add_enabled_ui(!name.is_empty(), |ui| {
                icon_button(ui, icons::CHECK, "Rename project")
            })
            .inner;
        if rename.clicked() {
            requests
                .project
                .push((project.to_owned(), ProjectIntent::Rename(name)));
            forms.rename.clear();
        }
    });
    let Panel {
        role: role_state,
        role_busy,
        card: discord,
        editor,
    } = panel;
    ui.label(muted(icons::with_icon(icons::FOLDER_SIMPLE, &access.root)));
    role_configuration(ui, project, role_state, role_busy, requests);
    ui.label(section("ALLOWED DIRECTORIES"));
    for directory in &access.allowed_directories {
        ui.push_id(&directory.path, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(&directory.path).monospace());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button(ui, icons::TRASH, "Remove").clicked() {
                        requests.project.push((
                            project.to_owned(),
                            ProjectIntent::RemoveDirectory(directory.path.clone()),
                        ));
                    }
                    let (text, color) = if directory.trust == TrustLevel::Approved {
                        ("approved", palette().SUCCESS)
                    } else {
                        ("unapproved", palette().WARNING_FG)
                    };
                    chip(ui, text, color);
                    if !directory.live {
                        chip(ui, "missing", palette().ERROR_FG);
                    }
                });
            });
        });
    }
    ui.horizontal(|ui| {
        let width = (ui.available_width() - 160.0).max(80.0);
        ui.add(
            egui::TextEdit::singleline(&mut forms.directory)
                .hint_text("Add a directory…")
                .desired_width(width),
        );
        ui.checkbox(&mut forms.directory_approved, "approved");
        let path = forms.directory.trim().to_owned();
        let add = ui
            .add_enabled_ui(!path.is_empty(), |ui| {
                icon_button(ui, icons::PLUS, "Add directory")
            })
            .inner;
        if add.clicked() {
            let trust = if forms.directory_approved {
                TrustLevel::Approved
            } else {
                TrustLevel::Unapproved
            };
            requests.project.push((
                project.to_owned(),
                ProjectIntent::AddDirectory { path, trust },
            ));
            forms.directory.clear();
        }
    });
    match discord::draw_card(
        ui,
        discord,
        &mut forms.scroll_to_discord,
        &mut editor.confirm_resume,
    ) {
        discord::CardAction::OpenIntake => {
            if let Some(thread) = &discord.open_intake
                && let Ok(thread) = workbench_protocol::ids::ThreadId::new(thread)
                && let Ok(project) = workbench_protocol::ids::ProjectId::new(project)
            {
                requests
                    .navigations
                    .push(super::Navigation::SelectThread { project, thread });
                *close = true;
            }
        }
        discord::CardAction::Resume => requests.discord.push(discord_form::Action::Resume),
        discord::CardAction::None => {}
    }
    discord_form::draw(ui, editor, project, requests);
    // The Config file is a screen of its own: leaving through the one close branch drops the
    // typed token, the field's state and the scroll offset, and the modal is not left over it.
    if requests.config_file {
        *close = true;
    }
    false
}

const ROLE_LABEL: &str = "Role configuration";
const GLOBAL_LABEL: &str = "Use global settings";

/// The project's role configuration: one choice among the named configurations the user
/// defined, or none to follow the user configuration. Choosing only sends the request; what
/// the core saved is read back, and the choice stays disabled until then. Until the core
/// has answered which configurations the project may select, there is nothing to choose.
fn role_configuration(
    ui: &mut Ui,
    project: &str,
    role: Option<&RoleProfileState>,
    busy: bool,
    requests: &mut Requests,
) {
    ui.label(section("ROLE CONFIGURATION"));
    let view = match role {
        None => {
            ui.add_enabled_ui(false, |ui| {
                egui::ComboBox::from_label(ROLE_LABEL)
                    .selected_text("Loading...")
                    .show_ui(ui, |_| {});
            });
            return;
        }
        Some(RoleProfileState::Unavailable) => {
            ui.label(muted(
                "Unavailable: the project's configuration file cannot be read.",
            ));
            return;
        }
        Some(RoleProfileState::Ready(view)) => view,
    };
    let selected = view.selected.as_deref();
    let mut choose = |choice: Option<String>| {
        requests
            .project
            .push((project.to_owned(), ProjectIntent::SelectRoleProfile(choice)));
    };
    ui.add_enabled_ui(!busy, |ui| {
        egui::ComboBox::from_label(ROLE_LABEL)
            .selected_text(selected.unwrap_or(GLOBAL_LABEL))
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(selected.is_none(), GLOBAL_LABEL)
                    .clicked()
                    && selected.is_some()
                {
                    choose(None);
                }
                for name in &view.candidates {
                    if ui
                        .selectable_label(selected == Some(name.as_str()), name)
                        .clicked()
                        && selected != Some(name.as_str())
                    {
                        choose(Some(name.clone()));
                    }
                }
            });
    });
    ui.label(muted(format!(
        "Using {}. Applies to new runs; a run that is working keeps its configuration.",
        view.effective
    )));
    if let Some(problem) = &view.problem {
        reason_label(ui, palette().WARNING_FG, problem);
    }
}

/// A small status pill: `text` in `color` on the raised surface.
fn chip(ui: &mut Ui, text: &str, color: egui::Color32) {
    badge(ui, text, color, palette().SURFACE);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_client::features::workspace::discord::{self, DiscordState};
    use crate::core_client::features::workspace::tests::discord_tests::capture;
    use egui_kittest::kittest::{NodeT, Queryable};
    use workbench_protocol::namespaces::settings::{
        DiscordBindingStatus, DiscordBindingView, DiscordConnectionState, DiscordReplyState,
        DiscordSourceView, DiscordUnresolvedReason, DiscordWriteState,
    };
    use workbench_protocol::{
        ids::ProjectId, namespaces::workspace::AllowedDirectoryView, wire::Revision,
    };

    fn access(trust: TrustLevel) -> ProjectAccessView {
        ProjectAccessView {
            project: ProjectId::new("p").unwrap(),
            name: "evorch".into(),
            root: "/src/evorch".into(),
            trust,
            allowed_directories: vec![
                AllowedDirectoryView {
                    path: "/cache/targets".into(),
                    trust: TrustLevel::Approved,
                    live: true,
                },
                AllowedDirectoryView {
                    path: "/gone".into(),
                    trust: TrustLevel::Unapproved,
                    live: false,
                },
            ],
            revision: Revision(1),
        }
    }

    struct Dialog {
        access: ProjectAccessView,
        role: Option<RoleProfileState>,
        role_busy: bool,
        discord: discord::Card,
        editor: discord_form::Editor,
        forms: ProjectForms,
        requests: Requests,
        close: bool,
    }

    fn dialog(trust: TrustLevel) -> egui_kittest::Harness<'static, Dialog> {
        egui_kittest::Harness::new_ui_state(
            |ui, state: &mut Dialog| {
                settings(
                    ui,
                    "p",
                    Some(&state.access),
                    Panel {
                        role: state.role.as_ref(),
                        role_busy: state.role_busy,
                        card: &state.discord,
                        editor: &mut state.editor,
                    },
                    &mut state.forms,
                    &mut state.requests,
                    &mut state.close,
                );
            },
            Dialog {
                access: access(trust),
                role: None,
                role_busy: false,
                discord: discord::file_card(None),
                editor: discord_form::Editor::default(),
                forms: ProjectForms::default(),
                requests: Requests::default(),
                close: false,
            },
        )
    }

    // Given: a trusted project with a live and a missing allowed directory
    // When: the settings are drawn and the icons are pressed
    // Then: the trust shows as a chip with its way back, each directory carries its state and a
    //       remove icon, and each icon sends the request its text button did
    #[test]
    fn the_project_settings_show_their_state_and_keep_their_operations_as_icons() {
        let mut harness = dialog(TrustLevel::Approved);
        harness.run_steps(2);
        harness.get_by_label_contains("Trusted");
        harness.get_by_label_contains("/src/evorch");
        // The chip of the approved directory, and the add form's checkbox of the same name.
        assert_eq!(harness.get_all_by_label("approved").count(), 2);
        harness.get_by_label("unapproved");
        harness.get_by_label("missing");
        assert!(
            harness
                .query_by_label("Add directory")
                .unwrap()
                .accesskit_node()
                .is_disabled(),
            "nothing to add yet"
        );

        harness.get_by_label("Revoke trust").click();
        harness.get_all_by_label("Remove").next().unwrap().click();
        harness.run_steps(2);
        let requests = &harness.state().requests;
        assert_eq!(requests.trust, [("p".to_owned(), TrustLevel::Unapproved)]);
        assert_eq!(
            requests.project,
            [(
                "p".to_owned(),
                ProjectIntent::RemoveDirectory("/cache/targets".into())
            )]
        );

        harness.get_by_label("Close").click();
        harness.run_steps(2);
        assert!(harness.state().close);
    }

    fn with_role_profile(
        selected: Option<&str>,
        busy: bool,
    ) -> egui_kittest::Harness<'static, Dialog> {
        let mut harness = dialog(TrustLevel::Approved);
        let state = harness.state_mut();
        state.role_busy = busy;
        state.role = Some(RoleProfileState::Ready(
            workbench_protocol::namespaces::settings::ProjectRoleProfileView {
                selected: selected.map(str::to_owned),
                effective: selected.unwrap_or("default").to_owned(),
                problem: None,
                candidates: vec!["cheap".into(), "wide".into()],
                revision: workbench_protocol::namespaces::settings::SettingsRevision::from_bytes(
                    &[1; 32],
                ),
            },
        ));
        harness.run_steps(2);
        harness
    }

    // Given: a project that follows the user configuration, and one that selected `cheap`
    // When: the role configuration is opened and another choice, or the global one, is picked
    // Then: each pick sends exactly one request for that project; picking what is already
    //       selected sends nothing, and the note says new runs are what it applies to
    #[test]
    fn the_role_configuration_sends_the_picked_choice_and_says_where_it_applies() {
        let mut harness = with_role_profile(None, false);
        harness.get_by_label_contains("Applies to new runs");
        harness.get_by_role(egui::accesskit::Role::ComboBox).click();
        harness.run_steps(2);
        harness.get_by_label("wide").click();
        harness.run_steps(2);
        assert_eq!(
            harness.state().requests.project,
            [(
                "p".to_owned(),
                ProjectIntent::SelectRoleProfile(Some("wide".into()))
            )]
        );

        let mut harness = with_role_profile(Some("cheap"), false);
        harness.get_by_role(egui::accesskit::Role::ComboBox).click();
        harness.run_steps(2);
        harness.get_by_label("Use global settings").click();
        harness.run_steps(2);
        assert_eq!(
            harness.state().requests.project,
            [("p".to_owned(), ProjectIntent::SelectRoleProfile(None))]
        );
    }

    // Given: a selection that is on its way, and a project whose file cannot be read
    // When: the dialog is drawn
    // Then: the choice is disabled until the answer is read back, and the unreadable project
    //       says so instead of offering a choice
    #[test]
    fn the_role_configuration_waits_for_the_answer_and_admits_an_unreadable_file() {
        let harness = with_role_profile(Some("cheap"), true);
        assert!(
            harness
                .get_by_role(egui::accesskit::Role::ComboBox)
                .accesskit_node()
                .is_disabled()
        );
        let mut harness = dialog(TrustLevel::Approved);
        harness.state_mut().role = Some(RoleProfileState::Unavailable);
        harness.run_steps(2);
        harness.get_by_label_contains("Unavailable");
        assert!(
            harness
                .query_by_role(egui::accesskit::Role::ComboBox)
                .is_none()
        );
    }

    // Given: a project whose role configuration the core has not answered yet
    // When: the dialog is drawn
    // Then: the choice is shown disabled, and nothing is sent
    #[test]
    fn the_role_configuration_cannot_be_chosen_before_the_core_answers() {
        let mut harness = dialog(TrustLevel::Approved);
        harness.run_steps(2);
        assert!(
            harness
                .get_by_role(egui::accesskit::Role::ComboBox)
                .accesskit_node()
                .is_disabled()
        );
        assert!(harness.state().requests.project.is_empty());
    }

    // Given: a project whose binding syncs incompletely and whose replies are stopped
    // When: the settings are drawn and "Open intake thread" is pressed
    // Then: connection, replies and sync are three rows of one card, the press selects the
    //       existing intake thread of this project and closes the dialog, and nothing else is
    //       requested
    #[test]
    fn the_card_shows_the_three_facts_and_opens_the_intake_thread_only() {
        let mut harness = dialog(TrustLevel::Approved);
        harness.state_mut().discord = discord::file_card(Some(&DiscordState::Ready {
            revision: 3,
            status: DiscordBindingStatus::Binding(Box::new(DiscordBindingView {
                binding: "main".into(),
                intake_thread: "intake-1".into(),
                sources: vec![DiscordSourceView {
                    guild_id: "111".into(),
                    channel_id: "222".into(),
                    connection: DiscordConnectionState::Connected {
                        verified_at_ms: None,
                    },
                    replies: DiscordReplyState::Paused {
                        reason:
                            workbench_protocol::namespaces::settings::DiscordReplyPause::Forbidden,
                    },
                    deletes: DiscordWriteState::Ready,
                    roles: DiscordWriteState::Ready,
                    sync_incomplete: true,
                }],
            })),
        }));
        harness.run_steps(2);
        harness.get_by_label("DISCORD");
        harness.get_by_label("Connected");
        harness.get_by_label_contains("Replies stopped · missing permission (403)");
        harness.get_by_label("Sync incomplete");
        capture(&mut harness, "discord-card-stopped-sync-incomplete");
        harness.get_by_label("Open intake thread").click();
        harness.run_steps(2);
        let state = harness.state();
        assert!(state.close);
        assert!(matches!(
            state.requests.navigations.as_slice(),
            [super::super::Navigation::SelectThread { project, thread }]
                if project.as_str() == "p" && thread.as_str() == "intake-1"
        ));
        assert!(state.requests.asks.is_empty() && state.requests.project.is_empty());
    }

    // Given: a binding whose intake thread already has work history
    // When: the card is drawn
    // Then: it says to create a thread, copy its ID and paste it into the settings, and offers
    //       no button that creates a thread
    #[test]
    fn an_unusable_intake_thread_is_explained_in_words_not_with_a_create_button() {
        let mut harness = dialog(TrustLevel::Approved);
        harness.state_mut().discord = discord::file_card(Some(&DiscordState::Ready {
            revision: 1,
            status: DiscordBindingStatus::Binding(Box::new(DiscordBindingView {
                binding: "main".into(),
                intake_thread: "busy".into(),
                sources: vec![DiscordSourceView {
                    guild_id: "111".into(),
                    channel_id: "222".into(),
                    connection: DiscordConnectionState::Unresolved {
                        reason: DiscordUnresolvedReason::ThreadHasWorkHistory,
                    },
                    replies: DiscordReplyState::Approval,
                    deletes: DiscordWriteState::Ready,
                    roles: DiscordWriteState::Ready,
                    sync_incomplete: false,
                }],
            })),
        }));
        harness.run_steps(2);
        harness.get_by_label("Waiting for a usable intake thread");
        capture(&mut harness, "discord-card-thread-misfit");
        harness.get_by_label_contains("Copy thread ID");
        assert!(harness.query_by_label("New intake thread").is_none());
        assert!(harness.query_by_label("Open intake thread").is_none());
    }

    // Given: a narrow window and the longest card
    // When: the settings are drawn
    // Then: the explanation wraps inside the window and the button stays reachable
    #[test]
    fn the_card_and_its_button_stay_inside_a_narrow_window() {
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(260.0, 900.0))
            .build_ui_state(
                |ui, state: &mut Dialog| {
                    settings(
                        ui,
                        "p",
                        Some(&state.access),
                        Panel {
                            role: None,
                            role_busy: false,
                            card: &state.discord,
                            editor: &mut state.editor,
                        },
                        &mut state.forms,
                        &mut state.requests,
                        &mut state.close,
                    );
                },
                Dialog {
                    access: access(TrustLevel::Approved),
                    role: None,
                    role_busy: false,
                    discord: discord::file_card(Some(&DiscordState::Ready {
                        revision: 1,
                        status: DiscordBindingStatus::Binding(Box::new(DiscordBindingView {
                            binding: "main".into(),
                            intake_thread: "intake-1".into(),
                            sources: vec![DiscordSourceView {
                                guild_id: "111".into(),
                                channel_id: "222".into(),
                                connection: DiscordConnectionState::Connected {
                                    verified_at_ms: None,
                                },
                                replies: DiscordReplyState::Approval,
                                deletes: DiscordWriteState::Ready,
                                roles: DiscordWriteState::Ready,
                                sync_incomplete: true,
                            }],
                        })),
                    })),
                    editor: discord_form::Editor::default(),
                    forms: ProjectForms::default(),
                    requests: Requests::default(),
                    close: false,
                },
            );
        harness.run_steps(3);
        capture(&mut harness, "discord-card-narrow");
        let button = harness.get_by_label("Open intake thread");
        assert!(
            button.rect().right() <= 260.0 + 0.5,
            "the button reaches past the window: {:?}",
            button.rect()
        );
        button.click();
        harness.run_steps(2);
        assert!(harness.state().close);
    }

    // Given: a project the core has not answered for, and one it could not read
    // When: the card is drawn
    // Then: the first says it is reading and the second says it could not be read; neither is
    //       "not set up"
    #[test]
    fn an_unread_status_is_never_shown_as_not_set_up() {
        let mut harness = dialog(TrustLevel::Approved);
        harness.run_steps(2);
        harness.get_by_label("Reading the Discord status…");
        harness.state_mut().discord = discord::file_card(Some(&DiscordState::Unavailable));
        harness.run_steps(2);
        harness.get_by_label("The Discord status could not be read");
        assert!(harness.query_by_label("Not set up").is_none());
    }

    // Given: a project with no binding at its root
    // When: the card is drawn
    // Then: it says so and states that a binding whose root matches no registered project is
    //       not shown (the documented limit)
    #[test]
    fn a_project_without_a_binding_says_where_a_hand_written_one_goes() {
        let mut harness = dialog(TrustLevel::Approved);
        harness.state_mut().discord = discord::file_card(Some(&DiscordState::Ready {
            revision: 1,
            status: DiscordBindingStatus::NotConfigured,
        }));
        harness.run_steps(2);
        harness.get_by_label("Not set up");
        capture(&mut harness, "discord-card-not-set-up");
        harness.get_by_label_contains("not shown here");
    }

    // Given: a project that is not trusted
    // When: the settings are drawn
    // Then: the chip says so and the button offers the approval
    #[test]
    fn an_untrusted_project_offers_the_approval() {
        let mut harness = dialog(TrustLevel::Unapproved);
        harness.run_steps(2);
        harness.get_by_label_contains("Not trusted");
        harness.get_by_label("Approve project").click();
        harness.run_steps(2);
        assert_eq!(
            harness.state().requests.trust,
            [("p".to_owned(), TrustLevel::Approved)]
        );
    }
}
