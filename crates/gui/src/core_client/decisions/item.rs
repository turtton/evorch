//! What an expanded row shows besides an answer card: what a group's asker attached, what woke
//! it and its plan, and the report behind a lane's item.

use egui::{Label, RichText, Ui};
use workbench_protocol::{
    QuestionRefClaim, QuestionRefOrigin, QuestionRefView, QuestionWakeView, RefResolution,
    ids::{ProjectId, QuestionGroupId, ThreadId},
    lane_attention::{LaneAttentionItem, LaneAttentionKind, LaneId},
    views::QuestionGroupContextView,
    wire::Sequence,
};

use crate::core_client::cache::{Cache, QuestionContext};
use crate::core_client::features::lanes::LanesFeature;
use crate::core_client::ref_chips::{
    CardCandidate, age, instant, lane_name, question_refs, report_refs, run_role,
};
use crate::core_client::shell::{CoreTab, Effect};
use crate::panes::lane_widgets::status_label;
use crate::theme::icons;
use crate::theme::text::muted;
use crate::theme::tokens::*;
use crate::theme::widgets::ghost;

/// The wake sources a folded line names.
const WAKE_CHIPS: usize = 2;

/// The group whose attached references and wake sources are drawn.
pub(super) struct Asked<'a> {
    pub cache: &'a Cache,
    pub group: &'a QuestionGroupId,
    pub thread: &'a ThreadId,
    /// The asker is a lane, not the lead.
    pub lane: bool,
    pub selected: Option<(&'a ProjectId, &'a ThreadId)>,
}

pub(super) fn asked(ui: &mut Ui, asked: &Asked<'_>, effects: &mut Vec<Effect>) {
    let cache = asked.cache;
    let (who, subject) = if asked.lane {
        ("this lane", "lane")
    } else {
        ("the lead", "lead")
    };
    let mut chips = Vec::new();
    match cache.question_contexts.get(asked.group.as_str()) {
        Some(QuestionContext::Loaded { context, .. }) => {
            attached(ui, asked, context, who, subject, &mut chips);
            if let Some(wake) = &context.wake {
                woke(ui, asked, context, wake, who, &mut chips);
            }
        }
        Some(QuestionContext::Failed { reason, .. }) => {
            let line = format!("Could not read what was attached: {reason}");
            ui.add(Label::new(RichText::new(line).color(palette().WARNING_FG)).wrap());
        }
        None => {
            ui.label(muted("Reading what was attached…"));
        }
    }
    effects.extend(chips.into_iter().map(CardCandidate::effect));
    plan(ui, asked, effects);
}

fn attached(
    ui: &mut Ui,
    asked: &Asked<'_>,
    context: &QuestionGroupContextView,
    who: &str,
    subject: &str,
    chips: &mut Vec<CardCandidate>,
) {
    let named: Vec<&QuestionRefView> = context
        .refs
        .iter()
        .filter(|r| r.origin != QuestionRefOrigin::Wake)
        .collect();
    if named.is_empty() && context.unreadable_refs == 0 {
        ui.label(muted(format!("The {subject} attached nothing.")));
        return;
    }
    ui.label(muted(format!(
        "Attached by the {subject} · {}",
        named.len()
    )));
    question_refs(
        ui,
        asked.cache,
        &named,
        context.unreadable_refs,
        who,
        asked.selected,
        chips,
    );
}

/// How many sources woke the asker, in the words that the record's completeness allows.
pub(super) fn wake_phrase(wake: &QuestionWakeView) -> String {
    let total = wake.total;
    match (wake.overflow, wake.incomplete) {
        (true, true) => format!("at least {total} since a restart"),
        (true, false) => format!("at least {total}"),
        (false, true) => format!("{total} since a restart"),
        (false, false) => total.to_string(),
    }
}

/// What a folded line must say however little else it shows.
pub(super) fn wake_flags(wake: &QuestionWakeView) -> String {
    let mut flags = String::new();
    if wake.overflow {
        flags.push_str(" · some not recorded");
    }
    if wake.incomplete {
        flags.push_str(" · earlier sources missing");
    }
    flags
}

/// A short name of a wake source for the folded line.
fn chip(cache: &Cache, source: &QuestionRefView) -> String {
    match (&source.claim, &source.resolution) {
        (
            QuestionRefClaim::LaneReport { seq, .. },
            RefResolution::LaneReport { lane_thread, .. },
        ) => {
            format!("{} #{}", lane_name(cache, lane_thread), seq.0)
        }
        (QuestionRefClaim::LaneReport { lane_id, seq }, _) => format!("{lane_id} #{}", seq.0),
        (QuestionRefClaim::Run { .. }, _) => {
            format!("{} run", run_role(cache, &source.claim))
        }
        _ => "reminder".to_owned(),
    }
}

/// The line about what woke the asker, and behind it each source that the asker did not attach.
fn woke(
    ui: &mut Ui,
    asked: &Asked<'_>,
    context: &QuestionGroupContextView,
    wake: &QuestionWakeView,
    who: &str,
    chips: &mut Vec<CardCandidate>,
) {
    let cache = asked.cache;
    let of = |origin| {
        context
            .refs
            .iter()
            .filter(move |r| r.origin == origin)
            .collect::<Vec<_>>()
    };
    let rest = of(QuestionRefOrigin::Wake);
    let shown = of(QuestionRefOrigin::LeadAndWake).len();
    let omitted = wake.omitted as usize;
    let complete =
        !wake.overflow && !wake.incomplete && shown + rest.len() + omitted == wake.total as usize;
    let heading = format!(
        "Woke {who} on {} source{}",
        wake_phrase(wake),
        if wake.total == 1 { "" } else { "s" }
    );
    if complete && rest.is_empty() && omitted == 0 && shown > 0 {
        let which = if wake.total == 1 { "it is" } else { "all" };
        let line = format!("{heading} · {which} shown above");
        ui.add(Label::new(muted(icons::with_icon(icons::LIGHTNING, line))).wrap());
        return;
    }
    let mut line = heading;
    let named: Vec<String> = rest
        .iter()
        .take(WAKE_CHIPS)
        .map(|source| chip(cache, source))
        .collect();
    if !named.is_empty() {
        line.push_str(&format!(": {}", named.join(", ")));
    }
    let further = rest.len().saturating_sub(WAKE_CHIPS) + omitted;
    if further > 0 {
        line.push_str(&format!(" +{further}"));
    }
    if shown > 0 {
        line.push_str(&format!(" · {shown} shown above"));
    }
    line.push_str(&wake_flags(wake));
    egui::CollapsingHeader::new(muted(icons::with_icon(icons::LIGHTNING, line)))
        .id_salt(("decisions-wake", asked.group.as_str()))
        .wrap_mode(egui::TextWrapMode::Wrap)
        .show(ui, |ui| {
            for source in &rest {
                wake_source(ui, cache, source);
            }
            let unresolved: Vec<&QuestionRefView> = rest
                .iter()
                .copied()
                .filter(|r| matches!(r.resolution, RefResolution::Unavailable { .. }))
                .collect();
            question_refs(ui, cache, &unresolved, 0, who, asked.selected, chips);
            if omitted > 0 {
                ui.label(muted(format!("and {omitted} more not listed")));
            }
            if wake.overflow {
                ui.label(muted(format!(
                    "Some wake sources were not recorded · at least {}",
                    wake.total
                )));
            }
            if wake.incomplete {
                ui.label(muted(format!(
                    "Sources from before a restart are missing · {} counted since then",
                    wake.total
                )));
            }
            let note =
                format!("Attached by the runtime because it woke {who}; not chosen by {who}.");
            ui.add(Label::new(muted(note)).wrap());
        });
}

/// One wake source in full; one that could not be resolved is drawn with the references.
fn wake_source(ui: &mut Ui, cache: &Cache, source: &QuestionRefView) {
    match &source.resolution {
        RefResolution::LaneReport {
            lane_thread,
            status,
            summary,
            created_at,
        } => {
            let seq = match &source.claim {
                QuestionRefClaim::LaneReport { seq, .. } => format!(" #{}", seq.0),
                _ => String::new(),
            };
            let line = format!(
                "{} · {}{seq} · {}",
                status_label(*status),
                lane_name(cache, lane_thread),
                age(*created_at)
            );
            ui.add(Label::new(muted(line)).wrap());
            ui.add(Label::new(summary.as_str()).wrap());
        }
        RefResolution::Run { .. } => {
            let role = run_role(cache, &source.claim);
            ui.add(Label::new(format!("agent message from {role} run")).wrap());
        }
        RefResolution::Reminder { due_at, summary } => {
            let line = format!("Reminder due {}: {summary}", instant(*due_at));
            ui.add(Label::new(line).wrap());
        }
        _ => {}
    }
}

/// The asker's plan, as far as the thread's summary counts it.
fn plan(ui: &mut Ui, asked: &Asked<'_>, effects: &mut Vec<Effect>) {
    let Some(progress) = asked
        .cache
        .threads
        .get(asked.thread.as_str())
        .and_then(|thread| thread.plan_progress)
    else {
        return;
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(muted(format!(
            "Plan: {} of {} done",
            progress.completed, progress.total
        )));
        // The Plan tab shows the selected thread's plan only.
        if asked
            .selected
            .is_some_and(|(_, thread)| thread == asked.thread)
            && ui.add(ghost("Open plan")).clicked()
        {
            effects.push(Effect::Open(CoreTab::Plan));
        }
    });
}

/// The report an item is about, by its sequence; `None` for a cause that is not a report.
pub(super) fn report_of(item: &LaneAttentionItem) -> Option<Sequence> {
    match item.kind {
        LaneAttentionKind::Blocked { report_seq }
        | LaneAttentionKind::Failed { report_seq, .. } => Some(report_seq),
        LaneAttentionKind::ReadyUnclosed { ready_seq, .. } => Some(ready_seq),
        _ => None,
    }
}

/// What the report behind `item` says and refers to. Only a detail read after the latest
/// change, of the same relation and of the same report, is shown: never another report's
/// references.
pub(super) fn evidence(
    ui: &mut Ui,
    cache: &Cache,
    lanes: &LanesFeature,
    item: &LaneAttentionItem,
    lead: &ThreadId,
    effects: &mut Vec<Effect>,
) {
    let Some(seq) = report_of(item) else {
        return;
    };
    let held = lanes.detail(&item.lane);
    let Some(detail) = held.and_then(|held| held.detail.filter(|_| !held.stale)) else {
        match held.and_then(|held| held.error) {
            Some(error) => {
                let line = format!("Could not read the report: {error}");
                ui.add(Label::new(RichText::new(line).color(palette().WARNING_FG)).wrap());
            }
            None => {
                ui.label(muted("Reading the report…"));
            }
        }
        return;
    };
    let summary = &detail.summary;
    let report = detail.latest_report.as_ref().filter(|report| {
        report.seq == seq
            && report.management_revision == item.management_revision
            && summary.lane_id == item.lane
            && summary.management_revision == item.management_revision
            && summary.lead_thread_id.as_ref() == Some(&item.lead_thread)
            && item.lead_thread == *lead
    });
    let Some(report) = report else {
        ui.add(
            Label::new(muted(
                "The lane reported again since — this item is being updated",
            ))
            .wrap(),
        );
        return;
    };
    ui.label(status_label(report.status));
    ui.label(muted(format!(
        "#{} · {}",
        report.seq.0,
        age(report.created_at)
    )));
    ui.add(Label::new(report.summary.as_str()).wrap());
    let project = cache
        .threads
        .get(lead.as_str())
        .map(|summary| &summary.project);
    let mut chips = Vec::new();
    ui.push_id(("decisions-evidence", item.id.as_str()), |ui| {
        report_refs(
            ui,
            cache,
            &report.artifact_refs,
            report.unreadable_refs,
            project.map(|project| (project, lead)),
            None,
            &mut chips,
        );
    });
    effects.extend(chips.into_iter().map(CardCandidate::effect));
}

/// The lane's title when its thread is known, else its id.
pub(super) fn lane_label(cache: &Cache, lanes: Option<&LanesFeature>, lane: &LaneId) -> String {
    lane_thread(lanes, lane).map_or_else(|| lane.to_string(), |thread| lane_name(cache, &thread))
}

/// The lane's thread, as far as the lanes feature has listed or read it.
pub(super) fn lane_thread(lanes: Option<&LanesFeature>, lane: &LaneId) -> Option<ThreadId> {
    let lanes = lanes?;
    lanes.thread_of_lane(lane).cloned().or_else(|| {
        lanes
            .detail(lane)
            .and_then(|held| held.detail)
            .map(|detail| detail.summary.thread_id.clone())
    })
}
