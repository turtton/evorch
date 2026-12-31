//! The references of a lane's report as chips: what the core resolved them to in the read that
//! brought the report. Nothing is read here: pictures come from the board of the conversation's
//! artifact cards ([`super::card_snapshots`]), and what a frame asks for ([`CardCandidate`])
//! becomes the same effects those cards push, so the Web's refusals apply to it too.

use egui::{Align2, Color32, FontId, Label, Sense, Ui, vec2};
use workbench_protocol::{
    PullRequestCardView, QuestionRefClaim, QuestionRefOrigin, QuestionRefView, RefResolution,
    RefUnavailableReason, ReportRefView,
    ids::{ProjectId, ThreadId},
    namespaces::{
        artifacts::{ArtifactMetadata, ArtifactRef},
        browser::data::MediaType,
        execution::plan::PlanTaskStatus,
        lanes::LaneReportRefView,
        pull_requests::{ChecksVerdict, PullRequestRef},
    },
    wire::UnixMillis,
};

use super::cache::Cache;
use super::card_snapshots::{CardView, Holder};
use super::features::lanes::grants::LanePage;
use super::shell::Effect;
use super::transcript::artifacts::{OpenArtifact, paint_contained};
use crate::panes::lane_widgets::status_label;
use crate::panes::pull_request_widgets::{diff_totals_label, review_word, state_word};
use crate::theme::icons;
use crate::theme::text::muted;
use crate::theme::tokens::*;
use crate::theme::widgets::{accessible, ghost};

/// The most a chip's thumbnail takes, in logical points.
pub(super) const CHIP_THUMB: egui::Vec2 = vec2(160.0, 90.0);
/// The most a picture opened in place takes.
const IN_PLACE_MAX: egui::Vec2 = vec2(960.0, 540.0);

const PAGE: &str = "text/html";
const PAGE_ELSEWHERE: &str = "Picture shown in its own conversation";

/// What a chip in view, or a press on one, asks of the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardCandidate {
    Image(ArtifactRef),
    Page(ArtifactRef),
    Open(OpenArtifact),
}

impl CardCandidate {
    pub(super) fn effect(self) -> Effect {
        match self {
            Self::Image(artifact) => Effect::ImageCandidate(artifact),
            Self::Page(artifact) => Effect::SnapshotCandidate(artifact),
            Self::Open(open) => Effect::OpenArtifact(open),
        }
    }
}

/// The row of the lane board whose report is drawn. Under its lane's `grant`, the pages of the
/// lane's own thread get a picture there, asked for through `pages`.
pub struct BoardLane<'a> {
    pub lead: &'a ThreadId,
    pub lane_thread: &'a ThreadId,
    pub grant: Option<u64>,
    pub pages: &'a mut Vec<LanePage>,
}

impl BoardLane<'_> {
    /// The page of `reference` as this row asks for it, when the row may have its picture.
    fn page(
        &self,
        reference: &ArtifactRef,
        selected: Option<(&ProjectId, &ThreadId)>,
    ) -> Option<LanePage> {
        let grant = self.grant?;
        let (project, _) = selected?;
        (&reference.project == project && &reference.thread == self.lane_thread).then(|| LanePage {
            lead: self.lead.clone(),
            grant,
            artifact: reference.clone(),
        })
    }
}

/// One row for each of `refs`, then how many stored references could not be shown.
/// `selected` is the conversation the window has selected: only its artifacts have Open and a
/// picture of a page. With `in_place`, a press on a picture opens it in its row, and it stays
/// open while `in_place` names it.
pub(super) fn report_refs(
    ui: &mut Ui,
    cache: &Cache,
    refs: &[ReportRefView],
    unreadable: u32,
    selected: Option<(&ProjectId, &ThreadId)>,
    in_place: Option<&mut Vec<ArtifactRef>>,
    out: &mut Vec<CardCandidate>,
) {
    board_report_refs(ui, cache, refs, unreadable, selected, in_place, None, out);
}

/// [`report_refs`] for a row of the lane board: `lane` adds the pictures of its own pages.
#[allow(clippy::too_many_arguments)]
pub(super) fn board_report_refs(
    ui: &mut Ui,
    cache: &Cache,
    refs: &[ReportRefView],
    unreadable: u32,
    selected: Option<(&ProjectId, &ThreadId)>,
    mut in_place: Option<&mut Vec<ArtifactRef>>,
    mut lane: Option<&mut BoardLane<'_>>,
    out: &mut Vec<CardCandidate>,
) {
    for (at, item) in refs.iter().enumerate() {
        ui.push_id(("report-ref", at), |ui| match &item.resolution {
            Some(RefResolution::Artifact { metadata }) => {
                artifact(
                    ui,
                    cache,
                    metadata,
                    selected,
                    in_place.as_deref_mut(),
                    lane.as_deref_mut(),
                    out,
                );
            }
            Some(RefResolution::PullRequest { card }) => pull_request(ui, card),
            // A report reference never resolves to these; the wire refuses it.
            Some(
                RefResolution::LaneReport { .. }
                | RefResolution::PlanTask { .. }
                | RefResolution::Run { .. }
                | RefResolution::Reminder { .. },
            ) => {
                ui.add(Label::new(muted(claim_text(&item.claim))).wrap());
            }
            Some(RefResolution::Unavailable { reason }) => {
                let kind = match item.claim {
                    LaneReportRefView::PullRequest { .. } => "Pull request",
                    _ => "Artifact",
                };
                let line = format!("{kind} unavailable ({})", reason_word(*reason));
                ui.add(Label::new(muted(line)).wrap());
            }
            None => {
                ui.add(Label::new(muted(claim_text(&item.claim))).wrap());
            }
        });
    }
    if unreadable > 0 {
        let line = format!("{unreadable} reference(s) unreadable");
        ui.add(Label::new(muted(line)).wrap());
    }
}

fn pull_request(ui: &mut Ui, card: &PullRequestCardView) {
    let name = icons::with_icon(
        icons::GIT_PULL_REQUEST,
        format!(
            "{} · {}",
            pull_request_name(&card.pull_request),
            card.title.as_deref().unwrap_or("untitled")
        ),
    );
    ui.add(Label::new(name).wrap());
    let mut facts = vec![card.state.map_or("not fetched yet", state_word).to_owned()];
    if let Some(review) = card.review {
        facts.push(format!("Review: {}", review_word(review)));
    }
    if let Some(checks) = card.checks {
        facts.push(format!("CI {}", checks_word(checks)));
    }
    match (&card.head_branch, &card.base_branch) {
        (Some(head), Some(base)) => facts.push(format!("{head} → {base}")),
        (Some(branch), None) | (None, Some(branch)) => facts.push(branch.clone()),
        (None, None) => {}
    }
    if card.fetch_failed {
        facts.push("last fetch failed".to_owned());
    }
    ui.add(Label::new(muted(facts.join(" · "))).wrap());
    if let Some(totals) = &card.diff_totals {
        diff_totals_label(ui, totals);
    }
}

/// Ref cards sit side by side from this width.
const TWO_COLUMNS: f32 = 640.0;

/// What a question group refers to, one card a reference. `who` names the asker ("the lead"
/// or "this lane") for a reference that also woke it; `selected` is as for [`report_refs`].
pub(super) fn question_refs(
    ui: &mut Ui,
    cache: &Cache,
    refs: &[&QuestionRefView],
    unreadable: u32,
    who: &str,
    selected: Option<(&ProjectId, &ThreadId)>,
    out: &mut Vec<CardCandidate>,
) {
    let columns = if ui.available_width() >= TWO_COLUMNS {
        2
    } else {
        1
    };
    for (row, items) in refs.chunks(columns).enumerate() {
        ui.columns(columns, |cells| {
            for (column, item) in items.iter().enumerate() {
                let ui = &mut cells[column];
                ui.push_id(("question-ref", row, column), |ui| {
                    question_ref(ui, cache, item, selected, out);
                    if item.origin == QuestionRefOrigin::LeadAndWake {
                        let mark = format!("also woke {who}");
                        ui.add(Label::new(muted(icons::with_icon(icons::LIGHTNING, mark))).wrap());
                    }
                });
            }
        });
    }
    if unreadable > 0 {
        let line = format!("{unreadable} refs could not be read");
        ui.add(Label::new(muted(line)).wrap());
    }
}

fn question_ref(
    ui: &mut Ui,
    cache: &Cache,
    item: &QuestionRefView,
    selected: Option<(&ProjectId, &ThreadId)>,
    out: &mut Vec<CardCandidate>,
) {
    match &item.resolution {
        RefResolution::Artifact { metadata } => {
            artifact(ui, cache, metadata, selected, None, None, out);
        }
        RefResolution::PullRequest { card } => pull_request(ui, card),
        RefResolution::LaneReport {
            lane_thread,
            status,
            summary,
            created_at,
        } => {
            ui.add(Label::new(status_label(*status)).wrap());
            let lane = lane_name(cache, lane_thread);
            let seq = match &item.claim {
                QuestionRefClaim::LaneReport { seq, .. } => format!(" #{}", seq.0),
                _ => String::new(),
            };
            let line = format!("{lane}{seq} · {}", age(*created_at));
            ui.add(Label::new(muted(line)).wrap());
            ui.add(Label::new(summary.as_str()).wrap());
        }
        RefResolution::PlanTask { title, status } => {
            let status = status.map_or("unknown", plan_word);
            ui.add(Label::new(format!("Plan: {title} · {status}")).wrap());
        }
        RefResolution::Run { thread } => {
            let role = run_role(cache, &item.claim);
            let line = format!("{role} run in {}", lane_name(cache, thread));
            ui.add(Label::new(line).wrap());
        }
        RefResolution::Reminder { due_at, summary } => {
            let line = format!("Reminder due {}: {summary}", instant(*due_at));
            ui.add(Label::new(line).wrap());
        }
        RefResolution::Unavailable { reason } => {
            let kind = match item.claim {
                QuestionRefClaim::LaneReport { .. } => "Lane report",
                QuestionRefClaim::Artifact { .. } => "Artifact",
                QuestionRefClaim::PullRequest { .. } => "Pull request",
                QuestionRefClaim::PlanTask { .. } => "Plan task",
                QuestionRefClaim::Run { .. } => "Run",
                QuestionRefClaim::Reminder { .. } => "Reminder",
            };
            let line = format!("{kind} unavailable ({})", reason_word(*reason));
            ui.add(Label::new(muted(line)).wrap());
        }
    }
}

/// The role of the run a claim names, when the run is cached.
pub(super) fn run_role(cache: &Cache, claim: &QuestionRefClaim) -> String {
    match claim {
        QuestionRefClaim::Run { run } => cache.runs.get(run.as_str()).map_or_else(
            || "run".to_owned(),
            |run| crate::core_client::subagent_panes::scope::role_name(run.role).to_owned(),
        ),
        _ => "run".to_owned(),
    }
}

/// The title of a thread, else its id.
pub(super) fn lane_name(cache: &Cache, thread: &ThreadId) -> String {
    cache
        .threads
        .get(thread.as_str())
        .map_or_else(|| thread.to_string(), |summary| summary.title.clone())
}

/// How long ago `at` was.
pub(super) fn age(at: UnixMillis) -> String {
    let now = web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .unwrap_or_default();
    crate::format::time_ago(now.saturating_sub(std::time::Duration::from_millis(at.get())))
}

/// `at` in the local zone.
pub(super) fn instant(at: UnixMillis) -> String {
    i64::try_from(at.get())
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map_or_else(
            || "at an unknown time".to_owned(),
            |at| {
                at.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            },
        )
}

fn plan_word(status: PlanTaskStatus) -> &'static str {
    match status {
        PlanTaskStatus::Pending => "pending",
        PlanTaskStatus::InProgress => "in progress",
        PlanTaskStatus::Completed => "completed",
        PlanTaskStatus::Blocked => "blocked",
        PlanTaskStatus::Interrupted => "interrupted",
    }
}

fn artifact(
    ui: &mut Ui,
    cache: &Cache,
    metadata: &ArtifactMetadata,
    selected: Option<(&ProjectId, &ThreadId)>,
    in_place: Option<&mut Vec<ArtifactRef>>,
    mut lane: Option<&mut BoardLane<'_>>,
    out: &mut Vec<CardCandidate>,
) {
    // The Web's connection carries no data, so it has no picture of any kind.
    let web = cfg!(target_arch = "wasm32") || super::web_shell::is_web(ui.ctx());
    let reference = &metadata.reference;
    let own = selected.is_some_and(|(project, thread)| {
        &reference.project == project && &reference.thread == thread
    });
    let page = metadata.media_type == PAGE;
    ui.horizontal_wrapped(|ui| {
        ui.label(muted(media_icon(&metadata.media_type)));
        ui.add(Label::new(metadata.title.as_str()).wrap());
        ui.label(muted(metadata.media_type.as_str()));
        // A page opens in a desktop window only.
        if own && !(web && page) {
            let open = ui.add(ghost("Open"));
            accessible(&open, &format!("Open {}", metadata.title));
            if open.clicked() {
                out.push(CardCandidate::Open(OpenArtifact {
                    reference: reference.clone(),
                    title: metadata.title.clone(),
                    media_type: metadata.media_type.clone(),
                }));
            }
        }
    });
    if web {
        return;
    }
    let lane_page = lane
        .as_deref()
        .filter(|_| page && !own)
        .and_then(|lane| lane.page(reference, selected));
    let card = if MediaType::from_mime(&metadata.media_type).is_some() {
        Some(CardCandidate::Image(reference.clone()))
    } else {
        (page && own).then(|| CardCandidate::Page(reference.clone()))
    };
    if card.is_none() && lane_page.is_none() {
        if page {
            ui.add(Label::new(muted(PAGE_ELSEWHERE)).wrap());
        }
        return;
    }
    let holder = lane_page
        .as_ref()
        .map_or(Holder::Selected, LanePage::holder);
    // A picture in view asks for itself: a lane's page through its row, any other as a card.
    let mut ask = || {
        if let Some(card) = &card {
            out.push(card.clone());
        } else if let (Some(lane), Some(page)) = (lane.as_deref_mut(), &lane_page)
            && !lane.pages.contains(page)
        {
            lane.pages.push(page.clone());
        }
    };
    let shown = thumbnail(ui, cache, metadata, &holder, &mut ask);
    let Some(open) = in_place else {
        return;
    };
    if shown.is_some_and(|shown| shown.interact(Sense::click()).clicked()) {
        match open.iter().position(|held| held == reference) {
            Some(at) => {
                open.remove(at);
            }
            None => open.push(reference.clone()),
        }
        ui.ctx().request_repaint();
    }
    if open.contains(reference) {
        picture_in_place(ui, cache, metadata, &holder, open, &mut ask);
    }
}

/// The picture of a chip at the width of its row, within [`IN_PLACE_MAX`]. It is the picture
/// the chip already asks for: nothing else is read.
fn picture_in_place(
    ui: &mut Ui,
    cache: &Cache,
    metadata: &ArtifactMetadata,
    holder: &Holder,
    open: &mut Vec<ArtifactRef>,
    ask: &mut impl FnMut(),
) {
    ui.horizontal_wrapped(|ui| {
        ui.add(Label::new(metadata.title.as_str()).wrap());
        ui.label(muted(metadata.media_type.as_str()));
        let close = ui.add(ghost("Close"));
        accessible(&close, &format!("Close {}", metadata.title));
        if close.clicked() {
            open.retain(|held| held != &metadata.reference);
            ui.ctx().request_repaint();
        }
    });
    let CardView::Picture(texture) =
        cache
            .card_snapshots
            .view_for(holder, ui.ctx(), &metadata.reference)
    else {
        return;
    };
    let natural = texture.resolution_vec2();
    let width = ui.available_width().min(IN_PLACE_MAX.x);
    let scale = (width / natural.x.max(1.0)).min(IN_PLACE_MAX.y / natural.y.max(1.0));
    let (rect, response) = ui.allocate_exact_size(natural * scale, Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    ask();
    paint_contained(ui, rect, &texture, Color32::WHITE);
    let name = format!("{} shown in place", metadata.title);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, true, &name));
}

/// A place of one size for every state of the picture, so that nothing moves when it arrives.
/// Only a place in view asks for its picture; its response is returned while it is.
fn thumbnail(
    ui: &mut Ui,
    cache: &Cache,
    metadata: &ArtifactMetadata,
    holder: &Holder,
    ask: &mut impl FnMut(),
) -> Option<egui::Response> {
    let width = ui.available_width().min(CHIP_THUMB.x);
    let size = vec2(width, width * CHIP_THUMB.y / CHIP_THUMB.x);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    if !ui.is_rect_visible(rect) {
        return None;
    }
    ask();
    ui.painter()
        .rect_filled(rect, R_SM, palette().SURFACE_RAISED);
    let words = match cache
        .card_snapshots
        .view_for(holder, ui.ctx(), &metadata.reference)
    {
        CardView::Picture(texture) => {
            paint_contained(ui, rect, &texture, Color32::WHITE);
            None
        }
        CardView::NotTaken | CardView::Making => Some("Loading preview…"),
        CardView::Failed => Some("Preview could not be shown"),
        CardView::Unavailable => Some("Preview not available"),
    };
    if let Some(words) = words {
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            words,
            FontId::proportional(FONT_SMALL),
            palette().TEXT_MUTED,
        );
    }
    let name = match words {
        None => format!("Preview of {}", metadata.title),
        Some(words) => format!("{words} ({})", metadata.title),
    };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, true, &name));
    Some(response)
}

fn media_icon(media_type: &str) -> &'static str {
    if media_type == PAGE {
        icons::FILE_HTML
    } else if MediaType::from_mime(media_type).is_some() {
        icons::IMAGE
    } else {
        icons::FILE_TEXT
    }
}

fn pull_request_name(named: &PullRequestRef) -> String {
    format!("{}#{}", named.repository, named.number)
}

fn checks_word(checks: ChecksVerdict) -> &'static str {
    match checks {
        ChecksVerdict::Unknown => "unknown",
        ChecksVerdict::Pending => "running",
        ChecksVerdict::Failing => "failing",
        ChecksVerdict::Passing => "passing",
        ChecksVerdict::Unsettled => "unsettled",
    }
}

fn reason_word(reason: RefUnavailableReason) -> &'static str {
    match reason {
        RefUnavailableReason::NotFound => "not found",
        RefUnavailableReason::Unlinked => "unlinked",
        RefUnavailableReason::Denied => "denied",
        RefUnavailableReason::Unverified => "unverified",
        RefUnavailableReason::Unreadable => "unreadable",
    }
}

/// A claim that is never resolved, as text: it is not a link and nothing opens it.
fn claim_text(claim: &LaneReportRefView) -> String {
    match claim {
        LaneReportRefView::Artifact { id } => id.clone(),
        LaneReportRefView::PullRequest { repo, number } => format!("{repo}#{number}"),
        LaneReportRefView::Path { path } => path.clone(),
        LaneReportRefView::Url { url } => url.clone(),
        LaneReportRefView::Text { text } => text.clone(),
    }
}

#[cfg(test)]
mod tests;
