//! The one filter of the Usage tab: what the Overview, the Analysis, the Request events and the Live view
//! count. It is chosen with `+ Filter`, shown as chips that each remove their condition,
//! and kept while the tab is switched. The conditions go to the core by id; a name is
//! only resolved here, for display.
use egui::Ui;
use workbench_protocol::{
    ids::ThreadId,
    namespaces::diagnostics::{THREAD_USAGE_DAYS, UsageFacets, UsageFilter},
};

use crate::core_client::cache::Cache;
use crate::theme::{icons, text::muted, tokens::R_PILL, widgets::accessible};

/// How many threads the thread picker offers (the most recently updated).
const THREAD_CHOICES: usize = 40;

/// What a condition is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Project,
    Thread,
    Model,
    Role,
    Purpose,
}

impl Kind {
    pub(super) const ALL: [Self; 5] = [
        Self::Project,
        Self::Thread,
        Self::Model,
        Self::Role,
        Self::Purpose,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::Project => "Project",
            Self::Thread => "Thread",
            Self::Model => "Model",
            Self::Role => "Agent role",
            Self::Purpose => "Purpose",
        }
    }
}

/// The condition of `kind` that `filter` holds, as text for a chip; `None` when it holds none.
pub(super) fn chip_text(filter: &UsageFilter, kind: Kind, cache: &Cache) -> Option<String> {
    let value = match kind {
        Kind::Project => filter.project.as_ref().map(|project| {
            cache
                .projects
                .get(project.as_str())
                .map_or_else(|| project.to_string(), |p| p.display_name.clone())
        }),
        Kind::Thread => filter.thread.as_ref().map(|thread| {
            cache
                .threads
                .get(thread.as_str())
                .map_or_else(|| thread.to_string(), |t| t.title.clone())
        }),
        Kind::Model => match (&filter.provider, &filter.model) {
            (Some(provider), Some(model)) => Some(format!("{provider} / {model}")),
            (Some(only), None) | (None, Some(only)) => Some(only.clone()),
            (None, None) => None,
        },
        Kind::Role => filter.role.clone(),
        Kind::Purpose => filter.purpose.clone(),
    }?;
    Some(format!("{}: {value}", kind.label()))
}

/// Removes the condition of `kind`.
pub(super) fn clear(filter: &mut UsageFilter, kind: Kind) {
    match kind {
        Kind::Project => filter.project = None,
        Kind::Thread => filter.thread = None,
        Kind::Model => {
            filter.provider = None;
            filter.model = None;
        }
        Kind::Role => filter.role = None,
        Kind::Purpose => filter.purpose = None,
    }
}

/// The threads of the cache, the most recently updated first, the selected one on top.
fn thread_choices<'a>(cache: &'a Cache, selected: Option<&ThreadId>) -> Vec<(&'a str, &'a str)> {
    let mut threads: Vec<_> = cache.threads.values().collect();
    threads.sort_by(|left, right| {
        let first =
            |thread: &&workbench_protocol::views::ThreadSummary| Some(&thread.id) == selected;
        first(right)
            .cmp(&first(left))
            .then_with(|| right.updated_at.cmp(&left.updated_at))
            .then_with(|| left.id.cmp(&right.id))
    });
    threads
        .into_iter()
        .take(THREAD_CHOICES)
        .map(|thread| (thread.id.as_str(), thread.title.as_str()))
        .collect()
}

/// The `+ Filter` menu and one chip per condition. Returns whether the filter changed.
pub(super) fn bar(
    ui: &mut Ui,
    filter: &mut UsageFilter,
    facets: &UsageFacets,
    cache: &Cache,
    selected_thread: Option<&ThreadId>,
) -> bool {
    let before = filter.clone();
    ui.horizontal_wrapped(|ui| {
        let menu = ui.menu_button(icons::with_icon(icons::PLUS, "Filter"), |ui| {
            menus(ui, filter, facets, cache, selected_thread);
        });
        accessible(&menu.response, "Add a usage filter");
        for kind in Kind::ALL {
            let Some(text) = chip_text(filter, kind, cache) else {
                continue;
            };
            let chip = ui.add(
                egui::Button::new(icons::with_icon(icons::X, &text))
                    .corner_radius(egui::CornerRadius::same(R_PILL)),
            );
            accessible(&chip, &format!("Remove filter {text}"));
            if chip.on_hover_text("Remove this filter").clicked() {
                clear(filter, kind);
            }
        }
        if !filter.is_empty() && ui.small_button("Clear all").clicked() {
            *filter = UsageFilter::default();
        }
    });
    *filter != before
}

fn menus(
    ui: &mut Ui,
    filter: &mut UsageFilter,
    facets: &UsageFacets,
    cache: &Cache,
    selected_thread: Option<&ThreadId>,
) {
    for kind in Kind::ALL {
        let submenu = ui.menu_button(kind.label(), |ui| {
            let mut chosen = false;
            match kind {
                Kind::Project => {
                    for id in &facets.projects {
                        let name = cache
                            .projects
                            .get(id.as_str())
                            .map_or_else(|| id.to_string(), |p| p.display_name.clone());
                        let selected = filter.project.as_ref() == Some(id);
                        if ui.selectable_label(selected, name).clicked() {
                            filter.project = Some(id.clone());
                            chosen = true;
                        }
                    }
                    none_note(ui, facets.projects.is_empty());
                }
                Kind::Thread => {
                    egui::ScrollArea::vertical()
                        .max_height(260.0)
                        .id_salt("usage-filter-threads")
                        .show(ui, |ui| {
                            for (id, title) in thread_choices(cache, selected_thread) {
                                let selected =
                                    filter.thread.as_ref().map(ThreadId::as_str) == Some(id);
                                let label = if Some(id) == selected_thread.map(ThreadId::as_str) {
                                    format!("{title} (this thread)")
                                } else {
                                    title.to_owned()
                                };
                                if ui.selectable_label(selected, label).clicked()
                                    && let Ok(thread) = ThreadId::new(id)
                                {
                                    filter.thread = Some(thread);
                                    chosen = true;
                                }
                            }
                        });
                    none_note(ui, cache.threads.is_empty());
                }
                Kind::Model => {
                    for model in &facets.models {
                        let selected = filter.provider.as_deref() == Some(&model.provider)
                            && filter.model.as_deref() == Some(&model.model);
                        let label = format!("{} / {}", model.provider, model.model);
                        if ui.selectable_label(selected, label).clicked() {
                            filter.provider = Some(model.provider.clone());
                            filter.model = Some(model.model.clone());
                            chosen = true;
                        }
                    }
                    none_note(ui, facets.models.is_empty());
                }
                Kind::Role => {
                    for role in &facets.roles {
                        if ui
                            .selectable_label(filter.role.as_ref() == Some(role), role)
                            .clicked()
                        {
                            filter.role = Some(role.clone());
                            chosen = true;
                        }
                    }
                    none_note(ui, facets.roles.is_empty());
                }
                Kind::Purpose => {
                    for purpose in &facets.purposes {
                        if ui
                            .selectable_label(filter.purpose.as_ref() == Some(purpose), purpose)
                            .clicked()
                        {
                            filter.purpose = Some(purpose.clone());
                            chosen = true;
                        }
                    }
                    none_note(ui, facets.purposes.is_empty());
                }
            }
            if chosen {
                ui.close();
            }
        });
        accessible(&submenu.response, kind.label());
    }
}

fn none_note(ui: &mut Ui, empty: bool) {
    if empty {
        ui.label(muted("Nothing to choose in this period."));
    }
}

/// What a filter leaves out that the reader should know, as a line under the chips. The
/// requests of rolled-up days keep no thread, and a thread's usage is the detail of the last
/// [`THREAD_USAGE_DAYS`] days, so a thread condition counts those retained requests only.
pub(super) fn thread_note(
    filter: &UsageFilter,
    rolled_up_excluded: u64,
    older_excluded: u64,
) -> Option<String> {
    filter.thread.as_ref()?;
    let mut parts = Vec::new();
    if older_excluded > 0 {
        parts.push(format!(
            "{older_excluded} retained requests older than that are left out."
        ));
    }
    if rolled_up_excluded > 0 {
        parts.push(format!(
            "{rolled_up_excluded} requests from rolled-up days cannot be attributed to a thread and are left out."
        ));
    }
    if parts.is_empty() {
        parts.push("Rolled-up days keep no thread.".to_owned());
    }
    Some(format!(
        "Thread filter counts retained requests of the last {THREAD_USAGE_DAYS} days only: {}",
        parts.join(" ")
    ))
}

/// What the filter does not apply to, for the views that show account-wide values.
pub(super) const ACCOUNT_WIDE_NOTE: &str =
    "Provider quotas and subscription windows are account-wide: the filter does not apply to them.";

/// What the Context view says when a filter is set: only the chart is narrowed.
pub(super) const CONTEXT_NOTE: &str =
    "Usage filters narrow only the request trend, not the saved context, window or measured size.";
