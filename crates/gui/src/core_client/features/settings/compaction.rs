//! The Compaction section of Model Settings: how long after the last request an idle
//! conversation is compacted, per provider and per model, and from how full its context is.
//!
//! The section exists only while the feature is on (the switch is in Features). Its values are
//! the idle compaction settings of the Features view; a save sends one `save_feature_settings`
//! that names the threshold and the rows that changed, so nothing else of the file is
//! touched. The Effective column is what the running rules would give for the draft, shown
//! beside the choice; the core's own resolution decides what is used.
use super::*;
use crate::theme::text::section;
use crate::theme::widgets::badge;
use egui::{ComboBox, DragValue, Grid};
use workbench_protocol::namespaces::settings::ModelKind;
use workbench_protocol::namespaces::settings::{
    FeatureSettingsPatch, FeatureSettingsView, IDLE_DELAY_MINUTES, IDLE_THRESHOLD_PERCENT,
    IdleCompactionFeature, IdleCompactionPatch, IdleDelayChange, IdleDelayChoice,
    SaveFeatureSettings,
};

/// Minutes a row starts with when it is made Custom and nothing is inherited.
const START_MINUTES: u32 = 4;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Inherit,
    Custom,
    Off,
}

/// One row as the screen edits it: the choice, and the minutes kept for when it is Custom.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Row {
    mode: Mode,
    minutes: u32,
}

impl Row {
    const INHERIT: Self = Self {
        mode: Mode::Inherit,
        minutes: START_MINUTES,
    };

    fn of(choice: IdleDelayChoice) -> Self {
        match choice {
            IdleDelayChoice::Inherit => Self::INHERIT,
            IdleDelayChoice::Minutes(minutes) => Self {
                mode: Mode::Custom,
                minutes,
            },
            IdleDelayChoice::Off => Self {
                mode: Mode::Off,
                ..Self::INHERIT
            },
        }
    }

    fn wire(self) -> IdleDelayChoice {
        match self.mode {
            Mode::Inherit => IdleDelayChoice::Inherit,
            Mode::Custom => IdleDelayChoice::Minutes(self.minutes),
            Mode::Off => IdleDelayChoice::Off,
        }
    }
}

#[derive(Clone, Default, PartialEq, Eq, Debug)]
struct ProviderRows {
    own: Option<Row>,
    models: BTreeMap<String, Row>,
}

/// What is being edited and the revision of the file it was made from.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct CompactionDraft {
    based_on: SettingsRevision,
    /// The saved values the draft was made from: what it is compared with to tell an edit from
    /// a file another client saved meanwhile.
    base: IdleCompactionFeature,
    threshold: u32,
    providers: BTreeMap<String, ProviderRows>,
}

impl CompactionDraft {
    fn of(view: &FeatureSettingsView) -> Self {
        let saved = &view.saved.idle_compaction;
        Self {
            based_on: view.revision.clone(),
            base: saved.clone(),
            threshold: saved.threshold_percent,
            providers: saved
                .providers
                .iter()
                .map(|entry| {
                    (
                        entry.profile.clone(),
                        ProviderRows {
                            own: Some(Row::of(entry.delay)),
                            models: entry
                                .models
                                .iter()
                                .map(|model| (model.model.clone(), Row::of(model.delay)))
                                .collect(),
                        },
                    )
                })
                .collect(),
        }
    }

    fn provider(&self, profile: &str) -> Row {
        self.providers
            .get(profile)
            .and_then(|rows| rows.own)
            .unwrap_or(Row::INHERIT)
    }

    fn model(&self, profile: &str, model: &str) -> Row {
        self.providers
            .get(profile)
            .and_then(|rows| rows.models.get(model))
            .copied()
            .unwrap_or(Row::INHERIT)
    }

    /// What differs from `saved`, as one patch (no `enabled`: that switch is Features').
    fn patch(&self, saved: &IdleCompactionFeature) -> IdleCompactionPatch {
        let mut delays = Vec::new();
        let saved_provider = |profile: &str| {
            saved
                .providers
                .iter()
                .find(|entry| entry.profile == profile)
        };
        for (profile, rows) in &self.providers {
            let was = saved_provider(profile);
            let was_own = was.map_or(IdleDelayChoice::Inherit, |entry| entry.delay);
            let own = rows.own.unwrap_or(Row::INHERIT).wire();
            if own != was_own {
                delays.push(IdleDelayChange {
                    profile: profile.clone(),
                    model: None,
                    delay: own,
                });
            }
            for (model, row) in &rows.models {
                let was_model = was
                    .and_then(|entry| entry.models.iter().find(|m| &m.model == model))
                    .map_or(IdleDelayChoice::Inherit, |m| m.delay);
                if row.wire() != was_model {
                    delays.push(IdleDelayChange {
                        profile: profile.clone(),
                        model: Some(model.clone()),
                        delay: row.wire(),
                    });
                }
            }
        }
        IdleCompactionPatch {
            enabled: None,
            threshold_percent: (self.threshold != saved.threshold_percent)
                .then_some(self.threshold),
            delays,
        }
    }

    /// Whether anything was typed since the draft was made, whatever the file says now.
    fn edited(&self) -> bool {
        self.changes(&self.base) > 0
    }

    fn changes(&self, saved: &IdleCompactionFeature) -> usize {
        let patch = self.patch(saved);
        patch.delays.len() + usize::from(patch.threshold_percent.is_some())
    }
}

#[derive(Default)]
pub(super) struct CompactionSection {
    draft: Option<CompactionDraft>,
    /// The running save: the draft is not edited and not saved again meanwhile.
    saving: Option<OperationId>,
    /// The providers whose models are listed.
    open: BTreeSet<String>,
}

/// The minutes a row is worth, from the row above it: `None` is off.
fn inherited(default_minutes: Option<u32>, provider: Row) -> Option<u32> {
    match provider.mode {
        Mode::Custom => Some(provider.minutes),
        Mode::Off => None,
        Mode::Inherit => default_minutes,
    }
}

fn effective(own: Row, above: Option<u32>) -> Option<u32> {
    match own.mode {
        Mode::Custom => Some(own.minutes),
        Mode::Off => None,
        Mode::Inherit => above,
    }
}

fn minutes_text(minutes: Option<u32>) -> String {
    minutes.map_or_else(|| "off".to_owned(), |minutes| format!("{minutes}m"))
}

fn inherit_text(above: Option<u32>) -> String {
    match above {
        Some(minutes) => format!("Inherit ({minutes} min)"),
        None => "Inherit (off)".to_owned(),
    }
}

/// The choice, and the minutes when it is Custom. Returns whether the row changed.
fn row_editor(
    ui: &mut egui::Ui,
    id: egui::Id,
    label: &str,
    row: &mut Row,
    above: Option<u32>,
) -> bool {
    let before = *row;
    let selected = match row.mode {
        Mode::Inherit => inherit_text(above),
        Mode::Custom => "Custom".to_owned(),
        Mode::Off => "Off".to_owned(),
    };
    ui.horizontal(|ui| {
        let combo = ComboBox::from_id_salt(id)
            .selected_text(selected)
            .width(150.0)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut row.mode, Mode::Inherit, inherit_text(above));
                ui.selectable_value(&mut row.mode, Mode::Custom, "Custom");
                ui.selectable_value(&mut row.mode, Mode::Off, "Off");
            });
        super::rows::named_combo(&combo.response, &format!("{label} idle compaction"));
        if before.mode != Mode::Custom && row.mode == Mode::Custom {
            row.minutes = above.unwrap_or(START_MINUTES);
        }
        if row.mode == Mode::Custom {
            let minutes = ui.add(
                DragValue::new(&mut row.minutes)
                    .range(IDLE_DELAY_MINUTES)
                    .suffix(" min"),
            );
            accessible(&minutes, &format!("{label} minutes"));
        }
    });
    *row != before
}

impl SettingsFeature {
    /// The Features view the section reads, while the feature is on.
    fn compaction_view(&self) -> Option<&FeatureSettingsView> {
        self.features
            .view
            .as_ref()
            .filter(|view| view.problem.is_none() && view.saved.idle_compaction.enabled)
    }

    /// Whether Model Settings offers the Compaction section: the feature is on in the saved
    /// settings.
    pub(super) fn compaction_available(&self) -> bool {
        self.compaction_view().is_some()
    }

    pub(super) fn modal_tabs(&self) -> &'static [SettingsTab] {
        if self.compaction_available() {
            &SettingsTab::WITH_COMPACTION
        } else {
            &SettingsTab::ALL
        }
    }

    pub(super) fn compaction_dirty(&self) -> bool {
        self.compaction
            .draft
            .as_ref()
            .is_some_and(CompactionDraft::edited)
    }

    /// Keeps the draft in step with the view: seeded when there is none, replaced by a newer
    /// file while nothing is edited, and dropped (with the section) when the feature is turned
    /// off. A draft is never saved from here.
    pub(super) fn compaction_sync(&mut self) {
        let Some(view) = self.compaction_view().cloned() else {
            if self.features.view.is_some() {
                self.compaction.draft = None;
                if self.modal_tab() == Some(SettingsTab::Compaction)
                    && let Some(modal) = &mut self.modal
                {
                    modal.select(SettingsTab::Providers);
                }
            }
            return;
        };
        let dirty = self.compaction_dirty();
        let stale = self
            .compaction
            .draft
            .as_ref()
            .is_some_and(|draft| draft.based_on != view.revision);
        if self.compaction.draft.is_none() || (stale && !dirty && self.compaction.saving.is_none())
        {
            self.compaction.draft = Some(CompactionDraft::of(&view));
        }
    }

    fn compaction_conflict(&self) -> bool {
        match (&self.compaction.draft, &self.features.view) {
            (Some(draft), Some(view)) => draft.based_on != view.revision,
            _ => false,
        }
    }

    /// What the footer shows and offers while the Compaction section is open.
    pub(super) fn compaction_footer(&self) -> Option<modal::FooterState> {
        let (draft, view) = (self.compaction.draft.as_ref()?, self.compaction_view()?);
        let changes = draft.changes(&view.saved.idle_compaction);
        let conflict = self.compaction_conflict();
        Some(modal::FooterState {
            save_label: "Save compaction",
            summary: (changes > 0).then(|| {
                format!(
                    "Unsaved changes: {changes} setting{}",
                    if changes == 1 { "" } else { "s" }
                )
            }),
            can_save: changes > 0 && !conflict && self.compaction.saving.is_none(),
            can_discard: changes > 0,
            why_not: (changes > 0 && conflict)
                .then_some("Changed elsewhere: discard these edits to use the saved settings"),
        })
    }

    /// The modal closes: the draft goes unless a save is running, which answers to it.
    pub(super) fn compaction_close(&mut self) {
        if self.compaction.saving.is_none() {
            self.compaction.draft = None;
        }
    }

    pub(super) fn compaction_discard(&mut self) {
        if self.compaction.saving.is_some() {
            return;
        }
        self.compaction.draft = self.compaction_view().map(CompactionDraft::of);
    }

    pub(super) fn compaction_save(&mut self, ctx: &mut FeatureContext<'_>) {
        let (Some(draft), Some(view)) = (&self.compaction.draft, self.compaction_view()) else {
            return;
        };
        if self.compaction.saving.is_some() || draft.based_on != view.revision {
            return;
        }
        let changes = draft.patch(&view.saved.idle_compaction);
        if changes.enabled.is_none()
            && changes.threshold_percent.is_none()
            && changes.delays.is_empty()
        {
            return;
        }
        let operation_id = new_operation();
        let expected_revision = draft.based_on.clone();
        self.compaction.saving = Some(operation_id.clone());
        self.status.clear();
        self.send(
            ctx,
            SettingsCommand::SaveFeatureSettings(SaveFeatureSettings {
                operation_id,
                expected_revision,
                changes: FeatureSettingsPatch {
                    idle_compaction: Some(changes),
                    ..FeatureSettingsPatch::default()
                },
            }),
        );
    }

    /// The end of the section's own save. The view is read again whatever happened.
    pub(super) fn compaction_save_ended(
        &mut self,
        id: &OperationId,
        state: OperationState,
        message: Option<String>,
    ) -> bool {
        if self.compaction.saving.as_ref() != Some(id) {
            return false;
        }
        self.compaction.saving = None;
        self.features.changed_elsewhere();
        self.status = match state {
            OperationState::Ready => {
                self.compaction.draft = None;
                message.unwrap_or_else(|| "Compaction settings saved.".to_owned())
            }
            OperationState::Failed { code } => match message {
                Some(message) if code != ErrorCode::StaleRevision => {
                    format!("{} {message}", failure_label(code))
                }
                _ => failure_label(code).to_owned(),
            },
            OperationState::Cancelled { .. } => {
                "The save did not run because of a restart or shutdown.".to_owned()
            }
            OperationState::Pending => String::new(),
        };
        true
    }

    /// A save that did not reach the core, or whose outcome was lost.
    pub(super) fn compaction_save_dropped(
        &mut self,
        id: &OperationId,
        note: Option<String>,
    ) -> bool {
        if self.compaction.saving.as_ref() != Some(id) {
            return false;
        }
        self.compaction.saving = None;
        self.features.changed_elsewhere();
        if let Some(note) = note {
            self.status = note;
        }
        true
    }

    pub(super) fn compaction_body(&mut self, ui: &mut egui::Ui, busy: bool) {
        let Some(view) = self.compaction_view().cloned() else {
            ui.label("Loading settings…");
            return;
        };
        let Some(snapshot) = self.snapshot.clone() else {
            ui.label("Loading settings…");
            return;
        };
        let Some(draft) = &mut self.compaction.draft else {
            ui.label("Loading settings…");
            return;
        };
        let open = &mut self.compaction.open;
        let editable = !busy && draft.based_on == view.revision;
        ui.add_enabled_ui(editable, |ui| {
            threshold_row(ui, draft, view.saved.idle_compaction.compaction_enabled);
            ui.add_space(SP_3);
            ui.horizontal(|ui| {
                ui.label(section("WAIT BEFORE COMPACTING".to_owned()));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(muted("Models inherit their provider unless overridden"));
                });
            });
            ui.label(muted(
                "Counted from the last request. A conversation is compacted only while it waits for input, and not before it has been idle for a minute.",
            ));
            ui.add_space(SP_1);
            table(ui, draft, open, &snapshot.providers, &view);
        });
    }
}

fn threshold_row(ui: &mut egui::Ui, draft: &mut CompactionDraft, compaction_enabled: bool) {
    soft_frame(palette().SURFACE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.label("Compact idle threads using at least");
            let value = ui.add(
                DragValue::new(&mut draft.threshold)
                    .range(IDLE_THRESHOLD_PERCENT)
                    .suffix(" %"),
            );
            accessible(&value, "Idle compaction threshold");
            ui.label(muted("of the context window"));
        });
        if !compaction_enabled {
            ui.label(muted(icons::with_icon(
                icons::INFO,
                "Compaction is turned off in the settings file (compaction.enabled), so nothing is compacted whatever is set here.",
            )));
        }
    });
}

fn table(
    ui: &mut egui::Ui,
    draft: &mut CompactionDraft,
    open: &mut BTreeSet<String>,
    providers: &[ProviderView],
    view: &FeatureSettingsView,
) {
    let default_of = |profile: &str| {
        view.idle_defaults
            .iter()
            .find(|entry| entry.profile == profile)
            .and_then(|entry| entry.default_minutes)
    };
    Grid::new("idle-compaction-table")
        .num_columns(3)
        .spacing(egui::vec2(SP_4, SP_2))
        .min_col_width(80.0)
        .show(ui, |ui| {
            ui.label(muted("Provider / model"));
            ui.label(muted("Idle compact"));
            ui.label(muted("Effective"));
            ui.end_row();
            for provider in providers {
                provider_rows(
                    ui,
                    draft,
                    open,
                    provider,
                    default_of(&provider.name),
                    view.saved.idle_compaction.compaction_enabled,
                );
            }
        });
}

fn provider_rows(
    ui: &mut egui::Ui,
    draft: &mut CompactionDraft,
    open: &mut BTreeSet<String>,
    provider: &ProviderView,
    default_minutes: Option<u32>,
    compaction_enabled: bool,
) {
    let profile = provider.name.as_str();
    // The choices stay as they are; what takes effect is nothing while compaction is off.
    let effective_text =
        |minutes: Option<u32>| minutes_text(minutes.filter(|_| compaction_enabled));
    let expanded = open.contains(profile);
    let mut own = draft.provider(profile);
    let models: Vec<String> = {
        let mut ids: BTreeSet<String> = provider
            .models
            .iter()
            .filter(|model| model.kind == ModelKind::Chat)
            .map(|model| model.id.clone())
            .collect();
        if let Some(rows) = draft.providers.get(profile) {
            ids.extend(rows.models.keys().cloned());
        }
        ids.into_iter().collect()
    };
    let overridden = models
        .iter()
        .filter(|model| draft.model(profile, model).mode != Mode::Inherit)
        .count();
    ui.horizontal(|ui| {
        let caret = if expanded {
            icons::CARET_DOWN
        } else {
            icons::CARET_RIGHT
        };
        let toggle = ui.add(egui::Button::new(caret).frame(false));
        accessible(&toggle, &format!("{profile} models"));
        if toggle.clicked() {
            if expanded {
                open.remove(profile);
            } else {
                open.insert(profile.to_owned());
            }
        }
        ui.vertical(|ui| {
            ui.label(medium(profile));
            ui.horizontal(|ui| {
                ui.label(
                    muted(format!(
                        "{} · {} model{}",
                        provider_kind_label(provider.kind),
                        models.len(),
                        if models.len() == 1 { "" } else { "s" }
                    ))
                    .size(FONT_SMALL),
                );
                if overridden > 0 {
                    ui.label(
                        egui::RichText::new(format!("{overridden} overridden"))
                            .size(FONT_SMALL)
                            .color(palette().INFO),
                    );
                }
            });
        });
    });
    let changed = row_editor(
        ui,
        egui::Id::unique(("idle-provider", profile)),
        profile,
        &mut own,
        default_minutes,
    );
    if changed {
        draft.providers.entry(profile.to_owned()).or_default().own = Some(own);
    }
    let above = inherited(default_minutes, own);
    ui.label(medium(effective_text(effective(own, default_minutes))));
    ui.end_row();
    if !expanded {
        return;
    }
    for model in &models {
        let mut row = draft.model(profile, model);
        ui.horizontal(|ui| {
            ui.add_space(SP_4);
            ui.label(egui::RichText::new(model).monospace().size(FONT_SMALL));
        });
        let changed = row_editor(
            ui,
            egui::Id::unique(("idle-model", profile, model)),
            model,
            &mut row,
            above,
        );
        if changed {
            draft
                .providers
                .entry(profile.to_owned())
                .or_default()
                .models
                .insert(model.clone(), row);
        }
        let text = effective_text(effective(row, above));
        if row.mode == Mode::Inherit {
            ui.label(muted(text));
        } else {
            ui.horizontal(|ui| {
                ui.label(medium(text));
                badge(ui, "Override", palette().INFO, palette().SURFACE);
            });
        }
        ui.end_row();
    }
}

#[cfg(test)]
mod tests;
