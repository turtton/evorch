//! The Projects tab: the toolbar, the projects and their thread trees, drawn with the
//! embedded workbench's sidebar pieces. Clicks become navigation, intents sent with
//! the revision the core reported, or changes of this window's view.
use egui::collapsing_header::CollapsingState;
use egui::{Align, Layout, Ui};
use std::collections::{BTreeMap, BTreeSet};
use workbench_protocol::ids::{ProjectId, RunId, ThreadId};
use workbench_protocol::views::{ProjectSummary, ThreadSummary};

use super::categories::draw::{CatUi, Entry};
use super::discord::{self, row_mark};
use super::lane_drag::{self, Candidate, LaneDrag, LaneDropSlot};
use super::learning::Learning;
use super::plan_bar;
use super::presses::Control;
use super::tree::{self, LaneGroup, RowState, RunIndex, ThreadRow};
use super::{
    Dialog, Intent, Requests, SidebarModel, THREAD_RENAME_FIELD, ThreadRename, WorkspaceFeature,
};
use crate::core_client::cache::Cache;
use crate::core_client::features::execution::learning_stage_label;
use crate::core_client::features::lanes::{LaneIntent, LaneMenu, LaneMenuEntry, LaneObserved};
use crate::core_client::features::pull_requests::{PullRequestIntent, PullRequestMenu};
use crate::core_client::features::{FeatureContext, Navigation, Selection};
use crate::core_client::web_shell::dom as web_dom;
use crate::panes::lane_widgets::{
    LaneMenuChoice, close_badge, close_badge_text, close_kind_label, lane_menu,
};
use crate::panes::pull_request_widgets::pull_request_badge;
use crate::panes::sidebar_widgets::{
    Attention, FAMILY_GAP, FAMILY_PAGE, Hidden, ProjectRowView, ToolbarAction, ToolbarView,
    TrailingView, TreeRails, TreeRowLead, attention_note, family_gap_before, family_limit_id,
    hidden_count_badge, limit_families, project_row_response, restore_button, roll_up, row_chip,
    row_chip_button, sidebar_toolbar, title_label, trailing_controls, tree_leaf_lead,
    tree_row_lead,
};
use crate::theme::icons;
use crate::theme::text::muted;
use crate::theme::tokens::{SP_1, SP_2, palette};
use crate::theme::widgets::{
    accessible, button_spinner, compact_row_with, empty_state, ghost, labeled, reason_label,
    status_lines_in_view,
};
use workbench_protocol::lane_management::LaneManagementAction;
use workbench_protocol::namespaces::settings::DiscordBindingStatus;

struct Scope<'a> {
    cache: &'a Cache,
    model: &'a SidebarModel,
    selection: &'a Selection,
    project: &'a ProjectId,
    lanes: Option<&'a LaneMenu>,
    pull_requests: Option<&'a PullRequestMenu>,
    reminders: &'a crate::core_client::reminders::Model,
    learning: &'a super::learning::Learning,
    presses: &'a super::presses::Presses,
    /// The intake thread of this project's Discord binding and the chip's guidance while its
    /// sync is incomplete.
    sync_incomplete: Option<(&'a str, discord::SyncGuidance)>,
    /// How many posts wait on the conversation the binding hands work to, and on its intake, by
    /// thread: the count on the row.
    waiting: Vec<(&'a str, u32)>,
}

struct Rename<'a> {
    editing: &'a mut Option<ThreadRename>,
    focus: &'a mut bool,
}

/// A line of the narrow Web's list of threads.
pub(in crate::core_client) enum NarrowLine {
    Thread {
        id: ThreadId,
        depth: usize,
        /// What the lanes of this thread that are not shown ask of the person.
        hidden: Attention,
    },
    /// The controls of the lane list of `lead`.
    Lanes { lead: ThreadId, group: LaneGroup },
}

/// One section of the narrow Web's list of threads.
pub(in crate::core_client) struct NarrowSection {
    pub lines: Vec<NarrowLine>,
    /// The threads of the section, shown or not.
    pub threads: usize,
}

/// What the narrow Web's row of `thread` says of it, as the sidebar's row does; without the
/// `workspace` feature nothing is known of its learning.
pub(in crate::core_client) fn narrow_row_state<'a>(
    workspace: Option<&WorkspaceFeature>,
    runs: &RunIndex<'a>,
    thread: &ThreadSummary,
) -> RowState<'a> {
    let unknown = Learning::default();
    runs.row_state(
        thread,
        workspace.map_or(&unknown, |workspace| &workspace.learning),
    )
}

impl WorkspaceFeature {
    /// A row of the narrow Web's list in sight needs the learning from `root` read. The
    /// selector's pass, which follows the list in the same frame, sends it.
    pub(in crate::core_client) fn want_learning(&mut self, thread: &ThreadId, root: &RunId) {
        self.learning.want(thread, root);
    }

    /// The narrow Web's list of `project`'s threads with the lanes under their lead, grouped,
    /// ordered and limited as the sidebar does: the live section, then the archived one.
    pub(in crate::core_client) fn narrow_threads(
        &self,
        ctx: &egui::Context,
        cache: &Cache,
        project: &str,
    ) -> [NarrowSection; 2] {
        let tree = tree::listed_tree(
            cache,
            project,
            &self.unread,
            &self.learning,
            tree::Listing::Narrow,
        );
        [tree.main, tree.archived].map(|rows| {
            let lanes = lane_lists(
                ctx,
                project,
                &rows,
                self.lane_menu.as_ref(),
                &self.view.closed_lanes,
            );
            let lines = slots(&lanes)
                .into_iter()
                .filter_map(|(slot, _)| match slot {
                    Slot::Row(index) => {
                        let (row, depth) = lanes.rows[index];
                        Some(NarrowLine::Thread {
                            id: row.summary.id.clone(),
                            depth,
                            hidden: lanes
                                .groups
                                .get(row.id())
                                .map(|group| group.omitted.attention)
                                .unwrap_or_default(),
                        })
                    }
                    Slot::Controls(lead) => Some(NarrowLine::Lanes {
                        lead: ThreadId::new(lead).ok()?,
                        group: *lanes.groups.get(lead)?,
                    }),
                })
                .collect();
            NarrowSection {
                lines,
                threads: rows.len(),
            }
        })
    }

    /// The sidebar's controls of a lane list, for the narrow Web's list.
    pub(in crate::core_client) fn narrow_lane_controls(
        &mut self,
        ui: &mut Ui,
        project: &ProjectId,
        lead: &ThreadId,
        group: &LaneGroup,
    ) {
        lane_controls(
            ui,
            project.as_str(),
            lead.as_str(),
            group,
            &mut self.view.closed_lanes,
        );
    }

    /// What a lane row of the narrow Web's list asks for, as the sidebar's rows do: how the
    /// lane's close stands decides its place.
    pub(in crate::core_client) fn narrow_lane_lookup(
        &self,
        ui: &Ui,
        thread: &ThreadSummary,
    ) -> Option<LaneIntent> {
        lane_lookup(ui, self.lane_menu.as_ref()?, thread)
    }

    pub(super) fn draw_sidebar(
        &mut self,
        ui: &mut Ui,
        ctx: &FeatureContext<'_>,
        requests: &mut Requests,
    ) {
        let Self {
            model,
            view,
            renaming,
            focus_rename,
            unread,
            dialog,
            absent_access,
            notice,
            confirmation,
            lane_menu,
            pull_request_menu,
            reminders,
            learning,
            discord,
            layout,
            presses,
            ..
        } = self;
        let cache = ctx.cache();
        let selection = ctx.selection();
        let listed = model.project_list(cache);
        let summaries: BTreeMap<&ProjectId, &ProjectSummary> = listed
            .iter()
            .map(|project| (&project.id, *project))
            .collect();
        let display = layout.display(&listed);
        let (hidden, order): (Vec<_>, Vec<_>) = display
            .uncategorized
            .iter()
            .chain(
                display
                    .categories
                    .iter()
                    .flat_map(|category| &category.projects),
            )
            .filter_map(|id| summaries.get(id).copied())
            .partition(|project| view.hidden_projects.contains(&project.id));
        // The Web adds and edits no project: those dialogs are the desktop's.
        let web = crate::core_client::web_shell::is_web(ui.ctx());
        let rollup = |id: &ProjectId| {
            let tree = tree::project_tree(cache, id.as_str(), unread, learning);
            tree.main.iter().fold(
                (false, Attention::default()),
                |(running, attention), (row, _)| (running || row.running, attention.merge(row.own)),
            )
        };
        let creating = layout.creating();
        let collapsed_categories = view.collapsed_categories.clone();
        let category_ids = super::categories::draw::category_ids(&display);
        let names: BTreeMap<String, String> = listed
            .iter()
            .map(|project| (project.id.as_str().to_owned(), project.display_name.clone()))
            .collect();
        let rows = super::categories::draw::entries(
            &display,
            &summaries,
            &view.hidden_projects,
            &collapsed_categories,
            creating,
        );
        let mut cats = CatUi::new(
            layout,
            &mut view.collapsed_categories,
            &rollup,
            crate::core_client::web_shell::coarse_pointer(ui.ctx()),
        );
        let toolbar = ToolbarView {
            has_projects: !order.is_empty(),
            any_open: order
                .iter()
                .any(|project| !view.collapsed_projects.contains(&project.id)),
            can_categorize: cats.can_edit(),
            hidden_count: hidden.len(),
            can_add: !web,
        };
        let hidden_menu = |ui: &mut Ui| {
            let mut names = BTreeMap::new();
            for project in &hidden {
                *names.entry(&project.display_name).or_insert(0) += 1;
            }
            for project in &hidden {
                let name = &project.display_name;
                let label = if names[name] > 1 {
                    format!("{name} ({})", project.id)
                } else {
                    name.clone()
                };
                ui.push_id(project.id.as_str(), |ui| {
                    if ui.button(label).clicked() {
                        view.hidden_projects.remove(&project.id);
                        ui.close();
                    }
                });
            }
        };
        match sidebar_toolbar(ui, toolbar, hidden_menu) {
            Some(ToolbarAction::AddProject) if !web => *dialog = Some(Dialog::AddProject),
            Some(ToolbarAction::AddProject) => {}
            Some(ToolbarAction::NewCategory) => cats.start_new(None),
            Some(ToolbarAction::SetAllCollapsed(true)) => {
                view.collapsed_projects
                    .extend(order.iter().map(|project| project.id.clone()));
            }
            Some(ToolbarAction::SetAllCollapsed(false)) => {
                for project in &order {
                    view.collapsed_projects.remove(&project.id);
                }
            }
            None => {}
        }
        let scrolled = egui::ScrollArea::vertical()
            .id_salt("sidebar-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if listed.is_empty() {
                    empty_state(ui, "No projects yet", "Add a project to start", None);
                } else if order.is_empty() {
                    let show_again = format!("Show one from {} Hidden projects", icons::EYE_SLASH);
                    empty_state(ui, "All projects are hidden", &show_again, None);
                }
                cats.notice(ui);
                for entry in &rows {
                    let Entry::Project { project, at } = entry else {
                        cats.entry(ui, entry, &category_ids);
                        continue;
                    };
                    let block_top = ui.cursor().top();
                    let id = project.id.as_str();
                    let discord_mark = discord::mark(discord.get(id));
                    let open = !view.collapsed_projects.contains(&project.id);
                    let (mut clicks, title) = ui
                        .push_id(id, |ui| {
                            project_row_response(
                                ui,
                                ProjectRowView {
                                    name: &project.display_name,
                                    hover_root: model.access.get(id).map(|a| a.root.as_str()),
                                    selected: selection.project.as_ref() == Some(&project.id),
                                    open,
                                    count: tree::live_count(cache, id),
                                    search: false,
                                    settings: !web,
                                    discord: row_mark(&discord_mark),
                                    draggable: cats.can_drag(),
                                },
                            )
                        })
                        .inner;
                    let (menu_thread, menu_settings) =
                        cats.project_title(&title, project, at, !web);
                    clicks.new_thread |= menu_thread;
                    clicks.settings |= menu_settings;
                    if clicks.toggle {
                        if open {
                            view.collapsed_projects.insert(project.id.clone());
                        } else {
                            view.collapsed_projects.remove(&project.id);
                        }
                    }
                    if clicks.new_thread {
                        requests
                            .navigations
                            .push(Navigation::NewConversation(project.id.clone()));
                    }
                    if clicks.settings && !web {
                        // Opening the settings is the person asking for the access again.
                        absent_access.remove(id);
                        *dialog = Some(Dialog::Settings(project.id.clone()));
                    }
                    if clicks.discord {
                        requests.discord_pane = Some(id.to_owned());
                    }
                    if open {
                        let scope = Scope {
                            cache,
                            model,
                            selection,
                            project: &project.id,
                            lanes: lane_menu.as_ref(),
                            pull_requests: pull_request_menu.as_ref(),
                            reminders,
                            learning,
                            presses,
                            sync_incomplete: match discord.get(id) {
                                Some(discord::DiscordState::Ready {
                                    status: DiscordBindingStatus::Binding(view),
                                    ..
                                }) => discord::first_sync(view)
                                    .map(|guidance| (view.intake_thread.as_str(), guidance)),
                                _ => None,
                            },
                            waiting: match discord.get(id) {
                                Some(discord::DiscordState::Ready {
                                    status: DiscordBindingStatus::Binding(view),
                                    ..
                                }) => discord::waiting_by_thread(view),
                                _ => Vec::new(),
                            },
                        };
                        let mut rename = Rename {
                            editing: renaming,
                            focus: focus_rename,
                        };
                        ui.push_id(("threads", id), |ui| {
                            threads(
                                ui,
                                &scope,
                                unread,
                                (&mut view.folded_threads, &mut view.closed_lanes),
                                &mut rename,
                                requests,
                            );
                        });
                    } else {
                        let limit = family_limit_id(id);
                        ui.ctx().data_mut(|data| data.remove::<usize>(limit));
                    }
                    cats.project_block(ui, &project.id, at, block_top);
                }
                cats.finish(ui, !display.categories.is_empty(), &names);
                // While a modal is open it shows the outcome itself.
                if dialog.is_none() {
                    if let Some(notice) = notice.as_deref() {
                        reason_label(ui, palette().ERROR_FG, notice);
                    }
                    if let Some(notice) = lane_menu.as_ref().and_then(LaneMenu::notice) {
                        reason_label(ui, palette().ERROR_FG, notice);
                    }
                    if let Some(confirmation) = confirmation.as_deref() {
                        ui.label(muted(confirmation));
                    }
                }
            });
        // Every row is drawn: a lane that is held is dropped on one of them, or put back.
        let slots = std::mem::take(&mut requests.lane_slots);
        if let Some(intent) = lane_drag::drive(ui.ctx(), &slots, scrolled.inner_rect) {
            requests.lanes.push(intent);
        }
    }
}

fn threads(
    ui: &mut Ui,
    scope: &Scope<'_>,
    unread: &BTreeSet<String>,
    (folded, closed_lanes): (&mut BTreeSet<String>, &mut BTreeSet<String>),
    rename: &mut Rename<'_>,
    requests: &mut Requests,
) {
    let project = scope.project.as_str();
    let tree = tree::project_tree(scope.cache, project, unread, scope.learning);
    if tree.main.is_empty() {
        ui.horizontal(|ui| {
            ui.add_space(SP_2 + 16.0);
            ui.label(muted("No threads yet"));
        });
    }
    let limit_id = family_limit_id(project);
    let limit = ui
        .ctx()
        .data(|data| data.get_temp::<usize>(limit_id))
        .unwrap_or(FAMILY_PAGE);
    let selected = scope.selection.thread.as_ref().map(ThreadId::as_str);
    let (rows, hidden) = limit_families(&tree.main, limit, |row| {
        row.pinned
            || selected == Some(row.id())
            || row.own.question
            || row.own.approval
            || row.own.unread
    });
    let lanes = lane_lists(ui.ctx(), project, &rows, scope.lanes, closed_lanes);
    let archived_lanes = lane_lists(ui.ctx(), project, &tree.archived, scope.lanes, closed_lanes);
    draw_tree(
        ui,
        scope,
        TreeKind::Live,
        (&lanes, &mut *closed_lanes),
        folded,
        rename,
        requests,
    );
    if hidden > 0 {
        ui.indent(("more-threads-indent", project), |ui| {
            if ui
                .add(ghost(muted(format!("See more ({hidden})"))))
                .on_hover_text(format!("Show up to {FAMILY_PAGE} more threads"))
                .clicked()
            {
                ui.ctx()
                    .data_mut(|data| data.insert_temp(limit_id, limit + FAMILY_PAGE));
            }
        });
    }
    if !tree.archived.is_empty() {
        ui.indent(("archived-threads-indent", project), |ui| {
            egui::CollapsingHeader::new(format!("Archived ({})", tree.archived.len()))
                .id_salt(("archived-threads", project))
                .show(ui, |ui| {
                    draw_tree(
                        ui,
                        scope,
                        TreeKind::Archived,
                        (&archived_lanes, closed_lanes),
                        folded,
                        rename,
                        requests,
                    );
                });
        });
    }
}

/// A section's rows with every lane list ordered and limited as it is shown.
fn lane_lists<'a>(
    ctx: &egui::Context,
    project: &str,
    rows: &[(ThreadRow<'a>, usize)],
    menu: Option<&LaneMenu>,
    closed_lanes: &BTreeSet<String>,
) -> tree::LaneLimit<'a> {
    // Lanes whose close stands go after the others; a lane not read yet counts as open.
    let rows = tree::order_lanes(rows, |row| {
        menu.is_some_and(|menu| menu.current_close(&row.summary.id).is_some())
    });
    // Every lane list starts open at one page, unless the session file kept it hidden.
    tree::limit_lanes(&rows, |lead| {
        if closed_lanes.contains(lead) {
            tree::LaneView::Collapsed
        } else {
            let shown = ctx
                .data(|data| data.get_temp::<usize>(lane_limit_id(project, lead)))
                .unwrap_or(tree::LANE_PAGE);
            tree::LaneView::Shown(shown)
        }
    })
}

/// Where how many lanes of a thread are shown is kept in egui's temporary data, once "See
/// more" raised it above a page. It is not kept in the session file.
fn lane_limit_id(project: &str, lead: &str) -> egui::Id {
    egui::Id::unique(("sidebar-lane-limit", project, lead))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TreeKind {
    Live,
    Archived,
}

/// Draws a section's rows, whose lane lists were limited as `lanes` says; `closed` holds the
/// threads whose lane list the person hid.
fn draw_tree(
    ui: &mut Ui,
    scope: &Scope<'_>,
    kind: TreeKind,
    (lanes, closed): (&tree::LaneLimit<'_>, &mut BTreeSet<String>),
    folded: &mut BTreeSet<String>,
    rename: &mut Rename<'_>,
    requests: &mut Requests,
) {
    let archived = kind == TreeKind::Archived;
    let rows = &lanes.rows[..];
    let slots = slots(lanes);
    let rails = TreeRails::new(&slots);
    let clip = ui.clip_rect();
    // Rails bridge the vertical gap between rows so a branch reads as one line.
    let row_gap = ui.spacing().item_spacing.y;
    let project_root = scope
        .model
        .access
        .get(scope.project.as_str())
        .map(|access| access.root.as_str());
    let mut collapsed_depth = None;
    let project = scope.project.as_str();
    let held = lane_drag::held(ui.ctx());
    for (slot_index, &(slot, slot_depth)) in slots.iter().enumerate() {
        if collapsed_depth.is_some_and(|hidden_depth| slot_depth > hidden_depth) {
            continue;
        }
        let index = match slot {
            Slot::Row(index) => index,
            Slot::Controls(lead) => {
                let Some(group) = lanes.groups.get(lead) else {
                    continue;
                };
                let lead_row = TreeRowLead {
                    rails: &rails,
                    index: slot_index,
                    depth: slot_depth,
                    has_children: false,
                    kind: None,
                    clip,
                    row_gap,
                };
                ui.push_id(("lane-controls", lead), |ui| {
                    compact_row_with(ui, false, None, |ui| {
                        tree_leaf_lead(ui, &lead_row);
                        lane_controls(ui, project, lead, group, closed);
                    });
                });
                continue;
            }
        };
        let (row, depth) = rows[index];
        collapsed_depth = None;
        let has_children = rows.get(index + 1).is_some_and(|(_, next)| *next > depth);
        if family_gap_before(rows, index) {
            ui.add_space(FAMILY_GAP);
        }
        // Excludes the section, so a family moving between sections keeps its folds.
        let id = egui::Id::unique(("sidebar-thread-children", scope.project.as_str(), row.id()));
        let mut expansion = CollapsingState::load_with_default_open(ui.ctx(), id, true);
        // The folds are kept in the session file, so they decide over what egui remembers.
        expansion.set_open(!folded.contains(row.id()));
        // Lanes the limit left out are hidden descendants too: they keep their count and what
        // they ask of the user on the row. A folded row rolls up everything below it, the
        // omitted lanes of its descendants too; an open one only its own omitted lanes.
        let hidden = if has_children && !expansion.is_open() {
            let shown = roll_up(rows, index, |row| (row.running, row.own));
            let omitted = lanes
                .omitted_below
                .get(row.id())
                .copied()
                .unwrap_or_default();
            sum_hidden(shown, omitted)
        } else {
            lanes
                .groups
                .get(row.id())
                .map_or_else(Hidden::default, |group| group.omitted)
        };
        let colors = if archived {
            None
        } else {
            row.own.merge(hidden.attention).resolve().colors(&palette())
        };
        let active = scope.selection.thread.as_ref().map(ThreadId::as_str) == Some(row.id());
        ui.push_id(row.id(), |ui| {
            // A rename that waits for the core keeps the field in the title's place.
            let renamed = scope.presses.renaming(row.id());
            let has_field = renamed.is_some()
                || rename
                    .editing
                    .as_ref()
                    .is_some_and(|edit| edit.thread == row.id());
            // A lane (a nested row, or a detached one on its own) is picked up by its title.
            let lane_drag = (!archived && scope.lanes.is_some() && row.summary.lane && !has_field)
                .then(|| LaneDrag {
                    thread: row.summary.id.clone(),
                    project: scope.project.clone(),
                    observed: row
                        .summary
                        .lead_thread
                        .clone()
                        .map_or(LaneObserved::Detached, LaneObserved::Lead),
                    pinned: row.pinned,
                    title: row.title.to_owned(),
                });
            let response = compact_row_with(ui, active, colors.map(|(_, tone)| tone), |ui| {
                tree_row_lead(
                    ui,
                    &TreeRowLead {
                        rails: &rails,
                        index: slot_index,
                        depth,
                        has_children,
                        kind: row.kind,
                        clip,
                        row_gap,
                    },
                    &mut expansion,
                    row.id(),
                );
                if let Some(progress) = row.summary.plan_progress
                    && !has_field
                {
                    plan_bar::paint(ui, progress);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if row.summary.lane_delivery_scan_stalled {
                        crate::panes::lane_widgets::delivery_stalled_icon(ui);
                    }
                    let note = if archived {
                        ui.spacing_mut().item_spacing.x = SP_1;
                        let restoring = scope.presses.progress(row.id(), Control::Archive);
                        if row.own_controls && restore_button(ui, restoring).clicked() {
                            requests
                                .asks
                                .push((row.id().to_owned(), Intent::Archive(false)));
                        }
                        hidden_count_badge(ui, hidden.count);
                        None
                    } else {
                        let clicks = trailing_controls(
                            ui,
                            TrailingView {
                                status: row.status,
                                learning: row.learning.map(learning_stage_label),
                                own: row.own,
                                hidden,
                                own_controls: row.own_controls,
                                // An unresolved row still cannot offer a family operation.
                                family_running: row.family_running || !row.has_sidebar_record,
                                pinned: row.pinned,
                                archive_progress: scope
                                    .presses
                                    .progress(row.id(), Control::Archive),
                                pin_progress: scope.presses.progress(row.id(), Control::Pin),
                            },
                        );
                        if clicks.archive {
                            requests
                                .asks
                                .push((row.id().to_owned(), Intent::Archive(true)));
                        }
                        if clicks.pin {
                            requests
                                .asks
                                .push((row.id().to_owned(), Intent::Pin(!row.pinned)));
                        }
                        if let Some(menu) = scope.pull_requests {
                            pull_request_row(ui, menu, &row.summary.id, requests);
                        }
                        attention_note(row.own, hidden.attention)
                    };
                    if let Some(summary) = row.summary.reminders.as_deref()
                        && crate::core_client::reminders::badges(
                            ui,
                            *summary,
                            scope.reminders.preview(scope.project, &row.summary.id),
                        )
                    {
                        requests.reminder_hover =
                            Some((scope.project.clone(), row.summary.id.clone()));
                    }
                    if let Some(menu) = scope.lanes {
                        lane_close_row(ui, menu, &row, requests);
                    }
                    if !archived
                        && let Some((_, guidance)) = scope
                            .sync_incomplete
                            .filter(|(thread, _)| *thread == row.id())
                    {
                        row_chip(
                            ui,
                            "Sync incomplete",
                            palette().WARNING_FG,
                            guidance.tooltip(),
                        );
                    }
                    if !archived
                        && let Some((_, count)) =
                            scope.waiting.iter().find(|(thread, _)| *thread == row.id())
                        && row_chip_button(
                            ui,
                            &count.to_string(),
                            palette().WARNING_FG,
                            &format!(
                                "{count} {} waiting · Open Discord pane",
                                if *count == 1 { "post" } else { "posts" }
                            ),
                        )
                    {
                        requests.discord_pane = Some(scope.project.as_str().to_owned());
                    }
                    title(
                        ui,
                        (
                            scope.project,
                            scope.lanes,
                            scope.pull_requests.filter(|_| !archived),
                        ),
                        &row,
                        (note, colors.map(|(fg, _)| fg)),
                        rename,
                        requests,
                        (lane_drag.as_ref(), renamed),
                    );
                });
            });
            if let Some(held) = &held {
                if held.thread == row.summary.id {
                    ui.painter().rect_filled(
                        response.rect,
                        0.0,
                        palette().CANVAS.gamma_multiply(0.6),
                    );
                }
                if ui.is_rect_visible(response.rect) {
                    let root = tree::lead_root(scope.cache, &row);
                    let candidate = Candidate {
                        project: scope.project,
                        is_lane: row.summary.lane,
                        root,
                        role: root
                            .and_then(|root| scope.cache.runs.get(root.as_str()))
                            .map(|run| run.role),
                    };
                    requests.lane_slots.push(LaneDropSlot {
                        rect: response.rect,
                        target: row.summary.id.clone(),
                        root: root.cloned(),
                        title: row.title.to_owned(),
                        verdict: lane_drag::drop_verdict(held, &row.summary.id, &candidate),
                    });
                }
            }
            if let Some(note) = attention_note(row.own, hidden.attention).filter(|_| !archived) {
                let label = format!("Thread attention: {note}");
                response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, &label));
            }
            // Only an Idle or Done row in sight asks for its learning: the hidden pass that only
            // collects requests, a row scrolled away and an archived row do not.
            if !archived
                && ui.is_visible()
                && ui.is_rect_visible(response.rect)
                && let Some((thread, root)) = row.learning_source()
            {
                requests.learning.push((thread.clone(), root.clone()));
            }
            if !scope.presses.is_quiet() {
                let lines: Vec<&str> = [Control::Rename, Control::Archive, Control::Pin]
                    .into_iter()
                    .flat_map(|control| scope.presses.lines(row.id(), control))
                    .collect();
                let place = ui.scope_id().with("press-lines");
                status_lines_in_view(ui, place, &lines);
            }
        });
        expansion.store(ui.ctx());
        if has_children {
            if expansion.is_open() {
                folded.remove(row.id());
            } else {
                folded.insert(row.id().to_owned());
            }
        }
        if has_children && !expansion.is_open() {
            collapsed_depth = Some(depth);
        }
        if !archived
            && let (Some(root), Some(project_root)) = (row.active_root, project_root)
            && root != project_root
        {
            ui.label(muted(format!("Shared workspace: {root}")));
        }
    }
}

/// What a drawn line of a section's tree is: a thread row by its index in the rows, or the
/// lane controls of a thread.
#[derive(Clone, Copy)]
enum Slot<'a> {
    Row(usize),
    Controls(&'a str),
}

/// The lines of a section with their depths. The lane controls are rows of the tree between
/// the thread rows, so the rails reach them.
fn slots<'a>(lanes: &tree::LaneLimit<'a>) -> Vec<(Slot<'a>, usize)> {
    lanes
        .rows
        .iter()
        .enumerate()
        .flat_map(|(index, &(_, depth))| {
            let controls = lanes.controls.get(&index).into_iter().flatten();
            std::iter::once((Slot::Row(index), depth)).chain(controls.filter_map(|&lead| {
                let group = lanes.groups.get(lead)?;
                Some((Slot::Controls(lead), group.depth))
            }))
        })
        .collect()
}

fn sum_hidden(left: Hidden, right: Hidden) -> Hidden {
    Hidden {
        count: left.count + right.count,
        running: left.running || right.running,
        attention: left.attention.merge(right.attention),
    }
}

/// The controls of a thread's lane list that show, extend and shorten it, drawn in the tree row
/// they hang in. Each label is cut to the width left, so a narrow sidebar never overflows.
fn lane_controls(
    ui: &mut Ui,
    project: &str,
    lead: &str,
    group: &tree::LaneGroup,
    closed: &mut BTreeSet<String>,
) {
    let limit = lane_limit_id(project, lead);
    if !group.open {
        if ui
            .add(ghost(muted(format!("Show lanes ({})", group.total))).truncate())
            .on_hover_text("Show the lanes of this thread, newest first")
            .clicked()
        {
            // Shown again, the list starts over at one page.
            closed.remove(lead);
            ui.ctx().data_mut(|data| data.remove::<usize>(limit));
        }
        return;
    }
    let shown = group.total - group.omitted_lanes;
    if group.omitted_lanes > 0
        && ui
            .add(ghost(muted(format!("See more ({})", group.omitted_lanes))).truncate())
            .on_hover_text(format!("{} more \u{b7} closed last", tree::LANE_PAGE))
            .clicked()
    {
        ui.ctx()
            .data_mut(|data| data.insert_temp(limit, shown + tree::LANE_PAGE));
    }
    if shown > tree::LANE_PAGE
        && ui
            .add(ghost(muted("Less")).truncate())
            .on_hover_text("Show fewer lanes")
            .clicked()
    {
        // Back to the page boundary before the last lane shown, so one press always shows
        // fewer, however many lanes have gone since "See more".
        let fewer = (shown - 1) / tree::LANE_PAGE * tree::LANE_PAGE;
        ui.ctx().data_mut(|data| data.insert_temp(limit, fewer));
    }
}

/// The row's title, or the field its new title is typed in.
fn title(
    ui: &mut Ui,
    (project, lanes, pull_requests): (&ProjectId, Option<&LaneMenu>, Option<&PullRequestMenu>),
    row: &ThreadRow<'_>,
    (note, color): (Option<&str>, Option<egui::Color32>),
    rename: &mut Rename<'_>,
    requests: &mut Requests,
    (lane_drag, renamed): (Option<&LaneDrag>, Option<(&str, &'static str)>),
) {
    let id = row.id();
    if let Some(edit) = rename.editing.as_mut()
        && edit.thread == id
    {
        let text = &mut edit.text;
        let focus = std::mem::take(rename.focus);
        let width = ui.available_width();
        let (cancelled, done) = if let Some(line) = web_dom::line(
            ui,
            (THREAD_RENAME_FIELD, "Rename thread", ""),
            focus,
            text,
            width,
        ) {
            let cancelled =
                web_dom::consume_key_any(ui.ctx(), egui::Modifiers::NONE, egui::Key::Escape);
            (cancelled, line.edit.submitted || line.blurred)
        } else {
            let field = ui
                .add(egui::TextEdit::singleline(text).desired_width(width))
                .accessible_name("Rename thread");
            if focus {
                field.request_focus();
            }
            (
                ui.input(|input| input.key_pressed(egui::Key::Escape)),
                field.lost_focus(),
            )
        };
        if cancelled {
            *rename.editing = None;
        } else if done {
            let title = text.trim().to_owned();
            if !title.is_empty() && title != edit.original.trim() {
                requests.asks.push((id.to_owned(), Intent::Rename(title)));
            }
            *rename.editing = None;
        }
        return;
    }
    if let Some((title, progress)) = renamed {
        // The field as it was confirmed, off and with a spinner for its text.
        let mut text = title.to_owned();
        let width = ui.available_width();
        let field = ui
            .add_enabled(
                false,
                egui::TextEdit::singleline(&mut text)
                    .desired_width(width)
                    .text_color(egui::Color32::TRANSPARENT),
            )
            .accessible_name("Rename thread");
        button_spinner(ui, &field, progress);
        return;
    }
    let hover = match note {
        Some(note) => format!("{note}\nthread ID: {id}"),
        None => format!("thread ID: {id}"),
    };
    let hover = match row.summary.plan_progress {
        Some(progress) => format!("{hover}\n{}", plan_bar::hover_text(progress)),
        None => hover,
    };
    let response = title_label(
        ui,
        row.title,
        color,
        !row.display_root,
        lane_drag.is_some(),
        &hover,
    );
    if let Some(drag) = lane_drag {
        response.dnd_set_drag_payload(drag.clone());
        if response.drag_started() {
            requests.lanes.push(LaneIntent::DragStarted {
                thread: drag.thread.clone(),
                observed: drag.observed.clone(),
            });
        }
    }
    response.context_menu(|ui| {
        requests.details.push(id.to_owned());
        if let (Some(lanes), Some(lead)) = (lanes, &row.summary.lead_thread) {
            lane_items(ui, lanes, row, lead, requests);
        }
        let rename_item = ui.button(icons::with_icon(icons::PENCIL_SIMPLE, "Rename…"));
        accessible(&rename_item, "Rename…");
        if rename_item.clicked() {
            *rename.editing = Some(ThreadRename {
                thread: id.to_owned(),
                original: row.title.to_owned(),
                text: row.title.to_owned(),
            });
            *rename.focus = true;
            ui.close();
        }
        let copy_title = ui.button(icons::with_icon(icons::COPY, "Copy thread title"));
        accessible(&copy_title, "Copy thread title");
        if copy_title.clicked() {
            ui.ctx().copy_text(row.title.to_owned());
            ui.close();
        }
        let copy_id = ui.button(icons::with_icon(icons::HASH, "Copy thread ID"));
        accessible(&copy_id, "Copy thread ID");
        if copy_id.clicked() {
            ui.ctx().copy_text(id.to_owned());
            ui.close();
        }
        if pull_requests.is_some_and(PullRequestMenu::link_offered) {
            let link = ui.button(icons::with_icon(icons::LINK, "Link PR…"));
            accessible(&link, "Link PR…");
            if link.clicked() {
                requests
                    .pull_requests
                    .push(PullRequestIntent::OpenLink(row.summary.id.clone()));
                ui.close();
            }
        }
    });
    if response.clicked() {
        requests.navigations.push(Navigation::SelectThread {
            project: project.clone(),
            thread: row.summary.id.clone(),
        });
    }
}

/// The row's pull request badge, once read. A row on screen that was not read yet asks for its
/// pull request; the hidden pass that only collects requests asks for nothing.
fn pull_request_row(
    ui: &mut Ui,
    menu: &PullRequestMenu,
    thread: &ThreadId,
    requests: &mut Requests,
) {
    if let Some(badge) = menu.badge(thread) {
        pull_request_badge(ui, badge, menu.hover(thread));
    }
    if !menu.is_known(thread) && ui.is_visible() && ui.is_rect_visible(ui.max_rect()) {
        requests
            .pull_requests
            .push(PullRequestIntent::Want(thread.clone()));
    }
}

/// What a lane's close badge adds on hover to the kind of the close.
const CLOSE_BADGE_HOVER: &str = "Recorded only \u{2014} the run was not stopped";

/// What the badge adds while the lane's run works: the close stands though the lane runs.
const CLOSE_RUNNING_HOVER: &str = "Still running \u{b7} a message clears it";

/// The badge of a lane thread's row whose close stands, once its lane was read. A row on
/// screen whose lane was not asked for yet asks for it; the hidden pass that only collects
/// requests asks for nothing. Nothing is drawn for a lane that is unread, refused or not closed.
fn lane_close_row(ui: &mut Ui, menu: &LaneMenu, row: &ThreadRow<'_>, requests: &mut Requests) {
    if row.summary.lead_thread.is_none() {
        return;
    }
    let thread = &row.summary.id;
    if let Some(kind) = menu.current_close(thread) {
        let (text, hover) = if row.running {
            (
                format!("{} \u{b7} running", close_badge_text(kind)),
                format!(
                    "{}\n{CLOSE_BADGE_HOVER}\n{CLOSE_RUNNING_HOVER}",
                    close_kind_label(kind)
                ),
            )
        } else {
            (
                close_badge_text(kind).to_owned(),
                format!("{}\n{CLOSE_BADGE_HOVER}", close_kind_label(kind)),
            )
        };
        close_badge(ui, &text, &hover);
    }
    requests.lanes.extend(lane_lookup(ui, menu, row.summary));
}

/// What a lane row on screen asks for while its lane was not read.
fn lane_lookup(ui: &Ui, menu: &LaneMenu, summary: &ThreadSummary) -> Option<LaneIntent> {
    let lead = summary.lead_thread.as_ref()?;
    let unread =
        !menu.is_known(&summary.id) && ui.is_visible() && ui.is_rect_visible(ui.max_rect());
    unread.then(|| LaneIntent::Lookup {
        thread: summary.id.clone(),
        lead: lead.clone(),
    })
}

/// The lane items of a lane thread's menu: the operations its lead's lane offers, once the
/// lanes feature found the lane; until then a disabled line, while the lane is looked up.
fn lane_items(
    ui: &mut Ui,
    lanes: &LaneMenu,
    row: &ThreadRow<'_>,
    lead: &ThreadId,
    requests: &mut Requests,
) {
    let thread = &row.summary.id;
    match lanes.entry(thread) {
        Some(LaneMenuEntry::Managed { lane, revision }) => {
            let intent = match lane_menu(ui, true) {
                Some(LaneMenuChoice::Policy(policy)) => Some(LaneIntent::Manage {
                    lane: lane.clone(),
                    revision: *revision,
                    action: LaneManagementAction::SetPolicy { policy },
                }),
                Some(LaneMenuChoice::Detach) => Some(LaneIntent::Manage {
                    lane: lane.clone(),
                    revision: *revision,
                    action: LaneManagementAction::Detach,
                }),
                Some(LaneMenuChoice::Close(choice)) => Some(LaneIntent::Close {
                    lane: lane.clone(),
                    title: row.title.to_owned(),
                    choice,
                }),
                None => None,
            };
            requests.lanes.extend(intent);
        }
        Some(LaneMenuEntry::NotManaged) => {}
        Some(LaneMenuEntry::Unreadable) => {
            let unavailable = ui.add_enabled(
                false,
                egui::Button::new(icons::with_icon(icons::WARNING, "Lane unavailable")),
            );
            accessible(&unavailable, "Lane unavailable");
            let retry = ui.button(icons::with_icon(icons::ARROWS_CLOCKWISE, "Retry"));
            if labeled(retry, "Read lane again").clicked() {
                requests.lanes.push(LaneIntent::Retry {
                    thread: thread.clone(),
                    lead: lead.clone(),
                });
            }
            ui.separator();
        }
        None => {
            ui.add_enabled(false, egui::Button::new("Reading lane…"));
            ui.separator();
            if !lanes.is_known(thread) {
                requests.lanes.push(LaneIntent::Lookup {
                    thread: thread.clone(),
                    lead: lead.clone(),
                });
            }
        }
    }
}
