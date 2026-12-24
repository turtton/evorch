//! The run_js card (ADR 0039): the switch and the roles and categories the tool is offered to.
//!
//! The scopes a screen lists are a set of ticks. A save sends the saved scopes the screen does
//! not list (internal categories, roles without the capability, empty entries) unchanged and in
//! their order, followed by the newly ticked ones, so editing this card never loses what only
//! the Config file can say. Where the core never runs run_js (Windows) the card is read only.
use super::*;
use std::collections::BTreeSet;
use workbench_protocol::namespaces::settings::{
    MAX_RUN_JS_SCOPES, RunJsFeature, RunJsOptions, RunJsPatch,
};

const SUMMARY: &str = "Let agents run JavaScript that calls their tools";
const ABOUT: &str = "JavaScript runs in its own sandboxed process with no access to the workspace or the network; it reaches files and commands only through the role's tools, under the same permissions and path limits. New runs follow this setting; a run that already started keeps its tool list, even across a restart, and its run_js calls are refused while run_js is off for it.";
const OFFERED_ABOUT: &str =
    "Where run_js is offered. A whole role covers all of its categories and its runs without one.";
const UNAVAILABLE: &str = "Not available on Windows";
const UNAVAILABLE_BADGE: &str = "Unavailable on Windows";
const IGNORED_NOTE: &str = "On in Config file, but ignored on Windows.";
const NONE_TICKED: &str = "No role is selected in this list.";
const TOO_MANY: &str = "Too many scopes in Config file. Uncheck one first.";
const CATEGORY_INDENT: f32 = SP_4;

/// The ticks of the listed scopes, and how many saved scopes the list does not show.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct RunJsSelection {
    /// `role`, then `role:category` for each of its categories, in list order.
    listed: Vec<String>,
    /// The listed scopes that are on.
    ticked: BTreeSet<String>,
    /// Saved scopes that are not in `listed`, counting each entry (a repeat counts again).
    unlisted: usize,
}

impl RunJsSelection {
    pub(super) fn of(saved: &[String], options: &RunJsOptions) -> Self {
        let mut listed = Vec::new();
        for role in &options.roles {
            listed.push(role.role.clone());
            listed.extend(
                role.categories
                    .iter()
                    .map(|category| format!("{}:{category}", role.role)),
            );
        }
        let ticked = listed
            .iter()
            .filter(|scope| saved.contains(scope))
            .cloned()
            .collect();
        let unlisted = saved.iter().filter(|s| !listed.contains(s)).count();
        Self {
            listed,
            ticked,
            unlisted,
        }
    }

    fn ticked(&self, scope: &str) -> bool {
        self.ticked.contains(scope)
    }

    fn set(&mut self, scope: &str, on: bool) {
        if !on {
            self.ticked.remove(scope);
        } else if self.listed.iter().any(|listed| listed == scope) {
            self.ticked.insert(scope.to_owned());
        }
    }

    /// Whether a saved scope stays in what a save sends: it is not listed, or it is still on.
    fn keeps(&self, scope: &String) -> bool {
        !self.listed.contains(scope) || self.ticked.contains(scope)
    }

    /// The scopes to save: the saved ones that are not listed or are still ticked, in their
    /// order, then the newly ticked ones in list order. Nothing is cut or de-duplicated.
    pub(super) fn scopes(&self, saved: &[String]) -> Vec<String> {
        let mut scopes: Vec<String> = saved
            .iter()
            .filter(|scope| self.keeps(scope))
            .cloned()
            .collect();
        scopes.extend(self.added(saved).cloned());
        scopes
    }

    /// The listed scopes that are on and that the saved ones do not hold.
    fn added<'a>(&'a self, saved: &'a [String]) -> impl Iterator<Item = &'a String> {
        self.listed
            .iter()
            .filter(move |scope| self.ticked.contains(*scope) && !saved.contains(scope))
    }

    /// How many scopes `scopes(saved)` holds, without building them.
    fn len(&self, saved: &[String]) -> usize {
        saved.iter().filter(|scope| self.keeps(scope)).count() + self.added(saved).count()
    }

    /// Whether ticking `scope` keeps what a save would send within the wire bound. A scope that
    /// is on can always be turned off. `len` is `self.len(saved)`.
    fn can_tick(&self, scope: &str, saved: &[String], len: usize) -> bool {
        if self.ticked(scope) {
            return true;
        }
        let back = saved.iter().filter(|held| *held == scope).count().max(1);
        len + back <= MAX_RUN_JS_SCOPES
    }

    /// The one line shown while the list is closed.
    pub(super) fn summary(&self, options: &RunJsOptions) -> String {
        let mut parts = Vec::new();
        for role in &options.roles {
            let name = role_name(&role.role);
            if self.ticked(&role.role) {
                parts.push(format!("{name} (all)"));
                continue;
            }
            let categories: Vec<&str> = role
                .categories
                .iter()
                .filter(|category| self.ticked(&format!("{}:{category}", role.role)))
                .map(String::as_str)
                .collect();
            if !categories.is_empty() {
                parts.push(format!("{name}: {}", categories.join(", ")));
            }
        }
        if self.unlisted > 0 {
            parts.push(format!("+{} in Config file", self.unlisted));
        }
        if parts.is_empty() {
            "None".to_owned()
        } else {
            parts.join(" \u{b7} ")
        }
    }

    pub(super) fn none_listed_ticked(&self) -> bool {
        self.ticked.is_empty()
    }
}

fn role_name(key: &str) -> &str {
    match key {
        "worker" => "Worker",
        "reviewer" => "Reviewer",
        "explorer" => "Explorer",
        "web_researcher" => "Web researcher",
        "planner" => "Planner",
        "advisor" => "Advisor",
        other => other,
    }
}

/// The run_js card as it is edited. `selection` is `None` when the view did not carry the saved
/// scopes (too many to carry): a save then sends none.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct RunJsDraft {
    pub(super) enabled: bool,
    pub(super) selection: Option<RunJsSelection>,
}

impl RunJsDraft {
    /// `None` where this core never runs run_js: there is nothing to edit or send.
    pub(super) fn of(saved: &RunJsFeature, options: &RunJsOptions) -> Option<Self> {
        options.available.then(|| Self {
            enabled: saved.enabled,
            selection: saved
                .scopes
                .as_deref()
                .map(|scopes| RunJsSelection::of(scopes, options)),
        })
    }

    /// Only the keys that differ from `saved`.
    pub(super) fn patch(&self, saved: &RunJsFeature) -> Option<RunJsPatch> {
        let scopes =
            self.selection
                .as_ref()
                .zip(saved.scopes.as_ref())
                .and_then(|(selection, held)| {
                    let wanted = selection.scopes(held);
                    (wanted != *held).then_some(wanted)
                });
        let patch = RunJsPatch {
            enabled: (self.enabled != saved.enabled).then_some(self.enabled),
            scopes,
        };
        (!patch.is_empty()).then_some(patch)
    }

    /// The switch, if it changed, and each listed scope whose tick changed.
    pub(super) fn changes(&self, saved: &RunJsFeature) -> usize {
        let ticks = match (&self.selection, &saved.scopes) {
            (Some(selection), Some(held)) => selection
                .listed
                .iter()
                .filter(|scope| selection.ticked(scope) != held.contains(scope))
                .count(),
            _ => 0,
        };
        usize::from(self.enabled != saved.enabled) + ticks
    }
}

/// The card, between Agent web tools and Agent browser.
pub(super) fn run_js_card(
    ui: &mut egui::Ui,
    view: &FeatureSettingsView,
    options: &mut FeatureOptions,
    (restart, editable): (bool, bool),
    action: &mut Option<Action>,
) {
    let saved = &view.saved.run_js;
    let offers = &view.run_js;
    let title = (icons::CODE, "run_js (experimental)");
    let expanded = &mut options.run_js_expanded;
    if !offers.available {
        let mut off = false;
        // Read only: what the file holds, with the way to change it.
        let mut shown = saved
            .scopes
            .as_deref()
            .map(|scopes| RunJsSelection::of(scopes, offers));
        card_with(
            ui,
            title,
            Chip::Unavailable(UNAVAILABLE_BADGE),
            (SUMMARY, UNAVAILABLE),
            Some((&mut off, Some(UNAVAILABLE))),
            editable,
            |ui| {
                ui.label(muted(UNAVAILABLE));
                if saved.enabled
                    && line_with_button(ui, muted(IGNORED_NOTE), open_config_button).clicked()
                {
                    *action = Some(Action::OpenConfigFile);
                }
                offered_to(ui, (offers, saved), shown.as_mut(), false, expanded, action);
            },
        );
        return;
    }
    let Some(run_js) = options
        .draft
        .as_mut()
        .and_then(|draft| draft.run_js.as_mut())
    else {
        return;
    };
    let on = run_js.enabled;
    let mut enabled = on;
    let selection = &mut run_js.selection;
    card_with(
        ui,
        title,
        if restart {
            Chip::Restart
        } else {
            Chip::Applies
        },
        (SUMMARY, ABOUT),
        Some((&mut enabled, None)),
        editable,
        |ui| {
            offered_to(
                ui,
                (offers, saved),
                selection.as_mut(),
                on,
                expanded,
                action,
            )
        },
    );
    run_js.enabled = enabled;
    if on && !enabled {
        *expanded = false;
    }
}

/// The "Offered to" part of the card: a heading that opens the list, and under it the warning
/// for a list with nothing ticked. `live` is whether the list can be edited now (the switch is
/// on on a core that runs run_js).
fn offered_to(
    ui: &mut egui::Ui,
    (offers, saved): (&RunJsOptions, &RunJsFeature),
    selection: Option<&mut RunJsSelection>,
    live: bool,
    expanded: &mut bool,
    action: &mut Option<Action>,
) {
    let summary = match &selection {
        Some(selection) => selection.summary(offers),
        None => format!("{} scopes in Config file", saved.scopes_count),
    };
    ui.horizontal(|ui| {
        let arrow = if *expanded {
            icons::CARET_DOWN
        } else {
            icons::CARET_RIGHT
        };
        let mut head = egui::RichText::new(icons::with_icon(arrow, "Offered to"));
        if !live {
            head = head.color(palette().TEXT_MUTED);
        }
        let toggle = ui.add(egui::Button::new(head).frame(false));
        accessible(&toggle, "Offered to");
        if toggle.clicked() {
            *expanded = !*expanded;
        }
        info_mark(ui, "About Offered to", OFFERED_ABOUT);
        if !*expanded {
            ui.add(egui::Label::new(muted(&summary)).truncate())
                .on_hover_text(&summary);
        }
    });
    let Some(selection) = selection else {
        if *expanded && line_with_button(ui, muted(&summary), open_config_button).clicked() {
            *action = Some(Action::OpenConfigFile);
        }
        return;
    };
    if live && selection.none_listed_ticked() {
        ui.label(
            egui::RichText::new(icons::with_icon(icons::WARNING, NONE_TICKED))
                .color(palette().WARNING_FG),
        );
    }
    if !*expanded {
        return;
    }
    let held = saved.scopes.as_deref().unwrap_or(&[]);
    let len = selection.len(held);
    ui.add_enabled_ui(live, |ui| {
        for role in &offers.roles {
            let name = role_name(&role.role);
            tick(ui, selection, (&role.role, name, name), (held, len));
            let whole = selection.ticked(&role.role);
            ui.horizontal_wrapped(|ui| {
                ui.add_space(CATEGORY_INDENT);
                for category in &role.categories {
                    let label = format!("{name}: {category}");
                    if whole {
                        let mut covered = true;
                        let response = ui.add_enabled(
                            false,
                            egui::Checkbox::new(&mut covered, category.as_str()),
                        );
                        named(&response, true, &label);
                    } else {
                        let scope = format!("{}:{category}", role.role);
                        tick(ui, selection, (&scope, category, &label), (held, len));
                    }
                }
            });
        }
    });
}

/// One checkbox of the list: `(scope, shown text, accessible name)`. A scope that cannot be
/// ticked without going over the wire bound is disabled, with the reason on hover.
fn tick(
    ui: &mut egui::Ui,
    selection: &mut RunJsSelection,
    (scope, text, name): (&str, &str, &str),
    (held, len): (&[String], usize),
) {
    let mut on = selection.ticked(scope);
    let allowed = selection.can_tick(scope, held, len);
    let response = ui.add_enabled(allowed, egui::Checkbox::new(&mut on, text));
    named(&response, on, name);
    if response.changed() {
        selection.set(scope, on);
    }
    if !allowed {
        response.on_disabled_hover_text(TOO_MANY);
    }
}

fn named(response: &egui::Response, on: bool, name: &str) {
    let enabled = response.enabled();
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, enabled, on, name));
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::namespaces::settings::{RunJsRoleOption, run_js_scopes_fit};

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|scope| (*scope).to_owned()).collect()
    }

    pub(super) fn options(available: bool) -> RunJsOptions {
        RunJsOptions {
            available,
            roles: vec![
                RunJsRoleOption {
                    role: "worker".into(),
                    categories: strings(&["quick", "wide", "focused"]),
                },
                RunJsRoleOption {
                    role: "reviewer".into(),
                    categories: strings(&["plan-review"]),
                },
                RunJsRoleOption {
                    role: "explorer".into(),
                    categories: Vec::new(),
                },
            ],
        }
    }

    fn saved(scopes: &[&str]) -> RunJsFeature {
        RunJsFeature {
            enabled: true,
            scopes: Some(strings(scopes)),
            scopes_count: u32::try_from(scopes.len()).unwrap(),
        }
    }

    // Given: saved scopes with an internal category and a role the screen does not list
    // When: wide is unticked and focused and a reviewer category are ticked
    // Then: the unlisted entries stay in their place, the new ticks follow in list order, and
    //       putting the tick back leaves nothing to save
    #[test]
    fn a_save_keeps_the_unlisted_scopes_in_place_and_appends_the_new_ticks() {
        let held = saved(&["worker:conversation", "worker:wide", "orchestrator"]);
        let mut draft = RunJsDraft::of(&held, &options(true)).unwrap();
        assert_eq!(draft.patch(&held), None);
        let selection = draft.selection.as_mut().unwrap();

        selection.set("worker:wide", false);
        selection.set("worker:focused", true);
        selection.set("reviewer:plan-review", true);
        let patch = draft.patch(&held).unwrap();
        assert_eq!(
            patch.scopes,
            Some(strings(&[
                "worker:conversation",
                "orchestrator",
                "worker:focused",
                "reviewer:plan-review"
            ]))
        );
        assert_eq!(patch.enabled, None);
        assert_eq!(draft.changes(&held), 3);

        let selection = draft.selection.as_mut().unwrap();
        selection.set("worker:wide", true);
        selection.set("worker:focused", false);
        selection.set("reviewer:plan-review", false);
        assert_eq!(draft.patch(&held), None);
        assert_eq!(draft.changes(&held), 0);
    }

    // Given: a whole role and one of its categories both saved
    // When: the list is rebuilt
    // Then: both stay (a covered category is not dropped), and the switch alone is a patch of
    //       its own
    #[test]
    fn a_role_and_its_category_overlapping_are_both_kept() {
        let held = saved(&["worker", "worker:wide"]);
        let mut draft = RunJsDraft::of(&held, &options(true)).unwrap();
        draft.enabled = false;
        assert_eq!(
            draft.patch(&held),
            Some(RunJsPatch {
                enabled: Some(false),
                scopes: None
            })
        );
        assert_eq!(draft.changes(&held), 1);
    }

    // Given: a core that never runs run_js
    // When: a draft is made
    // Then: there is none, so no patch can name run_js
    #[test]
    fn an_unavailable_core_has_no_draft_to_patch() {
        let held = saved(&["worker"]);
        assert!(RunJsDraft::of(&held, &options(false)).is_none());
    }

    // Given: selections of every shape
    // When: they are summarised
    // Then: a whole role, categories, several roles, entries only the file has, and nothing read
    //       as the mock does
    #[test]
    fn the_summary_names_roles_categories_and_what_only_the_file_holds() {
        let summary = |scopes: &[&str]| {
            RunJsSelection::of(&strings(scopes), &options(true)).summary(&options(true))
        };
        assert_eq!(
            summary(&["worker:wide", "worker:focused"]),
            "Worker: wide, focused"
        );
        assert_eq!(summary(&["worker", "worker:wide"]), "Worker (all)");
        assert_eq!(
            summary(&["worker:wide", "reviewer", "explorer"]),
            "Worker: wide \u{b7} Reviewer (all) \u{b7} Explorer (all)"
        );
        assert_eq!(
            summary(&["worker:wide", "worker:conversation"]),
            "Worker: wide \u{b7} +1 in Config file"
        );
        assert_eq!(
            summary(&["orchestrator", "orchestrator"]),
            "+2 in Config file"
        );
        assert_eq!(summary(&[]), "None");
    }

    // Given: 1,023 repeated scopes the screen does not list and one listed scope (1,024 saved)
    // When: ticking is asked for
    // Then: an addition that would make 1,025 is refused, a scope that is on can always be
    //       turned off, and the arithmetic agrees with the wire check on the rebuilt list
    #[test]
    fn ticking_stops_exactly_where_the_rebuilt_list_would_leave_the_wire_bound() {
        let mut scopes = vec!["worker:conversation"; 1023];
        scopes.push("worker:wide");
        let held = strings(&scopes);
        let mut selection = RunJsSelection::of(&held, &options(true));
        let len = selection.len(&held);
        assert_eq!(len, 1024);
        assert!(run_js_scopes_fit(&selection.scopes(&held)));

        assert!(selection.can_tick("worker:wide", &held, len));
        assert!(!selection.can_tick("worker:focused", &held, len));
        assert!(!selection.can_tick("reviewer", &held, len));

        selection.set("worker:wide", false);
        let len = selection.len(&held);
        assert_eq!(len, 1023);
        assert!(selection.can_tick("worker:focused", &held, len));
        selection.set("worker:focused", true);
        let rebuilt = selection.scopes(&held);
        assert_eq!(rebuilt.len(), 1024);
        assert!(run_js_scopes_fit(&rebuilt));
        // Unticking one scope and ticking it again counts as many entries as the file holds.
        assert!(!selection.can_tick("worker:wide", &held, selection.len(&held)));
    }
}
