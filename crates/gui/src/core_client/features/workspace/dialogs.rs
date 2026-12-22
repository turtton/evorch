//! The modals the Projects tab opens: registering a project and a project's settings.
//! Changes to the core are sent as typed intents. Hiding a project only changes this window.
use egui::Ui;
use workbench_protocol::handshake::ToolSandbox;
use workbench_protocol::namespaces::workspace::{ProjectAccessView, TrustLevel};

use super::discord;
use super::folder_picker::{Choosing, FolderPicker};
use super::{
    Dialog, ProjectForms, ProjectIntent, Requests, RoleProfileState, WorkspaceFeature, discord_form,
};
use crate::core_client::web_shell::dom as web_dom;
use crate::theme::icons;
use crate::theme::text::{h3, muted, section};
use crate::theme::tokens::{PROVIDER_MODAL_MAX_WIDTH, ROW_DENSE, SP_2, SP_4, palette};
use crate::theme::widgets::{badge, icon_button, primary_button, reason_label, surface_frame};

const NAME_LABEL: &str = "Project name";
const PATH_LABEL: &str = "Project path";
const FOLDER_BUTTON_LABEL: &str = "Select folder";

impl WorkspaceFeature {
    /// Draws the open modal, if any. Called only on a visible pass.
    pub(super) fn draw_dialog(
        &mut self,
        ctx: &egui::Context,
        requests: &mut Requests,
        tool_sandbox: Option<ToolSandbox>,
    ) {
        for project in self.discord_form.take_scrub() {
            discord_form::forget_token(ctx, &project);
        }
        let Some(dialog) = self.dialog.clone() else {
            return;
        };
        // Whatever opened one on the Web (a pane, a stored state), it is not shown: the Web adds and
        // edits no project.
        if crate::core_client::web_shell::is_web(ctx)
            && matches!(dialog, Dialog::AddProject | Dialog::Settings(_))
        {
            self.dialog = None;
            return;
        }
        let mut close = false;
        let mut scroll_id = None;
        let modal = egui::Modal::new(egui::Id::unique("core-project-dialog"))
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
                        let connected = discord::connected_guilds(self.discord.get(id));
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
                                        editor: &mut self.discord_form,
                                        connected: &connected,
                                        tool_sandbox,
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
            // The scroll area keeps its offset under its id: a later opening starts at the top.
            if let Some(id) = scroll_id {
                egui::scroll_area::State::default().store(ctx, id);
            }
            self.dialog = None;
            self.forms.choosing = Choosing::default();
        }
    }
}

fn field(ui: &mut Ui, text: &mut String, label: &str) -> egui::Response {
    let width = ui.available_width();
    if let Some(line) = web_dom::line(ui, (label, label, label), false, text, width) {
        return line.edit.response;
    }
    let response = ui.add(
        egui::TextEdit::singleline(text)
            .hint_text(label)
            .desired_width(ui.available_width()),
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, true, label));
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
    if let Some(folder) = forms.choosing.take() {
        forms.register_path = folder.to_string_lossy().into_owned();
        forms.default_name_from(&folder);
    }
    field(ui, &mut forms.register_name, NAME_LABEL);
    let path = ui
        .horizontal(|ui| {
            let width = (ui.available_width() - ROW_DENSE - SP_2).max(80.0);
            let path = if let Some(line) = web_dom::line(
                ui,
                (PATH_LABEL, PATH_LABEL, PATH_LABEL),
                false,
                &mut forms.register_path,
                width,
            ) {
                line.edit.response
            } else {
                let path = ui.add(
                    egui::TextEdit::singleline(&mut forms.register_path)
                        .hint_text(PATH_LABEL)
                        .desired_width(width),
                );
                path.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::TextInput, true, PATH_LABEL)
                });
                path
            };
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
    editor: &'a mut discord_form::Editor,
    /// The guilds the core is connected to now, read from the latest status on every frame.
    connected: &'a [String],
    tool_sandbox: Option<ToolSandbox>,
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
        if web_dom::line(
            ui,
            ("project-rename", "Name", access.name.as_str()),
            false,
            &mut forms.rename,
            width,
        )
        .is_none()
        {
            ui.add(
                egui::TextEdit::singleline(&mut forms.rename)
                    .hint_text(access.name.as_str())
                    .desired_width(width),
            );
        }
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
        editor,
        connected,
        tool_sandbox,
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
        if web_dom::line(
            ui,
            ("project-directory", "Add a directory", "Add a directory…"),
            false,
            &mut forms.directory,
            width,
        )
        .is_none()
        {
            ui.add(
                egui::TextEdit::singleline(&mut forms.directory)
                    .hint_text("Add a directory…")
                    .desired_width(width),
            );
        }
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
    if tool_sandbox == Some(ToolSandbox::Seatbelt)
        && let Some(overlap) = homebrew_overlap(forms.directory.trim())
    {
        let services = if overlap.reaches_var {
            ", including its var/ (the data of Homebrew services), which the macOS sandbox otherwise hides"
        } else {
            ""
        };
        reason_label(
            ui,
            palette().WARNING_FG,
            format!(
                "Overlaps the Homebrew prefix {} (when Homebrew is installed there): the access given \
                 here replaces the sandbox's read-only access to that part of it{services}.",
                overlap.prefix
            ),
        );
    }
    discord_form::draw(ui, editor, project, connected, requests);
    // The Config file is a screen of its own: leaving through the one close branch drops the
    // typed token, the field's state and the scroll offset, and the modal is not left over it.
    if requests.config_file {
        *close = true;
    }
    false
}

/// The Homebrew prefixes the macOS sandbox reads (ADR 0052, profile item 3): an
/// allowed directory at, inside or around one replaces that read-only access
/// with its own below the directory, and the hidden `var/` only when the
/// directory is at, inside or around `var/` too.
const HOMEBREW_PREFIXES: [&str; 2] = ["/opt/homebrew", "/usr/local"];

#[derive(Debug, PartialEq, Eq)]
struct HomebrewOverlap {
    prefix: &'static str,
    reaches_var: bool,
}

fn homebrew_overlap(path: &str) -> Option<HomebrewOverlap> {
    let path = std::path::Path::new(path);
    if !path.is_absolute() {
        return None;
    }
    let shares = |root: &std::path::Path| path.starts_with(root) || root.starts_with(path);
    HOMEBREW_PREFIXES
        .into_iter()
        .find(|prefix| shares(std::path::Path::new(prefix)))
        .map(|prefix| HomebrewOverlap {
            prefix,
            reaches_var: shares(&std::path::Path::new(prefix).join("var")),
        })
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
    use egui_kittest::kittest::{NodeT, Queryable};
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
        tool_sandbox: Option<ToolSandbox>,
        access: ProjectAccessView,
        role: Option<RoleProfileState>,
        role_busy: bool,
        editor: discord_form::Editor,
        forms: ProjectForms,
        requests: Requests,
        close: bool,
    }

    fn dialog(trust: TrustLevel) -> egui_kittest::Harness<'static, Dialog> {
        egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, state: &mut Dialog| {
                    settings(
                        ui,
                        "p",
                        Some(&state.access),
                        Panel {
                            role: state.role.as_ref(),
                            role_busy: state.role_busy,
                            editor: &mut state.editor,
                            connected: &[],
                            tool_sandbox: state.tool_sandbox,
                        },
                        &mut state.forms,
                        &mut state.requests,
                        &mut state.close,
                    );
                },
                Dialog {
                    tool_sandbox: None,
                    access: access(trust),
                    role: None,
                    role_busy: false,
                    editor: discord_form::Editor::default(),
                    forms: ProjectForms::default(),
                    requests: Requests::default(),
                    close: false,
                },
            )
    }

    // Given: paths inside, at, around and beside the Homebrew prefixes / When: checked for an overlap
    // Then: only those that share a subtree with a prefix overlap it, only those that share one with
    //       its var/ reach the services' data, and a relative path never overlaps
    #[test]
    fn a_directory_overlaps_a_homebrew_prefix_only_when_they_share_a_subtree() {
        let overlap = |prefix, reaches_var| {
            Some(HomebrewOverlap {
                prefix,
                reaches_var,
            })
        };
        assert_eq!(
            homebrew_overlap("/opt/homebrew/var/db"),
            overlap("/opt/homebrew", true)
        );
        assert_eq!(
            homebrew_overlap("/opt/homebrew"),
            overlap("/opt/homebrew", true)
        );
        assert_eq!(homebrew_overlap("/opt"), overlap("/opt/homebrew", true));
        assert_eq!(
            homebrew_overlap("/opt/homebrew/bin"),
            overlap("/opt/homebrew", false)
        );
        assert_eq!(
            homebrew_overlap("/usr/local/bin"),
            overlap("/usr/local", false)
        );
        assert_eq!(homebrew_overlap("/opt/homebrewery"), None);
        assert_eq!(homebrew_overlap("/Users/me/src"), None);
        assert_eq!(homebrew_overlap("opt/homebrew"), None);
    }

    // Given: a directory typed into the add form that lies inside the Homebrew prefix
    // When: the settings are drawn for a core with the macOS sandbox, and for one without it
    // Then: only the macOS sandbox's settings warn that the declaration overrides the prefix
    #[test]
    fn a_declaration_overlapping_the_homebrew_prefix_is_warned_about_with_the_macos_sandbox() {
        for (sandbox, warned) in [
            (Some(ToolSandbox::Seatbelt), true),
            (Some(ToolSandbox::Bubblewrap), false),
        ] {
            let mut harness = dialog(TrustLevel::Approved);
            harness.state_mut().tool_sandbox = sandbox;
            harness.state_mut().forms.directory = "/opt/homebrew/var".into();
            harness.run_steps(2);
            assert_eq!(
                harness
                    .query_by_label_contains("Overlaps the Homebrew prefix /opt/homebrew")
                    .is_some(),
                warned,
                "{sandbox:?}"
            );
        }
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
