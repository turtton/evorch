//! The board the Lanes tab draws: the selected lead's plan, its lanes as rows that expand in
//! place, and the detached lanes folded below. It reads nothing by itself: it declares what is
//! drawn ([`LanesFeature::show_board`], [`LanesFeature::hold_details`]) and draws what the read
//! model holds. A press is applied once the board is drawn.

use std::collections::BTreeSet;

use egui::{
    Align, AsIdSalt, Button, CornerRadius, Label, Layout, RichText, Sense, Ui, UiBuilder,
    text::LayoutJob, vec2,
};
use workbench_protocol::{
    commands::Command,
    ids::{ProjectId, RunId, ThreadId},
    lane_attention::LaneId,
    lane_management::{LaneManagementAction, LaneManagementPolicy, ManagedLanePolicy},
    namespaces::{
        LanesCommand, LanesQuery,
        artifacts::ArtifactRef,
        execution::plan::{PlanNodeLink, PlanNodeView},
        lanes::{LaneReportStatus, LaneStartState, LaneSummary, ResumeLaneDeliveries},
    },
    queries::Query,
    views::{RunPhase, RunSummary},
    wire::Revision,
};

use super::{
    AttentionSummary, BoardView, CardChoice, CardPlace, CloseChoice, DetailHolder, HeaderView,
    LaneCardView, LaneRefs, LanesFeature, Pending, Reattach, RowView, TreeView, close, lane_body,
    link_phase, record_issues, subtree_runs, unreadable_line,
};
use crate::core_client::cache::Cache;
use crate::core_client::decisions::{LaneEntries, Target, lane_entries};
use crate::core_client::features::lanes::grants::LanePage;
use crate::core_client::features::layout::{
    ListWindow, Tail, TailAction, list_tail, reveal_once, row_pitch,
};
use crate::core_client::features::{FeatureContext, Navigation};
use crate::core_client::ref_chips::{BoardLane, CardCandidate, age};
use crate::core_client::subagent_panes::scope::role_name;
use crate::panes::conversation_plan::status_style;
use crate::panes::lane_widgets::{
    MEANING, policy_badge, policy_word, report_unreadable_badge, status_badge,
};
use crate::panes::phase_indicator::phase_circle;
use crate::panes::tab_attention::run_phase;
use crate::theme::icons;
use crate::theme::text::{h3, medium, muted};
use crate::theme::tokens::{
    FONT_BADGE, R_PILL, ROW_DENSE, SP_1, SP_2, SP_3, ThreadRunPhase, palette, phase_label,
};
use crate::theme::widgets::{
    accessible, ghost, icon_button, icon_text, soft_frame, spinner, surface_frame,
};

/// The width from which a row is one line of its parts and an expanded row has two columns.
const WIDE: f32 = 561.0;
const PLAN_BAR: f32 = 160.0;
const ROW_BAR: f32 = 80.0;
/// The most of a row's title and report preview that one line of a wide row takes.
const WIDE_PART: f32 = 0.4;
/// The most subagent runs a row's strip draws a mark for.
const STRIP_MARKS: usize = 8;

const FILTERS: [(LaneReportStatus, &str); 5] = [
    (LaneReportStatus::Working, "Working"),
    (LaneReportStatus::Waiting, "Waiting"),
    (LaneReportStatus::Blocked, "Blocked"),
    (LaneReportStatus::Ready, "Ready"),
    (LaneReportStatus::Failed, "Failed"),
];

/// What this window keeps of its board: never saved.
#[derive(Default)]
pub(super) struct BoardUi {
    filter: Option<LaneReportStatus>,
    /// The leads whose detached fold is open.
    detached_open: BTreeSet<ThreadId>,
    /// The threads whose fold of lane notices to check is open.
    record_issues_open: BTreeSet<ThreadId>,
    /// The pictures opened in place.
    pictures: Vec<ArtifactRef>,
    /// The lane expanded last, whose detail is scrolled into view once.
    reveal: Option<LaneId>,
    reveal_serial: u64,
}

impl BoardUi {
    /// What was chosen among another lead's lanes is dropped.
    pub(super) fn follow_thread(&mut self) {
        self.filter = None;
        self.pictures.clear();
        self.reveal = None;
    }
}

/// What a press on the board asks for.
enum Act {
    Toggle(LaneId),
    Filter(Option<LaneReportStatus>),
    Manage {
        label: &'static str,
        lane: LaneId,
        revision: Revision,
        action: LaneManagementAction,
    },
    Close {
        lane: LaneId,
        choice: CloseChoice,
        title: String,
    },
    Reattach {
        lane: LaneId,
        name: String,
    },
    Resume {
        lane: LaneId,
        revision: Revision,
        root: RunId,
    },
    OpenLane {
        project: ProjectId,
        thread: ThreadId,
    },
    Jump(LaneId),
    OpenPlan,
    MoreLanes,
    RetryLanes,
    RetryDetached,
    ToggleDetached,
    MoreDetached,
    ToggleRecordIssues,
    MoreRecordIssues,
    RetryRecordIssues,
    CheckRecordIssuesAgain,
}

impl LanesFeature {
    pub(super) fn draw_board(&mut self, ui: &mut Ui, ctx: &mut FeatureContext<'_>) {
        self.show_board(ui.ctx());
        let drawn = self.expanded_and_shown();
        self.hold_details(DetailHolder::Board, &drawn);
        if !self.status.is_empty() {
            ui.label(&self.status);
        }
        let mut pictures = std::mem::take(&mut self.view.pictures);
        let mut window = std::mem::take(&mut self.detached_window);
        let mut acts = Vec::new();
        let mut asked = Vec::new();
        let mut pages = Vec::new();
        Draw {
            feature: self,
            cache: ctx.cache(),
            acts: &mut acts,
            asked: &mut asked,
            pages: &mut pages,
            pictures: &mut pictures,
        }
        .board(ui, &mut window);
        self.view.pictures = pictures;
        self.detached_window = window;
        ctx.card_candidates(asked);
        ctx.lane_pages(pages);
        if !acts.is_empty() {
            ui.ctx().request_repaint();
        }
        for act in acts {
            self.apply_board(ctx, act);
        }
    }

    /// The expanded lanes whose rows the filter shows. A row the filter hides stays expanded
    /// and holds no detail.
    fn expanded_and_shown(&self) -> Vec<LaneId> {
        self.expanded_lanes()
            .iter()
            .filter(|lane| {
                self.lanes
                    .iter()
                    .any(|row| row.lane_id == **lane && shows(self.view.filter, row))
            })
            .cloned()
            .collect()
    }

    fn apply_board(&mut self, ctx: &mut FeatureContext<'_>, act: Act) {
        match act {
            Act::Toggle(lane) => {
                if self.expanded_lanes().contains(&lane) {
                    self.collapse_lane(&lane);
                } else {
                    self.expand_lane(&lane);
                    self.view.reveal = Some(lane);
                    self.view.reveal_serial += 1;
                }
            }
            Act::Filter(filter) => self.view.filter = filter,
            Act::Manage {
                label,
                lane,
                revision,
                action,
            } => self.manage(ctx, Pending::Command(label), &lane, revision, action, None),
            Act::Close {
                lane,
                choice,
                title,
            } => self.open_close(lane, choice, title),
            Act::Reattach { lane, name } => {
                self.move_notice = None;
                self.reattach = Some(Reattach {
                    lane: lane.clone(),
                    state: None,
                    name,
                });
                let tag = self.tag(Pending::Management { lane: lane.clone() });
                ctx.query(
                    tag,
                    Query::Lanes(LanesQuery::GetLaneManagement { lane_id: lane }),
                );
                self.lead_root.root = None;
                self.lead_root.invalidate();
            }
            Act::Resume {
                lane,
                revision,
                root,
            } => {
                if let Some(lead) = self.thread.clone() {
                    self.command(
                        ctx,
                        "Resume notifications",
                        Command::Lanes(LanesCommand::ResumeLaneDeliveries(ResumeLaneDeliveries {
                            lane_id: lane,
                            expected_management_revision: revision,
                            lead_thread_id: lead,
                            expected_lead_root_run_id: root,
                        })),
                    );
                }
            }
            Act::OpenLane { project, thread } => {
                ctx.navigate(Navigation::SelectThread { project, thread });
                ctx.open_conversation();
            }
            Act::Jump(lane) => ctx.open_decision(Target::Lane(lane)),
            Act::OpenPlan => ctx.open_plan(),
            Act::MoreLanes => self.show_more_lanes(),
            Act::RetryLanes => {
                self.list_failure = None;
                self.list_stale = true;
                // Nothing is counted, and no list is called empty, before the answer.
                self.managed_pages = 0;
            }
            Act::RetryDetached => {
                self.detached_failure = None;
                self.detached_stale = true;
            }
            Act::ToggleDetached => {
                if let Some(lead) = self.thread.clone()
                    && !self.view.detached_open.remove(&lead)
                {
                    self.view.detached_open.insert(lead);
                }
            }
            Act::MoreDetached => self.detached_more_requested = true,
            Act::ToggleRecordIssues => {
                if let Some(thread) = self.thread.clone()
                    && !self.view.record_issues_open.remove(&thread)
                {
                    self.view.record_issues_open.insert(thread);
                }
            }
            Act::MoreRecordIssues => self.record_issues.more_requested = true,
            Act::RetryRecordIssues | Act::CheckRecordIssuesAgain => {
                self.record_issues.stale = true;
            }
        }
    }
}

/// Whether the board draws the row of `lane` under `filter`.
fn shows(filter: Option<LaneReportStatus>, lane: &LaneSummary) -> bool {
    filter.is_none_or(|status| lane.latest_report_status == Some(status))
}

struct Draw<'a> {
    feature: &'a LanesFeature,
    cache: &'a Cache,
    acts: &'a mut Vec<Act>,
    asked: &'a mut Vec<CardCandidate>,
    pictures: &'a mut Vec<ArtifactRef>,
    pages: &'a mut Vec<LanePage>,
}

impl Draw<'_> {
    fn board(&mut self, ui: &mut Ui, window: &mut ListWindow) {
        let feature = self.feature;
        let Some(board) = feature.board(self.cache) else {
            return;
        };
        let wide = ui.available_width() >= WIDE;
        self.header(ui, &board);
        self.warnings(ui, &board);
        // A list known to be empty draws nothing, and takes no room either.
        if !feature.record_issues.known_empty() {
            keep_ids(ui, "lanes-notices", |ui| self.record_issues(ui));
        }
        let mut rows: Vec<(&RowView<'_>, LaneEntries)> = board
            .rows
            .iter()
            .map(|row| (row, lane_entries(&row.attention, self.cache)))
            .collect();
        // The lanes with something for the person come first, each group as listed.
        rows.sort_by_key(|(_, entries)| entries.entries().is_empty());
        if !rows.is_empty() {
            keep_ids(ui, "lanes-filters", |ui| self.filters(ui, &board));
        }
        let filter = feature.view.filter;
        let mut shown = 0;
        for (row, entries) in &rows {
            if shows(filter, row.lane) {
                shown += 1;
                self.row(ui, &board, row, entries, wide);
            }
        }
        if board.rows.is_empty() {
            if board.lanes_failure.is_none()
                && board.unreadable_lanes.is_none()
                && !board.more_lanes
            {
                ui.label(muted(if feature.managed_pages == 0 {
                    "Reading lanes…"
                } else {
                    "This thread manages no lanes."
                }));
            }
        } else if shown == 0
            && let Some((_, name)) = FILTERS.iter().find(|(status, _)| filter == Some(*status))
        {
            ui.label(muted(format!("No loaded lane is {}", name.to_lowercase())));
        }
        if board.more_lanes && board.lanes_failure.is_none() {
            if feature.list_reading() {
                ui.horizontal(|ui| {
                    spinner(ui);
                    ui.label(muted("Loading…"));
                });
            } else {
                keep_ids(ui, "lanes-more", |ui| {
                    if ui.button("Show more").clicked() {
                        self.acts.push(Act::MoreLanes);
                    }
                });
            }
        }
        if !feature.detached.is_empty() {
            keep_ids(ui, "lanes-detached", |ui| self.detached(ui, window));
        }
    }

    fn header(&mut self, ui: &mut Ui, board: &BoardView<'_>) {
        let title = self
            .cache
            .threads
            .get(board.lead.as_str())
            .map_or_else(|| board.lead.to_string(), |thread| thread.title.clone());
        ui.add(Label::new(h3(format!("Lanes of “{title}”"))).wrap());
        match board.header {
            HeaderView::Unknown => {
                ui.label(muted("Reading…"));
            }
            HeaderView::Failed(reason) => {
                warning(ui, format!("Could not read the plan: {reason}"));
            }
            HeaderView::Plan {
                summary,
                stale,
                error,
            } => {
                if let Some(reason) = error {
                    warning(ui, format!("Could not read the plan: {reason}"));
                }
                ui.horizontal_wrapped(|ui| {
                    if board.header.is_no_plan() {
                        ui.label(muted("No plan yet"));
                        return;
                    }
                    let done = summary.progress.leaf_counts.completed;
                    let total = summary.progress.leaf_count;
                    ui.label(format!("{done} / {total} milestones"));
                    bar(ui, done, total, PLAN_BAR);
                    ui.label(muted(format!("{} follow a lane", summary.lane_leaves)));
                    if stale {
                        ui.label(muted("(may be out of date)"));
                    }
                    if ui.add(ghost("Open plan ›")).clicked() {
                        self.acts.push(Act::OpenPlan);
                    }
                });
            }
        }
    }

    fn warnings(&mut self, ui: &mut Ui, board: &BoardView<'_>) {
        for (left_out, what) in [
            (board.unreadable_lanes, "lanes"),
            (self.feature.detached_unreadable.as_ref(), "detached lanes"),
        ] {
            if let Some(left_out) = left_out {
                warning(ui, unreadable_line(what, left_out));
            }
        }
        // A failed first read says why in the status above; a list that holds rows says it
        // here, beside the button that reads it again.
        for (failure, empty, retry, act) in [
            (
                board.lanes_failure,
                board.rows.is_empty(),
                "Retry loading lanes",
                Act::RetryLanes,
            ),
            (
                self.feature.detached_failure.as_deref(),
                self.feature.detached.is_empty(),
                "Retry loading detached lanes",
                Act::RetryDetached,
            ),
        ] {
            let Some(reason) = failure else {
                continue;
            };
            keep_ids(ui, retry, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if !empty {
                        ui.label(muted(reason));
                    }
                    if ui.button(retry).clicked() {
                        self.acts.push(act);
                    }
                });
            });
        }
        if let Some(reason) = board.attention.failure {
            warning(ui, format!("Could not read lane attention: {reason}"));
        }
    }

    /// The status filters. They count the loaded lanes only when those are all of them.
    fn filters(&mut self, ui: &mut Ui, board: &BoardView<'_>) {
        let complete = self.feature.managed_pages > 0
            && self.feature.next_cursor.is_none()
            && board.lanes_failure.is_none()
            && board.unreadable_lanes.is_none();
        let chosen = self.feature.view.filter;
        ui.horizontal_wrapped(|ui| {
            for (status, name) in FILTERS {
                let label = if complete {
                    let count = board
                        .rows
                        .iter()
                        .filter(|row| row.lane.latest_report_status == Some(status))
                        .count();
                    format!("{name} {count}")
                } else {
                    name.to_owned()
                };
                if ui.selectable_label(chosen == Some(status), label).clicked() {
                    self.acts
                        .push(Act::Filter((chosen != Some(status)).then_some(status)));
                }
            }
        });
    }

    fn row(
        &mut self,
        ui: &mut Ui,
        board: &BoardView<'_>,
        row: &RowView<'_>,
        entries: &LaneEntries,
        wide: bool,
    ) {
        keep_ids(ui, ("lane", row.lane.lane_id.as_str()), |ui| {
            soft_frame(palette().SURFACE).show(ui, |ui| {
                ui.set_width(ui.available_width());
                if wide {
                    self.one_line(ui, board, row, entries);
                } else {
                    self.stacked(ui, board, row, entries);
                }
                if row.tree.is_some() {
                    ui.separator();
                    if wide {
                        ui.columns(2, |columns| {
                            self.progress(&mut columns[0], row);
                            self.lane(&mut columns[1], board.lead, row, entries);
                        });
                    } else {
                        self.progress(ui, row);
                        keep_ids(ui, "lanes-card", |ui| {
                            self.lane(ui, board.lead, row, entries);
                        });
                    }
                }
            });
        });
    }

    fn one_line(
        &mut self,
        ui: &mut Ui,
        board: &BoardView<'_>,
        row: &RowView<'_>,
        entries: &LaneEntries,
    ) {
        let part = ui.available_width() * WIDE_PART;
        // The actions keep the right edge: what arrives for the row later must not move one
        // under a pointer that is about to press another.
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::TOP), |ui| {
                self.actions(ui, row.lane);
                self.caret(ui, row);
                let rest = Layout::left_to_right(Align::Center).with_main_wrap(true);
                ui.with_layout(rest, |ui| {
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                    status(ui, row.lane);
                    within(ui, part, |ui| self.title(ui, row, true));
                    policy_badge(ui, policy_word(row.lane.policy));
                    self.needs_you(ui, &board.attention, row.lane, entries);
                    ui.label(muted(age(row.lane.last_activity_at)));
                    if let Some(preview) = preview(row.lane) {
                        within(ui, part, |ui| {
                            ui.add(Label::new(muted(preview)).truncate());
                        });
                    }
                    milestones(ui, row);
                    // Marks and their count wrap to a next line together.
                    if subagent_runs(row).next().is_some() {
                        within(ui, part, |ui| run_strip(ui, row));
                    } else {
                        run_strip(ui, row);
                    }
                });
            });
        });
    }

    fn stacked(
        &mut self,
        ui: &mut Ui,
        board: &BoardView<'_>,
        row: &RowView<'_>,
        entries: &LaneEntries,
    ) {
        // The actions keep the right edge of the badges' line, so that the title has the whole
        // width below them.
        ui.horizontal(|ui| {
            status(ui, row.lane);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                self.actions(ui, row.lane);
                self.caret(ui, row);
            });
        });
        ui.scope(|ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            self.title(ui, row, false);
        });
        ui.horizontal_wrapped(|ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            policy_badge(ui, policy_word(row.lane.policy));
            self.needs_you(ui, &board.attention, row.lane, entries);
            ui.label(muted(age(row.lane.last_activity_at)));
        });
        if let Some(preview) = preview(row.lane) {
            ui.add(Label::new(muted(preview)).wrap());
        }
        if row.progress.is_some() {
            ui.horizontal_wrapped(|ui| milestones(ui, row));
        }
        ui.horizontal_wrapped(|ui| run_strip(ui, row));
    }

    /// The lane's thread title with its objective: the button, named by the objective, that
    /// expands the row as the caret does.
    fn title(&mut self, ui: &mut Ui, row: &RowView<'_>, truncate: bool) {
        let objective = objective(row.lane);
        let title = self
            .cache
            .threads
            .get(row.lane.thread_id.as_str())
            .map(|thread| thread.title.as_str());
        let mut job = LayoutJob::default();
        let style = ui.style().clone();
        let mut append = |text: RichText| {
            text.append_to(
                &mut job,
                &style,
                egui::FontSelection::Default,
                Align::Center,
            );
        };
        match title {
            Some(title) => {
                append(medium(title));
                append(muted(format!("  {objective}")));
            }
            None => append(medium(objective)),
        }
        let button = ghost(job);
        let button = if truncate { button.truncate() } else { button };
        let response = ui.add(button);
        accessible(&response, objective);
        if response.clicked() {
            self.acts.push(Act::Toggle(row.lane.lane_id.clone()));
        }
    }

    fn caret(&mut self, ui: &mut Ui, row: &RowView<'_>) {
        let (icon, label) = if row.tree.is_some() {
            (icons::CARET_DOWN, "Collapse lane")
        } else {
            (icons::CARET_RIGHT, "Expand lane")
        };
        if icon_button(ui, icon, label).clicked() {
            self.acts.push(Act::Toggle(row.lane.lane_id.clone()));
        }
    }

    /// The only `Needs you` of the board: what [`lane_entries`] says waits for the person,
    /// opening it in Decisions.
    fn needs_you(
        &mut self,
        ui: &mut Ui,
        attention: &AttentionSummary<'_>,
        lane: &LaneSummary,
        entries: &LaneEntries,
    ) {
        let jump = match entries {
            LaneEntries::Exact(entries) if !entries.is_empty() => {
                badge_button(ui, format!("Needs you · {}", entries.len()))
            }
            LaneEntries::Partial { entries, .. } if !entries.is_empty() => {
                badge_button(ui, "Needs you ›".to_owned())
            }
            LaneEntries::Partial { .. } => ui.add(ghost(muted("Attention unclear ›"))),
            LaneEntries::Unknown => {
                ui.add(Label::new(muted("Attention ?")).sense(Sense::hover()))
                    .on_hover_text(unknown_reason(attention, &lane.lane_id));
                return;
            }
            LaneEntries::Exact(_) => return,
        };
        if jump.clicked() {
            self.acts.push(Act::Jump(lane.lane_id.clone()));
        }
    }

    fn actions(&mut self, ui: &mut Ui, lane: &LaneSummary) {
        if lane.policy == LaneManagementPolicy::Detached {
            return;
        }
        // Read from the left: discard, complete, detach, whichever side the row fills from.
        let mut actions = [
            Some(CloseChoice::Discard),
            Some(CloseChoice::Complete),
            None,
        ];
        if ui.layout().prefer_right_to_left() {
            actions.reverse();
        }
        for action in actions {
            let Some(choice) = action else {
                if action_icon(ui, icons::LINK_BREAK, "Detach lane", "Detach lane").clicked() {
                    self.acts.push(Act::Manage {
                        label: "Detach lane",
                        lane: lane.lane_id.clone(),
                        revision: lane.management_revision,
                        action: LaneManagementAction::Detach,
                    });
                }
                continue;
            };
            let icon = match choice {
                CloseChoice::Discard => icons::X_CIRCLE,
                CloseChoice::Complete => icons::CHECK_CIRCLE,
            };
            let name = choice.menu_label();
            if action_icon(ui, icon, name, &format!("{name} — {MEANING}")).clicked() {
                self.acts.push(Act::Close {
                    lane: lane.lane_id.clone(),
                    choice,
                    title: lane.objective_preview.clone(),
                });
            }
        }
    }

    /// The lane thread's plan and its runs.
    fn progress(&mut self, ui: &mut Ui, row: &RowView<'_>) {
        ui.label(medium("Milestones"));
        match row.tree {
            None => {}
            Some(TreeView::Loading) => {
                ui.label(muted("Reading milestones…"));
            }
            Some(TreeView::Failed(reason)) => {
                warning(ui, format!("Could not read the plan: {reason}"));
            }
            Some(TreeView::Loaded {
                nodes,
                stale,
                error,
            }) => {
                if let Some(reason) = error {
                    warning(ui, format!("Could not read the plan: {reason}"));
                }
                if stale {
                    ui.label(muted("(may be out of date)"));
                }
                if nodes.is_empty() {
                    ui.label(muted("No plan yet"));
                }
                for node in nodes {
                    self.node(ui, &row.lane.thread_id, nodes, node);
                }
            }
        }
        ui.add_space(SP_2);
        ui.label(medium("Run activity"));
        if row.runs.is_empty() {
            ui.label(muted("No runs"));
        }
        for run in &row.runs {
            ui.horizontal_wrapped(|ui| {
                let phase = run_phase(run);
                phase_circle(ui, Some(phase));
                ui.label(role_name(run.role));
                ui.label(muted(phase_word(phase)));
            });
        }
    }

    fn node(&self, ui: &mut Ui, thread: &ThreadId, nodes: &[PlanNodeView], node: &PlanNodeView) {
        ui.horizontal_wrapped(|ui| {
            ui.add_space(f32::from(u16::try_from(node.depth).unwrap_or(u16::MAX)) * SP_3);
            match node.status {
                Some(status) => {
                    let (glyph, name, color) = status_style(status);
                    let mark =
                        ui.add(Label::new(RichText::new(glyph).color(color)).sense(Sense::hover()));
                    mark.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, name));
                    mark.on_hover_text(name);
                }
                None => {
                    ui.label(muted("•"));
                }
            }
            ui.add(Label::new(node.title.as_str()).wrap());
            let runs = if node.child_count == 0 {
                u32::from(matches!(node.link, Some(PlanNodeLink::Run { .. })))
            } else {
                subtree_runs(nodes, &node.task_id)
            };
            if runs > 0 {
                let plural = if runs == 1 { "" } else { "s" };
                ui.label(muted(format!("{runs} run{plural}")));
            }
            if let Some(PlanNodeLink::Run { run }) = &node.link
                && link_phase(self.cache, thread, run).is_some()
                && let Some(run) = self.cache.runs.get(run.as_str())
            {
                phase_circle(ui, Some(run_phase(run)));
            }
        });
    }

    /// The lane's own card: its policy, the latest report of the held detail and what to do.
    fn lane(&mut self, ui: &mut Ui, lead: &ThreadId, row: &RowView<'_>, entries: &LaneEntries) {
        let feature = self.feature;
        let cache = self.cache;
        let lane = row.lane;
        self.management(ui, lane);
        let held = feature.detail(&lane.lane_id);
        // Only a detail read since the latest change, of the relation the row shows.
        let detail = held.and_then(|held| {
            held.detail.filter(|detail| {
                !held.stale
                    && detail.summary.lane_id == lane.lane_id
                    && detail.summary.lead_thread_id == lane.lead_thread_id
                    && detail.summary.management_revision == lane.management_revision
            })
        });
        let summary = detail.map_or(lane, |detail| &detail.summary);
        let project = |thread: &ThreadId| {
            cache
                .threads
                .get(thread.as_str())
                .map(|thread| thread.project.clone())
        };
        let lane_project = project(&summary.thread_id);
        let lead_project = project(lead);
        let root = feature
            .lead_root
            .root
            .clone()
            .filter(|_| summary.lead_thread_id.as_ref() == Some(lead));
        surface_frame(palette().SURFACE_RAISED).show(ui, |ui| {
            let objective = summary.objective_preview.trim();
            let heading = ui
                .add(
                    Label::new(h3(if objective.is_empty() {
                        "Lane"
                    } else {
                        objective
                    }))
                    .wrap()
                    .sense(Sense::hover()),
                )
                .on_hover_text(format!(
                    "{} · management revision {} · brief revision {} · generation {}",
                    summary.lane_id.as_str(),
                    summary.management_revision.0,
                    summary.brief_revision.0,
                    summary.generation.0
                ));
            if feature.view.reveal.as_ref() == Some(&lane.lane_id) {
                reveal_once(ui, "lanes-detail", feature.view.reveal_serial, heading.rect);
            }
            let view = LaneCardView {
                lead,
                summary,
                detail,
                can_resume: root.is_some(),
                status: "",
            };
            let refs = LaneRefs {
                cache,
                selected: lead_project.as_ref().map(|project| (project, lead)),
                asked: &mut *self.asked,
                in_place: Some(&mut *self.pictures),
                lane: Some(BoardLane {
                    lead,
                    lane_thread: &lane.thread_id,
                    grant: feature.lane_grant(&lane.thread_id),
                    pages: &mut *self.pages,
                }),
            };
            let choice = lane_body(ui, &view, CardPlace::LanesTab, refs);
            if detail.is_none() {
                match held.and_then(|held| held.error) {
                    Some(reason) => warning(ui, format!("Could not read the report: {reason}")),
                    None => {
                        ui.label(muted("Reading the latest report…"));
                    }
                }
            }
            if let (Some(CardChoice::ResumeNotifications), Some(root)) = (choice, root) {
                self.acts.push(Act::Resume {
                    lane: summary.lane_id.clone(),
                    revision: summary.management_revision,
                    root,
                });
            }
            keep_ids(ui, "lanes-links", |ui| {
                ui.horizontal_wrapped(|ui| {
                    if let Some(project) = lane_project
                        && ui.add(ghost("Open lane")).clicked()
                    {
                        self.acts.push(Act::OpenLane {
                            project,
                            thread: summary.thread_id.clone(),
                        });
                    }
                    let waits = match entries {
                        LaneEntries::Exact(entries) => !entries.is_empty(),
                        LaneEntries::Partial { .. } => true,
                        LaneEntries::Unknown => false,
                    };
                    if waits && ui.add(ghost("Show in Decisions")).clicked() {
                        self.acts.push(Act::Jump(lane.lane_id.clone()));
                    }
                });
            });
        });
    }

    fn management(&mut self, ui: &mut Ui, lane: &LaneSummary) {
        ui.horizontal_wrapped(|ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            if lane.policy == LaneManagementPolicy::Detached {
                policy_badge(ui, policy_word(lane.policy));
            } else {
                // The selection is the core's policy; a click only asks to change it.
                for (shown, name, policy) in [
                    (
                        "All reports",
                        "Report milestones (attached)",
                        ManagedLanePolicy::Attached,
                    ),
                    (
                        "Summary",
                        "Report completion only (summary)",
                        ManagedLanePolicy::Summary,
                    ),
                ] {
                    let selected = policy_is(lane.policy, policy);
                    if policy_choice(ui, shown, name, selected).clicked() && !selected {
                        self.acts.push(Act::Manage {
                            label: "Lane policy",
                            lane: lane.lane_id.clone(),
                            revision: lane.management_revision,
                            action: LaneManagementAction::SetPolicy { policy },
                        });
                    }
                }
            }
            ui.label(muted(start_label(lane.start)));
        });
    }

    /// The records with a problem, above the lanes: a thread that leads no lane shows them
    /// too. Hidden once the read is answered with no record and no further page.
    fn record_issues(&mut self, ui: &mut Ui) {
        let feature = self.feature;
        let Some(thread) = feature.thread.as_ref() else {
            return;
        };
        let held = &feature.record_issues;
        let reading = feature.record_issues_reading();
        if let Some(reason) = &held.failure {
            warning(
                ui,
                format!("Could not read lane notices to check: {reason}"),
            );
            if reading {
                loading(ui);
            } else if ui.button("Retry").clicked() {
                self.acts.push(Act::RetryRecordIssues);
            }
            return;
        }
        let more = held.next.is_some();
        if held.items.is_empty() && !more {
            // Nothing is known of the records until the first page arrives.
            if !held.answered() {
                ui.label(muted("Reading lane notices to check…"));
            }
            return;
        }
        let title = format!(
            "Lane notices to check · {} shown{}",
            held.items.len(),
            if more { ", more to show" } else { "" }
        );
        let open = feature.view.record_issues_open.contains(thread);
        let caret = if open {
            icons::CARET_DOWN
        } else {
            icons::CARET_RIGHT
        };
        let toggle = ui.add(ghost(format!("{caret} {title}")));
        accessible(&toggle, &title);
        if toggle.clicked() {
            self.acts.push(Act::ToggleRecordIssues);
        }
        if !open {
            return;
        }
        ui.add(Label::new(muted(record_issues::EXPLANATION)).wrap());
        for record in &held.items {
            ui.add(Label::new(record_issues::line(record)).wrap());
        }
        ui.horizontal_wrapped(|ui| {
            if more {
                if reading {
                    loading(ui);
                } else if ui.button("Show more").clicked() {
                    self.acts.push(Act::MoreRecordIssues);
                }
            }
            if ui.button("Check again").clicked() {
                self.acts.push(Act::CheckRecordIssuesAgain);
            }
        });
    }

    /// The detached lanes of the lead, folded. Their number is exact only for a list read to
    /// its end with every lane readable.
    fn detached(&mut self, ui: &mut Ui, window: &mut ListWindow) {
        let feature = self.feature;
        let Some(lead) = feature.thread.as_ref() else {
            return;
        };
        let held = feature.detached.len();
        if held == 0 {
            return;
        }
        let exact = feature.detached_pages > 0
            && feature.detached_next.is_none()
            && feature.detached_failure.is_none()
            && feature.detached_unreadable.is_none()
            && !feature.detached_reading();
        let title = if exact {
            format!("Detached lanes · {held}")
        } else {
            format!("Detached lanes · {held} shown")
        };
        let open = feature.view.detached_open.contains(lead);
        let caret = if open {
            icons::CARET_DOWN
        } else {
            icons::CARET_RIGHT
        };
        let toggle = ui.add(ghost(format!("{caret} {title}")));
        accessible(&toggle, &title);
        if toggle.clicked() {
            self.acts.push(Act::ToggleDetached);
        }
        if !open {
            return;
        }
        let pitch = row_pitch(ui, 1);
        let shown = window.visible(held, pitch);
        for lane in &feature.detached[..shown] {
            self.detached_row(ui, lane);
        }
        let failed = feature.detached_failure.is_some();
        let tail = Tail {
            unshown: shown < held,
            more: feature.detached_next.is_some() && !failed,
            reading: feature.detached_reading(),
            // The failure and its button are above the fold, which may be closed.
            failure: None,
            finished: !failed,
            end_note: None,
            retry: "Retry loading detached lanes",
        };
        match list_tail(ui, &tail) {
            TailAction::Reveal => {
                window.reveal(pitch);
                ui.ctx().request_repaint();
            }
            TailAction::Next => self.acts.push(Act::MoreDetached),
            TailAction::Retry | TailAction::None => {}
        }
    }

    fn detached_row(&mut self, ui: &mut Ui, detached: &LaneSummary) {
        ui.push_id(("detached", detached.lane_id.as_str()), |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("Detached: {}", detached.objective_preview));
                if detached.latest_report_unreadable {
                    report_unreadable_badge(ui);
                }
                if self.feature.reattach.is_none()
                    && ui
                        .add(ghost("Reattach"))
                        .on_hover_text("Make this thread the lane's lead again")
                        .clicked()
                {
                    self.acts.push(Act::Reattach {
                        lane: detached.lane_id.clone(),
                        name: detached.objective_preview.clone(),
                    });
                }
            });
        });
    }
}

/// Draws `contents` with ids that do not depend on what is drawn above it. egui numbers widgets
/// in the order they are drawn and drops a press whose widget has another id at the release, so
/// a row that a read adds or takes away would swallow the clicks on what is below it.
fn keep_ids(ui: &mut Ui, salt: impl AsIdSalt, contents: impl FnOnce(&mut Ui)) {
    let id = ui.scope_id().with(salt);
    ui.scope_builder(UiBuilder::new().scope_id(id), contents);
}

fn loading(ui: &mut Ui) {
    ui.horizontal(|ui| {
        spinner(ui);
        ui.label(muted("Loading…"));
    });
}

fn warning(ui: &mut Ui, line: String) {
    ui.add(Label::new(RichText::new(line).color(palette().WARNING_FG)).wrap());
}

fn bar(ui: &mut Ui, done: u32, total: u32, width: f32) {
    let fraction = if total == 0 {
        0.0
    } else {
        done as f32 / total as f32
    };
    ui.add(
        egui::ProgressBar::new(fraction)
            .desired_width(width)
            .desired_height(7.0),
    );
}

/// Draws one part of a wide row in at most `width`.
fn within(ui: &mut Ui, width: f32, part: impl FnOnce(&mut Ui)) {
    ui.allocate_ui_with_layout(
        vec2(width, ui.spacing().interact_size.y),
        Layout::left_to_right(Align::Center),
        part,
    );
}

fn objective(lane: &LaneSummary) -> &str {
    let objective = lane.objective_preview.trim();
    if objective.is_empty() {
        "Lane"
    } else {
        objective
    }
}

fn status(ui: &mut Ui, lane: &LaneSummary) {
    match lane.latest_report_status {
        Some(status) => {
            status_badge(ui, status);
        }
        None if lane.latest_report_unreadable => {
            report_unreadable_badge(ui);
        }
        None => {}
    }
    if let Some(current) = &lane.current_close {
        close::badge(ui, current);
    }
}

fn preview(lane: &LaneSummary) -> Option<String> {
    let seq = lane.latest_report_seq?;
    let preview = lane.latest_report_preview.as_deref()?;
    let line = preview.lines().next().unwrap_or_default();
    Some(format!("#{} · {line}", seq.0))
}

fn milestones(ui: &mut Ui, row: &RowView<'_>) {
    if let Some(progress) = row.progress {
        ui.label(muted(format!(
            "Milestones {}/{}",
            progress.completed, progress.total
        )));
        bar(ui, progress.completed, progress.total, ROW_BAR);
    }
}

/// The runs of the lane that another of its runs delegated.
fn subagent_runs<'a>(row: &'a RowView<'_>) -> impl Iterator<Item = &'a RunSummary> {
    row.runs
        .iter()
        .copied()
        .filter(|run| run.parent_run.is_some())
}

/// A mark for each subagent run of the lane, and how many of them run.
fn run_strip(ui: &mut Ui, row: &RowView<'_>) {
    let subagents: Vec<&RunSummary> = subagent_runs(row).collect();
    if subagents.is_empty() {
        ui.label(muted("No subagent runs"));
        return;
    }
    for run in subagents.iter().take(STRIP_MARKS) {
        phase_circle(ui, Some(run_phase(run)));
    }
    if subagents.len() > STRIP_MARKS {
        ui.label(muted(format!("+{}", subagents.len() - STRIP_MARKS)));
    }
    let running = subagents
        .iter()
        .filter(|run| run.phase == RunPhase::Running)
        .count();
    ui.label(muted(format!("· {running} running")));
}

/// A run's phase in words. A run that asks is not said to "need you": on the board that is
/// the badge that opens Decisions.
fn phase_word(phase: ThreadRunPhase) -> &'static str {
    match phase {
        ThreadRunPhase::Question => "Asks a question",
        ThreadRunPhase::Approval => "Asks for approval",
        other => phase_label(other),
    }
}

/// Why nothing may be said of `lane`'s attention.
fn unknown_reason(attention: &AttentionSummary<'_>, lane: &LaneId) -> String {
    if let Some(reason) = attention.failure {
        return reason.to_owned();
    }
    let grouped = attention.groups().any(|view| view.group.lane == *lane);
    let reason = if attention.loading {
        "Reading lane attention…"
    } else if !attention.listed {
        "Not read yet"
    } else if grouped {
        "Being updated"
    } else if attention.more {
        "Not on the loaded attention pages"
    } else {
        "Not in the attention listing"
    };
    reason.to_owned()
}

/// A badge that is pressed.
fn badge_button(ui: &mut Ui, text: String) -> egui::Response {
    let colors = palette();
    ui.add(
        Button::new(medium(text).size(FONT_BADGE).color(colors.QUESTION_FG))
            .fill(colors.QUESTION_SURFACE)
            .corner_radius(CornerRadius::same(R_PILL)),
    )
}

/// An icon-only row action named `label` for assistive technology, with `hover` as its tooltip.
fn action_icon(ui: &mut Ui, icon: &str, label: &str, hover: &str) -> egui::Response {
    let side = ROW_DENSE - SP_1;
    let response = ui.add(ghost(icon_text(icon)).min_size(vec2(side, side)));
    accessible(&response, label);
    response.on_hover_text(hover)
}

/// One side of the report-policy choice: `shown` is painted, `name` is what assistive
/// technology reads, together with whether it is the selected one.
fn policy_choice(ui: &mut Ui, shown: &str, name: &str, selected: bool) -> egui::Response {
    let response = ui.add(Button::selectable(selected, shown));
    let enabled = response.enabled();
    response
        .widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, enabled, selected, name));
    response.on_hover_text("Who receives this lane's reports")
}

fn policy_is(policy: LaneManagementPolicy, target: ManagedLanePolicy) -> bool {
    matches!(
        (policy, target),
        (LaneManagementPolicy::Attached, ManagedLanePolicy::Attached)
            | (LaneManagementPolicy::Summary, ManagedLanePolicy::Summary)
    )
}

fn start_label(start: LaneStartState) -> &'static str {
    match start {
        LaneStartState::NotStarted => "not started",
        LaneStartState::StartBlocked => "start blocked",
        LaneStartState::OperatorStopped => "stopped (can resume)",
        LaneStartState::Started => "started",
    }
}
