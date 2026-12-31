//! "Generate from models.dev…" of the Routing section (#1989): the core proposes routes, the
//! person selects some of them, and only those are added.
//!
//! The panel holds no route text: the add names the routes of the preview the core keeps.
use crate::theme::{
    icons,
    text::{medium, muted},
    tokens::*,
    widgets::{ghost, primary_icon_button, reason_label},
};
use std::collections::BTreeSet;
use workbench_protocol::{
    ids::OperationId,
    namespaces::settings::{
        GeneratedRoute, GeneratedRouteCounts, GeneratedRoutePreview, PrepareGeneratedRoutes,
        SettingsCommand, SettingsRevision,
    },
};

pub(super) const CHANGED: &str = "The settings changed. Generate the routes again.";

enum Step {
    /// Clicked; the command is not sent yet.
    Wanted(SettingsRevision),
    Preparing(OperationId),
    /// The preview is to be read; `asked`: the query is on its way.
    Reading {
        id: OperationId,
        asked: bool,
    },
    Choosing {
        preview: Box<GeneratedRoutePreview>,
        chosen: BTreeSet<String>,
    },
    Failed(String),
}

pub(super) struct Generation {
    /// The role profile the routes are for; `None` is `default`.
    profile: Option<String>,
    step: Step,
}

pub(super) enum GenerationAction {
    Close,
    Again,
    Add {
        prepare_id: OperationId,
        revision: SettingsRevision,
        names: Vec<String>,
    },
}

impl Generation {
    pub(super) fn new(profile: Option<String>, revision: SettingsRevision) -> Self {
        Self {
            profile,
            step: Step::Wanted(revision),
        }
    }

    /// The command to send for a panel that was just opened.
    pub(super) fn command(&mut self, operation_id: OperationId) -> Option<SettingsCommand> {
        let Step::Wanted(revision) = &self.step else {
            return None;
        };
        let command = PrepareGeneratedRoutes {
            operation_id: operation_id.clone(),
            expected_revision: revision.clone(),
            profile: self.profile.clone(),
        };
        self.step = Step::Preparing(operation_id);
        Some(SettingsCommand::PrepareGeneratedRoutes(command))
    }

    /// The preparing operation `id` ended; `failure` is why it proposes nothing.
    pub(super) fn ended(&mut self, id: &OperationId, failure: Option<String>) {
        if !matches!(&self.step, Step::Preparing(held) if held == id) {
            return;
        }
        self.step = match failure {
            None => Step::Reading {
                id: id.clone(),
                asked: false,
            },
            Some(reason) => Step::Failed(reason),
        };
    }

    /// The preview to ask the core for now.
    pub(super) fn take_read(&mut self) -> Option<OperationId> {
        match &mut self.step {
            Step::Reading { id, asked } if !*asked => {
                *asked = true;
                Some(id.clone())
            }
            _ => None,
        }
    }

    /// The read of the old connection is not answered: ask again.
    pub(super) fn reconnected(&mut self) {
        if let Step::Reading { asked, .. } = &mut self.step {
            *asked = false;
        }
    }

    pub(super) fn arrived(
        &mut self,
        asked_for: &OperationId,
        result: Result<GeneratedRoutePreview, String>,
    ) {
        if !matches!(&self.step, Step::Reading { id, .. } if id == asked_for) {
            return;
        }
        self.step = match result {
            Ok(preview) if &preview.prepare_id == asked_for && preview.profile == self.profile => {
                Step::Choosing {
                    preview: Box::new(preview),
                    chosen: BTreeSet::new(),
                }
            }
            Ok(_) => Step::Failed(CHANGED.into()),
            Err(reason) => Step::Failed(reason),
        };
    }

    /// The panel in place of the route cards. `revision`: of the file the screen shows.
    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        revision: &SettingsRevision,
        editable: bool,
        height: f32,
    ) -> Option<GenerationAction> {
        let mut action = None;
        ui.horizontal(|ui| {
            ui.label(medium("Routes from models.dev"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(ghost("Back to routes")).clicked() {
                    action = Some(GenerationAction::Close);
                }
            });
        });
        ui.label(muted(
            "Each route pools one model across providers. Only the routes you select are added; \
             existing routes are not changed.",
        ));
        match &mut self.step {
            Step::Wanted(_) | Step::Preparing(_) | Step::Reading { .. } => {
                ui.label(muted("Looking for routes…"));
            }
            Step::Failed(reason) => {
                reason_label(ui, palette().ERROR_FG, reason.as_str());
                if ui.button("Try again").clicked() {
                    action = Some(GenerationAction::Again);
                }
            }
            Step::Choosing { preview, .. } if &preview.revision != revision => {
                reason_label(ui, palette().WARNING_FG, CHANGED);
                if ui.button("Try again").clicked() {
                    action = Some(GenerationAction::Again);
                }
            }
            Step::Choosing { preview, chosen } => {
                let used = ui.min_rect().height();
                action = choose(ui, preview, chosen, editable, height - used).or(action);
            }
        }
        action
    }
}

fn choose(
    ui: &mut egui::Ui,
    preview: &GeneratedRoutePreview,
    chosen: &mut BTreeSet<String>,
    editable: bool,
    height: f32,
) -> Option<GenerationAction> {
    let mut action = None;
    if preview.proposals.is_empty() {
        ui.label("No new route to propose.");
    } else {
        ui.horizontal(|ui| {
            if ui.add(ghost("Select all")).clicked() {
                chosen.extend(preview.proposals.iter().map(|route| route.name.clone()));
            }
            if ui.add(ghost("Clear selection")).clicked() {
                chosen.clear();
            }
        });
    }
    // The list leaves room for the two lines under it.
    let list = (height - ROW_DENSE * 3.0).max(ROW_DENSE * 3.0);
    egui::ScrollArea::vertical()
        .id_salt("generated-routes")
        .auto_shrink([false, true])
        .max_height(list)
        .show(ui, |ui| {
            for route in &preview.proposals {
                proposal(ui, route, chosen);
            }
        });
    if let Some(line) = not_proposed(&preview.not_proposed) {
        ui.label(muted(line));
    }
    let count = chosen.len();
    let label = if count == 1 {
        "Add 1 route".to_owned()
    } else {
        format!("Add {count} routes")
    };
    let add = ui
        .add_enabled_ui(editable && count > 0, |ui| {
            primary_icon_button(ui, icons::PLUS, &label)
        })
        .inner;
    if add.clicked() {
        action = Some(GenerationAction::Add {
            prepare_id: preview.prepare_id.clone(),
            revision: preview.revision.clone(),
            names: chosen.iter().cloned().collect(),
        });
    }
    action
}

fn proposal(ui: &mut egui::Ui, route: &GeneratedRoute, chosen: &mut BTreeSet<String>) {
    let mut selected = chosen.contains(&route.name);
    if ui.checkbox(&mut selected, &route.name).changed() {
        if selected {
            chosen.insert(route.name.clone());
        } else {
            chosen.remove(&route.name);
        }
    }
    let members: Vec<String> = route
        .candidates
        .iter()
        .map(|candidate| {
            format!(
                "{} · {}",
                candidate.provider_profile,
                candidate.model.as_deref().unwrap_or("default model")
            )
        })
        .collect();
    ui.indent(("generated-route", &route.name), |ui| {
        ui.label(muted(members.join(", ")));
    });
}

/// What the grouping found and does not offer, by why.
fn not_proposed(counts: &GeneratedRouteCounts) -> Option<String> {
    let parts: Vec<String> = [
        (counts.already_grouped, "already pooled by a route"),
        (counts.name_conflict, "with a name in use"),
        (
            counts.several_models_match,
            "where a provider has several matching models",
        ),
        (counts.undisplayable, "with a name that cannot be shown"),
        (counts.over_limit, "over the size limits"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, why)| format!("{count} {why}"))
    .collect();
    (!parts.is_empty()).then(|| format!("Not proposed: {}", parts.join(" · ")))
}
