//! The drawing of Decisions.

use egui::{Align, Label, Response, RichText, Ui, vec2};
use workbench_protocol::{
    ids::{QuestionGroupId, ThreadId},
    lane_attention::{LaneAttentionAction, LaneAttentionItemId, LaneId},
    views::ApprovalView,
};

use super::classify::{Listing, Notice, Waiting, classify};
use super::entries::{Entry, LaneEntries};
use super::item::{self, Asked};
use super::{Act, Target};
use crate::core_client::cache::Cache;
use crate::core_client::conversation::{self, ConversationPane};
use crate::core_client::features::lanes::{AttentionSummary, LanesFeature};
use crate::core_client::features::{Navigation, Selection};
use crate::core_client::questions::{
    self, Drawn, GroupState, QuestionGroup,
    card::{CardView, Fit, group_card},
};
use crate::core_client::ref_chips::{age, lane_name};
use crate::core_client::shell::Effect;
use crate::panes::lane_widgets::{attention_tag, attention_tag_label};
use crate::theme::icons;
use crate::theme::text::{h3, muted};
use crate::theme::tokens::*;
use crate::theme::widgets::{badge, empty_state, ghost};

pub(super) struct Input<'a, 'l> {
    pub pane: &'a mut ConversationPane,
    pub cache: &'a Cache,
    pub lanes: Option<&'l LanesFeature>,
    pub selection: &'a Selection,
    pub connected: bool,
    pub effects: &'a mut Vec<Effect>,
    pub acts: &'a mut Vec<Act>,
}

/// Where the target of a jump is in this pass.
enum Resolved {
    Group(QuestionGroupId),
    Item(LaneAttentionItemId),
    Notice(LaneId),
    /// Why there is nothing of the lane to show, above the list.
    Line(String),
    /// The same, above the button that reads more lanes.
    Footer(String),
    /// No target, or one that has not arrived.
    None,
}

struct View<'a, 'l> {
    input: Input<'a, 'l>,
    resolved: Resolved,
    /// The target was drawn and scrolled to.
    reached: bool,
    navigation: Option<Navigation>,
}

pub(super) fn show(ui: &mut Ui, input: Input<'_, '_>) -> Option<Navigation> {
    let cache = input.cache;
    let lanes = input.lanes;
    let selected = input.selection.thread.as_ref();
    let attention = selected.and_then(|thread| lanes.and_then(|l| l.attention(thread)));
    let listing = classify(cache, selected, attention.as_ref(), |lane| {
        lanes.and_then(|l| l.relation(lane))
    });
    let mut view = View {
        input,
        resolved: Resolved::None,
        reached: false,
        navigation: None,
    };
    view.resolve(ui, &listing, attention.as_ref());
    // An expanded item that a settled listing no longer draws is closed, however incomplete
    // the list is otherwise: it left its lane, or its page was dropped. Left open it would
    // keep its lane's report read and one of the places for open reports.
    if attention.as_ref().is_some_and(|a| a.listed && !a.loading) {
        let listed: Vec<_> = listing.waiting.iter().map(|w| w.item.id.clone()).collect();
        let gone: Vec<_> = view
            .input
            .pane
            .decisions
            .open_items
            .iter()
            .filter(|id| !listed.contains(id))
            .cloned()
            .collect();
        for id in gone {
            view.input.pane.decisions.close_item(&id);
        }
    }
    egui::ScrollArea::vertical()
        .id_salt("decisions")
        .auto_shrink([false, false])
        .show(ui, |ui| view.body(ui, &listing, attention.as_ref()));
    view.finish_jump();
    view.navigation
}

impl View<'_, '_> {
    /// Finds the jump's target, unfolds what holds it and notes what to scroll to.
    fn resolve(
        &mut self,
        ui: &Ui,
        listing: &Listing<'_>,
        attention: Option<&AttentionSummary<'_>>,
    ) {
        let held = crate::core_client::reads_held(ui.ctx());
        let cache = self.input.cache;
        let lanes = self.input.lanes;
        let state = &mut self.input.pane.decisions;
        let Some(jump) = &state.jump else {
            return;
        };
        let group_at =
            |groups: &[QuestionGroup<'_>], id: &QuestionGroupId| groups.iter().any(|g| g.id == id);
        self.resolved = match &jump.target {
            Target::Group(id) => {
                let id = id.clone();
                if group_at(&listing.from_lead, &id) || group_at(&listing.from_lanes, &id) {
                } else if group_at(&listing.other_groups, &id) {
                    state.other_open = true;
                } else if group_at(&listing.answered, &id) {
                    state.answered_open = true;
                } else {
                    return;
                }
                state.open_groups.insert(id.clone());
                Resolved::Group(id)
            }
            Target::Lane(lane) => {
                let lane = lane.clone();
                if self.input.selection.thread.is_none() {
                    return;
                }
                let name = item::lane_label(cache, lanes, &lane);
                let failure = attention.and_then(|a| a.failure);
                match listing.lanes.get(&lane) {
                    Some(read) => match (read.entries().first(), read) {
                        (Some(Entry::Group(id)), _) => {
                            state.open_groups.insert(id.clone());
                            Resolved::Group(id.clone())
                        }
                        (Some(Entry::Item(id)), _) => {
                            let report = listing
                                .waiting
                                .iter()
                                .find(|w| w.item.id == *id)
                                .and_then(|w| item::report_of(w.item))
                                .map(|_| lane.clone());
                            state.open_item(id.clone(), report);
                            Resolved::Item(id.clone())
                        }
                        (None, LaneEntries::Partial { .. }) => Resolved::Notice(lane),
                        (None, LaneEntries::Exact(_)) => {
                            Resolved::Line(format!("Nothing from {name} waits on you now"))
                        }
                        (None, LaneEntries::Unknown) => Resolved::Line(match failure {
                            Some(reason) => format!("Attention ? — {reason}"),
                            None => format!("Attention ? — {name} is being updated"),
                        }),
                    },
                    None => {
                        let listed = attention.is_some_and(|a| a.listed);
                        if attention.is_some_and(|a| a.loading) && !held {
                            Resolved::Line(format!("Reading {name}'s attention…"))
                        } else if let Some(reason) = failure {
                            Resolved::Line(format!("Attention ? — {reason}"))
                        } else if listed && attention.is_some_and(|a| a.more) {
                            Resolved::Footer(format!("{name} is not on the loaded attention pages"))
                        } else if listed {
                            Resolved::Line(format!(
                                "Attention ? — {name} is not in the attention listing"
                            ))
                        } else {
                            Resolved::Line(format!("Attention ? — {name} is not read yet"))
                        }
                    }
                }
            }
        };
    }

    /// A target that was reached is done with; a line stays with its lane.
    fn finish_jump(&mut self) {
        if !self.reached {
            return;
        }
        let state = &mut self.input.pane.decisions;
        match self.resolved {
            Resolved::Line(_) | Resolved::Footer(_) => {
                if let Some(jump) = &mut state.jump {
                    jump.shown = true;
                }
            }
            _ => state.jump = None,
        }
    }

    fn scroll_to(&mut self, response: &Response) {
        response.scroll_to_me(Some(Align::TOP));
        self.reached = true;
    }

    fn body(
        &mut self,
        ui: &mut Ui,
        listing: &Listing<'_>,
        attention: Option<&AttentionSummary<'_>>,
    ) {
        let cache = self.input.cache;
        questions::card::legacy_notice(ui, cache, None);
        ui.horizontal_wrapped(|ui| {
            ui.label(h3("Needs your decision"));
            let by_lane = &mut self.input.pane.decisions.by_lane;
            if ui.selectable_label(!*by_lane, "By kind").clicked() {
                *by_lane = false;
            }
            if ui.selectable_label(*by_lane, "By lane").clicked() {
                *by_lane = true;
            }
        });
        if let Resolved::Line(line) = &self.resolved {
            let response =
                ui.add(Label::new(RichText::new(line).color(palette().WARNING_FG)).wrap());
            if !self.line_shown() {
                self.scroll_to(&response);
            }
        }
        let selected = self.input.selection.thread.is_some();
        let folded = listing.other_groups.len() + listing.other_approvals.len();
        if listing.nothing_current() && listing.incomplete.is_none() {
            if folded == 0 && listing.answered.is_empty() {
                empty_state(
                    ui,
                    "Nothing needs you",
                    "Questions, approvals and lanes that wait for you appear here.",
                    None,
                );
                return;
            }
            if selected {
                ui.add(Label::new(muted("Nothing of this thread needs you")).wrap());
            }
        }
        if selected {
            if self.input.pane.decisions.by_lane {
                self.by_lane(ui, listing);
                if !listing.waiting.is_empty() || listing.incomplete.is_some() {
                    ui.add_space(SP_2);
                    self.waiting_heading(ui, listing);
                }
            } else {
                self.by_kind(ui, listing);
            }
            self.footer(ui, attention);
        }
        self.other(ui, listing);
        self.answered(ui, listing);
    }

    fn line_shown(&self) -> bool {
        self.input
            .pane
            .decisions
            .jump
            .as_ref()
            .is_some_and(|jump| jump.shown)
    }

    fn by_kind(&mut self, ui: &mut Ui, listing: &Listing<'_>) {
        if !listing.from_lead.is_empty() {
            heading(ui, format!("From your lead · {}", listing.from_lead.len()));
            for group in &listing.from_lead {
                self.group_row(ui, group);
            }
        }
        if !listing.from_lanes.is_empty() {
            heading(
                ui,
                format!("Questions from lanes · {}", listing.from_lanes.len()),
            );
            for group in &listing.from_lanes {
                self.group_row(ui, group);
            }
        }
        if !listing.approvals.is_empty() {
            heading(ui, format!("Approvals · {}", listing.approvals.len()));
            for approval in &listing.approvals {
                self.approval_row(ui, approval);
            }
        }
        if !listing.waiting.is_empty()
            || !listing.notices.is_empty()
            || listing.incomplete.is_some()
        {
            ui.add_space(SP_2);
            self.waiting_heading(ui, listing);
            for waiting in &listing.waiting {
                self.item_row(ui, waiting);
            }
            for notice in &listing.notices {
                self.notice_row(ui, notice);
            }
        }
    }

    fn waiting_heading(&mut self, ui: &mut Ui, listing: &Listing<'_>) {
        let count = listing.waiting.len();
        match &listing.incomplete {
            None => {
                ui.label(h3(format!("Lanes waiting on you · {count}")));
            }
            Some(reason) => {
                ui.label(h3(format!("Lanes waiting on you · {count} shown")));
                ui.add(Label::new(muted(reason.as_str())).wrap());
            }
        }
    }

    /// The same rows, the lead's first and then each lane's together.
    fn by_lane(&mut self, ui: &mut Ui, listing: &Listing<'_>) {
        enum Row<'l, 'a> {
            Group(&'l QuestionGroup<'a>),
            Approval(&'a ApprovalView),
            Waiting(&'l Waiting<'a>),
            Notice(&'l Notice),
        }
        let cache = self.input.cache;
        let lanes = self.input.lanes;
        let lead = self.input.selection.thread.as_ref();
        let of_thread = |thread: &ThreadId| {
            (
                lead != Some(thread),
                lane_name(cache, thread),
                thread.to_string(),
            )
        };
        let of_lane = |lane: &LaneId| {
            item::lane_thread(lanes, lane).map_or_else(
                || (true, lane.to_string(), lane.to_string()),
                |thread| of_thread(&thread),
            )
        };
        let mut rows: Vec<((bool, String, String), Row<'_, '_>)> = Vec::new();
        for group in listing.from_lead.iter().chain(&listing.from_lanes) {
            rows.push((of_thread(group.thread()), Row::Group(group)));
        }
        for approval in &listing.approvals {
            rows.push((of_thread(&approval.thread), Row::Approval(approval)));
        }
        for waiting in &listing.waiting {
            rows.push((of_lane(&waiting.item.lane), Row::Waiting(waiting)));
        }
        for notice in &listing.notices {
            rows.push((of_lane(&notice.lane), Row::Notice(notice)));
        }
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        let mut current = None;
        for (key, row) in rows {
            if current.as_ref() != Some(&key) {
                heading(ui, key.1.clone());
                current = Some(key);
            }
            match row {
                Row::Group(group) => self.group_row(ui, group),
                Row::Approval(approval) => self.approval_row(ui, approval),
                Row::Waiting(waiting) => self.item_row(ui, waiting),
                Row::Notice(notice) => self.notice_row(ui, notice),
            }
        }
    }

    fn footer(&mut self, ui: &mut Ui, attention: Option<&AttentionSummary<'_>>) {
        if let Resolved::Footer(line) = &self.resolved {
            let response = ui.add(Label::new(muted(line.as_str())).wrap());
            if !self.line_shown() {
                self.scroll_to(&response);
            }
        }
        let Some(attention) = attention else {
            return;
        };
        if attention.more && ui.button("Show more").clicked() {
            self.input.acts.push(Act::MoreAttention);
        }
        if let Some(failure) = attention.failure {
            let line = format!("Could not read lane attention: {failure}");
            ui.add(Label::new(RichText::new(line).color(palette().WARNING_FG)).wrap());
        }
        if attention.loading {
            ui.label(muted("Reading lane attention…"));
        }
        if attention.unlisted > 0 {
            ui.label(muted(format!(
                "{} more lanes not listed",
                attention.unlisted
            )));
        }
    }

    fn other(&mut self, ui: &mut Ui, listing: &Listing<'_>) {
        let count = listing.other_groups.len() + listing.other_approvals.len();
        if count == 0 {
            return;
        }
        let cache = self.input.cache;
        let mut threads: Vec<&ThreadId> = listing
            .other_groups
            .iter()
            .map(|g| g.thread())
            .chain(listing.other_approvals.iter().map(|a| &a.thread))
            .collect();
        // Those of one lead stay together.
        let key = |thread: &ThreadId| {
            let lead = cache
                .threads
                .get(thread.as_str())
                .and_then(|summary| summary.lead_thread.clone());
            (
                lead.clone().unwrap_or_else(|| thread.clone()),
                lead.is_some(),
                thread.clone(),
            )
        };
        threads.sort_by_key(|thread| key(thread));
        threads.dedup();
        let open = self.input.pane.decisions.other_open;
        let toggled = fold(ui, format!("Other conversations · {count}"), open, |ui| {
            for thread in threads {
                self.thread_link(ui, thread);
                for group in &listing.other_groups {
                    if group.thread() == thread {
                        self.group_row(ui, group);
                    }
                }
                for approval in &listing.other_approvals {
                    if approval.thread == *thread {
                        self.approval_row(ui, approval);
                    }
                }
            }
        });
        if toggled {
            self.input.pane.decisions.other_open = !open;
        }
    }

    fn answered(&mut self, ui: &mut Ui, listing: &Listing<'_>) {
        if listing.answered.is_empty() {
            return;
        }
        let open = self.input.pane.decisions.answered_open;
        let title = format!("Answered · {}", listing.answered.len());
        let toggled = fold(ui, title, open, |ui| {
            for group in &listing.answered {
                self.group_row(ui, group);
            }
        });
        if toggled {
            self.input.pane.decisions.answered_open = !open;
        }
    }

    fn thread_link(&mut self, ui: &mut Ui, thread: &ThreadId) {
        let summary = self.input.cache.threads.get(thread.as_str());
        let title = summary.map_or_else(|| thread.to_string(), |summary| summary.title.clone());
        let response = ui.add_sized(
            [ui.available_width(), row_height(ui)],
            ghost(RichText::new(format!("{title} ›"))).wrap(),
        );
        if response.clicked()
            && let Some(summary) = summary
        {
            self.navigation.get_or_insert(Navigation::SelectThread {
                project: summary.project.clone(),
                thread: summary.id.clone(),
            });
        }
    }

    fn group_row(&mut self, ui: &mut Ui, group: &QuestionGroup<'_>) {
        let cache = self.input.cache;
        let lane = cache
            .threads
            .get(group.thread().as_str())
            .is_some_and(|thread| thread.lane);
        let answered = group.state() == GroupState::Answered;
        let open = self.input.pane.decisions.open_groups.contains(group.id);
        ui.push_id(("decisions-group", group.id.as_str()), |ui| {
            let response = row(
                ui,
                if lane { "Lane question" } else { "From lead" },
                group.blocking() && !answered,
                group.title(),
                &self.group_line(group, lane, answered),
                open,
            );
            if response.clicked() {
                let open_groups = &mut self.input.pane.decisions.open_groups;
                if !open_groups.remove(group.id) {
                    open_groups.insert(group.id.clone());
                }
                ui.ctx().request_repaint();
            }
            if matches!(&self.resolved, Resolved::Group(id) if id == group.id) {
                self.scroll_to(&response);
            }
            if open {
                ui.indent("detail", |ui| self.group_detail(ui, group, lane));
            } else {
                self.input.pane.questions.want_context(
                    ui,
                    response.rect,
                    cache,
                    group,
                    Drawn::Folded,
                    self.input.connected,
                    self.input.effects,
                );
            }
        });
    }

    /// Where the group comes from, what is known to be attached and how far it is answered.
    fn group_line(&self, group: &QuestionGroup<'_>, lane: bool, answered: bool) -> String {
        let cache = self.input.cache;
        let mut parts = Vec::new();
        if lane {
            parts.push(lane_name(cache, group.thread()));
        }
        if group.members[0].routed_by_lead {
            parts.push("via lead".to_owned());
        }
        if let Some(context) = cache
            .question_contexts
            .get(group.id.as_str())
            .and_then(|context| context.loaded())
        {
            let attached = context
                .refs
                .iter()
                .filter(|r| r.origin != workbench_protocol::QuestionRefOrigin::Wake)
                .count();
            if attached > 0 {
                parts.push(format!("{attached} attached"));
            }
            if context.unreadable_refs > 0 {
                parts.push(format!("{} unreadable", context.unreadable_refs));
            }
            if let Some(wake) = &context.wake {
                parts.push(format!(
                    "woke on {}{}",
                    item::wake_phrase(wake),
                    item::wake_flags(wake)
                ));
            }
        }
        let size = group.members.len();
        parts.push(if answered {
            format!("{size}/{size} sent")
        } else {
            format!("{}/{size} typed", self.input.pane.questions.filled(group))
        });
        parts.join(" · ")
    }

    fn group_detail(&mut self, ui: &mut Ui, group: &QuestionGroup<'_>, lane: bool) {
        let cache = self.input.cache;
        if !lane && let Some(replaced) = &group.members[0].group.replaces {
            let line = format!(
                "Replaces an earlier question (asked {})",
                age(replaced.asked_at)
            );
            ui.add(Label::new(muted(icons::with_icon(icons::ARROWS_CLOCKWISE, line))).wrap());
        }
        let selection = self.input.selection;
        let selected = selection.project.as_ref().zip(selection.thread.as_ref());
        let asked = Asked {
            cache,
            group: group.id,
            thread: group.thread(),
            lane,
            selected,
        };
        let extras = |ui: &mut Ui, effects: &mut Vec<Effect>| item::asked(ui, &asked, effects);
        let view = CardView {
            cache,
            connected: self.input.connected,
            details: false,
            place: "decisions",
            selected,
            extras: Some(&extras),
        };
        group_card(
            ui,
            &mut self.input.pane.questions,
            group,
            &view,
            Fit::Content,
            self.input.effects,
        );
    }

    fn approval_row(&mut self, ui: &mut Ui, approval: &ApprovalView) {
        let cache = self.input.cache;
        let open = self
            .input
            .pane
            .decisions
            .open_approvals
            .contains(&approval.id);
        ui.push_id(("decisions-approval", approval.id.as_str()), |ui| {
            let response = row(
                ui,
                "Approval",
                false,
                &approval.tool_name,
                &lane_name(cache, &approval.thread),
                open,
            );
            if response.clicked() {
                let open_approvals = &mut self.input.pane.decisions.open_approvals;
                if !open_approvals.remove(&approval.id) {
                    open_approvals.insert(approval.id.clone());
                }
                ui.ctx().request_repaint();
            }
            if open {
                conversation::inbox_approval(
                    ui,
                    self.input.pane,
                    cache,
                    self.input.connected,
                    approval,
                    self.input.effects,
                );
            }
        });
    }

    fn item_row(&mut self, ui: &mut Ui, waiting: &Waiting<'_>) {
        let cache = self.input.cache;
        let lanes = self.input.lanes;
        let entry = waiting.item;
        let name = item::lane_label(cache, lanes, &entry.lane);
        let open = self.input.pane.decisions.open_items.contains(&entry.id);
        let mut line = format!("{} · {}", entry.summary, age(entry.since));
        if waiting.stale {
            line.push_str(" · updating…");
        }
        ui.scope_builder(
            egui::UiBuilder::new().scope_id(egui::Id::unique((
                "core-client-decisions-item",
                entry.lane.as_str(),
                entry.id.as_str(),
            ))),
            |ui| {
                let response = row(
                    ui,
                    attention_tag_label(attention_tag(&entry.kind)),
                    false,
                    &name,
                    &line,
                    open,
                );
                if response.clicked() {
                    let state = &mut self.input.pane.decisions;
                    if open {
                        state.close_item(&entry.id);
                    } else {
                        let report = item::report_of(entry).map(|_| entry.lane.clone());
                        state.open_item(entry.id.clone(), report);
                    }
                    ui.ctx().request_repaint();
                }
                if matches!(&self.resolved, Resolved::Item(id) if *id == entry.id) {
                    self.scroll_to(&response);
                }
                if open {
                    ui.indent("detail", |ui| self.item_detail(ui, waiting, &name));
                }
            },
        );
    }

    fn item_detail(&mut self, ui: &mut Ui, waiting: &Waiting<'_>, name: &str) {
        let cache = self.input.cache;
        let lanes = self.input.lanes;
        let entry = waiting.item;
        ui.add(Label::new(entry.summary.as_str()).wrap());
        if waiting.stale {
            ui.label(muted("updating…"));
            return;
        }
        if let (Some(lanes), Some(lead)) = (lanes, self.input.selection.thread.as_ref()) {
            item::evidence(ui, cache, lanes, entry, lead, self.input.effects);
        }
        let project_of = |thread: &ThreadId| {
            cache
                .threads
                .get(thread.as_str())
                .map(|summary| summary.project.clone())
        };
        ui.horizontal_wrapped(|ui| {
            if let Some(thread) = item::lane_thread(lanes, &entry.lane)
                && let Some(project) = project_of(&thread)
                && ui.button("Open lane").clicked()
            {
                self.navigation
                    .get_or_insert(Navigation::SelectThread { project, thread });
            }
            if entry
                .available_actions
                .contains(&LaneAttentionAction::Close)
                && ui.button("Close lane…").clicked()
            {
                self.input.acts.push(Act::Close {
                    lane: entry.lane.clone(),
                    title: name.to_owned(),
                });
            }
            if entry
                .available_actions
                .contains(&LaneAttentionAction::Continue)
                && let Some(project) = project_of(&entry.lead_thread)
                && ui.button("Open lead conversation").clicked()
            {
                self.navigation.get_or_insert(Navigation::SelectThread {
                    project,
                    thread: entry.lead_thread.clone(),
                });
            }
        });
    }

    fn notice_row(&mut self, ui: &mut Ui, notice: &Notice) {
        let name = item::lane_label(self.input.cache, self.input.lanes, &notice.lane);
        let mut lines = Vec::new();
        if notice.unread {
            lines.push(format!("Some of {name}'s attention could not be read"));
        }
        if notice.more {
            lines.push(format!("{name} has more attention than this listing shows"));
        }
        let color = palette().WARNING_FG;
        let response = ui
            .vertical(|ui| {
                for line in lines {
                    ui.add(Label::new(RichText::new(line).color(color)).wrap());
                }
            })
            .response;
        if matches!(&self.resolved, Resolved::Notice(lane) if *lane == notice.lane) {
            self.scroll_to(&response);
        }
    }
}

fn heading(ui: &mut Ui, title: String) {
    ui.add_space(SP_2);
    ui.label(h3(title));
}

fn row_height(ui: &Ui) -> f32 {
    if crate::core_client::web_shell::compact(ui.ctx()) {
        TOUCH_TARGET
    } else {
        ROW_DENSE
    }
}

/// A row: what kind it is, its title as the button that opens it, and a line about it.
fn row(ui: &mut Ui, kind: &str, blocking: bool, title: &str, line: &str, open: bool) -> Response {
    let p = palette();
    ui.add_space(SP_1);
    ui.horizontal_wrapped(|ui| {
        badge(ui, kind, p.TEXT_MUTED, p.SURFACE_RAISED);
        if blocking {
            badge(ui, "Blocking", p.WARNING_FG, p.SURFACE_RAISED);
        }
    });
    let size = vec2(ui.available_width(), row_height(ui));
    let response = ui.add(egui::Button::selectable(open, title).wrap().min_size(size));
    if !line.is_empty() {
        ui.add(Label::new(muted(line)).truncate())
            .on_hover_text(line);
    }
    response
}

/// A folded part under `title`, open or closed as this window keeps it; returns whether its
/// header was pressed.
fn fold(ui: &mut Ui, title: String, open: bool, body: impl FnOnce(&mut Ui)) -> bool {
    ui.add_space(SP_2);
    egui::CollapsingHeader::new(muted(title.as_str()))
        .id_salt(("decisions-fold", title.split(" · ").next()))
        .open(Some(open))
        .show(ui, body)
        .header_response
        .clicked()
}
