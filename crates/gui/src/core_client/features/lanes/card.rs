//! What a lane shows of itself: its policy and latest Report, what wants attention, the
//! notices held for its lead, and the brief. The Lanes tab draws it for the opened lane, and
//! the conversation of a lane's thread draws it under its header, as the embedded
//! workbench's lane card.
use egui::{Label, RichText, Sense, Ui};
use workbench_protocol::{
    ids::{ProjectId, ThreadId},
    lane_attention::LaneAttentionAction,
    namespaces::{
        artifacts::ArtifactRef,
        lanes::{LaneAttentionTag, LaneDetail, LaneReportStatus, LaneSummary},
    },
};

use crate::core_client::cache::Cache;
use crate::core_client::conversation::layout_probe;
use crate::core_client::ref_chips::{BoardLane, CardCandidate, age, board_report_refs};
use crate::panes::lane_widgets::{
    ABOUT_ROUTING, CONTINUE_LEAD, CONTINUE_LEAD_HOVER, RESUME_HOVER, RESUME_NOTIFICATIONS,
    attention_tag_label, brief_body, close_record_badge, held_line, held_short, needs_you_badge,
    policy_badge, policy_word, report_unreadable_badge, review_line, review_short, routing_notice,
    routing_short, status_badge_noting,
};
use crate::theme::icons;
use crate::theme::text::muted;
use crate::theme::tokens::palette;
use crate::theme::widgets::info_mark;

const OLDER_BRIEF_SHORT: &str = "Ready is for an older brief";
/// What the board says of a report that asks for a person.
pub const ASKS_FOR_A_PERSON: &str = "Report asks for a person";
const NO_REFS: &str = "No artifacts or PR in this report.";

/// The most of a conversation's lane card the references of the report take; more scrolls
/// inside it, since that card is drawn above the composer in a header that does not scroll.
pub(in crate::core_client) const CONV_REFS_MAX: f32 = 160.0;
/// The same bound as a share of the height left when the card starts, for a short window.
const CONV_REFS_SHARE: f32 = 0.25;

/// What the references of the latest report are drawn from and into.
pub struct LaneRefs<'a> {
    pub cache: &'a Cache,
    /// The conversation the window has selected.
    pub selected: Option<(&'a ProjectId, &'a ThreadId)>,
    pub asked: &'a mut Vec<CardCandidate>,
    /// The pictures opened in place on the board; `None` where a picture does not open.
    pub in_place: Option<&'a mut Vec<ArtifactRef>>,
    /// The board row drawn, where the lane's own pages get a picture; `None` elsewhere.
    pub lane: Option<BoardLane<'a>>,
}

pub struct LaneCardView<'a> {
    pub lead: &'a ThreadId,
    pub summary: &'a LaneSummary,
    pub detail: Option<&'a LaneDetail>,
    /// The lead's current root run is known, so held notices can be resumed for it.
    pub can_resume: bool,
    pub status: &'a str,
}

#[derive(Default)]
pub(in crate::core_client) struct CompactMarks {
    pub needs_you: bool,
    pub attention: bool,
    pub held: bool,
}

/// Whether the conversation's card draws an attention entry. A question for the user is in the
/// question dock and a stall asks nothing of them; the Lanes tab lists both.
fn in_conversation(tag: LaneAttentionTag) -> bool {
    !matches!(
        tag,
        LaneAttentionTag::QuestionPending | LaneAttentionTag::Stall
    )
}

impl LaneCardView<'_> {
    pub(in crate::core_client) fn compact_marks(&self) -> CompactMarks {
        self.detail
            .map_or_else(CompactMarks::default, |detail| CompactMarks {
                needs_you: detail
                    .latest_report
                    .as_ref()
                    .is_some_and(|report| report.needs_human),
                attention: detail
                    .attention
                    .iter()
                    .any(|item| in_conversation(item.tag)),
                held: detail.delivery.held,
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardChoice {
    ResumeNotifications,
    ContinueLead,
}

/// Where a lane card is drawn, which decides the operations it offers for held notices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardPlace {
    /// An expanded lane of the Lanes tab's board: Resume notifications is offered for held
    /// notices too, and the core answers whether the lead can take them.
    LanesTab,
    /// The conversation of a lane's thread. A stopped lead is continued, not resumed, as in
    /// the embedded workbench's card: held notices offer only "Continue lead", and only when
    /// `can_continue` says the lead can be continued from here.
    Conversation { can_continue: bool },
}

/// A line of muted text with `hover` on it.
fn note(ui: &mut Ui, text: RichText, hover: impl Into<String>) -> egui::Response {
    ui.add(Label::new(text).wrap().sense(Sense::hover()))
        .on_hover_text(hover.into())
}

/// Draws the lane, with the operations `place` offers. The core always runs lane delivery,
/// so the routing line says where questions and notices go with delivery running.
pub fn lane_body(
    ui: &mut Ui,
    view: &LaneCardView<'_>,
    place: CardPlace,
    refs: LaneRefs<'_>,
) -> Option<CardChoice> {
    let mut choice = None;
    let refs_room = CONV_REFS_MAX.min(ui.available_height() * CONV_REFS_SHARE);
    let summary = view.summary;
    let ready = view.detail.and_then(|detail| detail.ready.as_ref());
    // What a Ready that is not for an older brief says about itself. It sits on the Ready
    // badge, or on the review line when the badge is not the Ready's.
    let ready_note = ready
        .filter(|ready| !ready.brief_changed_since)
        .map(|ready| {
            format!(
                "The Ready answers brief revision {}. It does not block a close.",
                ready.brief_revision.0
            )
        });
    let badge_is_ready = summary.current_close.is_none()
        && summary.latest_report_status == Some(LaneReportStatus::Ready);
    ui.horizontal_wrapped(|ui| {
        // A badge keeps its text on one line, however narrow the tab.
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        policy_badge(ui, policy_word(summary.policy));
        match (&summary.current_close, summary.latest_report_status) {
            (Some(close), _) => {
                close_record_badge(ui, close.kind);
            }
            (None, Some(status)) => {
                status_badge_noting(ui, status, ready_note.as_deref());
            }
            (None, None) if summary.latest_report_unreadable => {
                report_unreadable_badge(ui);
            }
            (None, None) => {
                ui.label(muted("no report yet"));
            }
        }
    });
    // The routing line follows the badges. The conversation leaves it to the Lanes tab: it is
    // standing information, and there the rows belong to the messages.
    if place == CardPlace::LanesTab {
        let routing = routing_notice(summary.policy, true);
        ui.horizontal_wrapped(|ui| {
            note(ui, muted(routing_short(summary.policy, true)), routing);
            info_mark(ui, ABOUT_ROUTING, routing);
        });
    }
    if let Some(detail) = view.detail {
        for item in detail
            .attention
            .iter()
            .filter(|item| place == CardPlace::LanesTab || in_conversation(item.tag))
        {
            ui.colored_label(
                palette().WARNING_FG,
                format!("{}: {}", attention_tag_label(item.tag), item.summary),
            );
        }
        let held = detail.delivery.held;
        let attention_resumes = detail.attention.iter().any(|item| {
            item.available_actions
                .contains(&LaneAttentionAction::Resume)
        });
        let (resumable, continuable) = match place {
            CardPlace::LanesTab => (view.can_resume && (held || attention_resumes), false),
            CardPlace::Conversation { can_continue } => (
                view.can_resume && !held && attention_resumes,
                held && can_continue,
            ),
        };
        if held || resumable || continuable {
            ui.horizontal_wrapped(|ui| {
                if held {
                    let count = detail.delivery.pending_count;
                    note(
                        ui,
                        RichText::new(held_short(count)).color(palette().WARNING_FG),
                        held_line(count),
                    );
                }
                if resumable
                    && ui
                        .small_button(RESUME_NOTIFICATIONS)
                        .on_hover_text(RESUME_HOVER)
                        .clicked()
                {
                    choice = Some(CardChoice::ResumeNotifications);
                }
                if continuable
                    && ui
                        .small_button(CONTINUE_LEAD)
                        .on_hover_text(CONTINUE_LEAD_HOVER)
                        .clicked()
                {
                    choice = Some(CardChoice::ContinueLead);
                }
            });
        }
        if let Some(report) = &detail.latest_report {
            ui.horizontal_wrapped(|ui| {
                ui.label(muted(format!("#{} {}", report.seq.0, report.summary)));
                match place {
                    // On the board `Needs you` is only the badge that opens Decisions, which
                    // does not follow this flag.
                    CardPlace::LanesTab => {
                        ui.label(muted(age(report.created_at)));
                        if report.needs_human {
                            ui.label(muted(ASKS_FOR_A_PERSON));
                        }
                    }
                    CardPlace::Conversation { .. } if report.needs_human => {
                        needs_you_badge(ui);
                    }
                    CardPlace::Conversation { .. } => {}
                }
            });
            if report.artifact_refs.is_empty() && report.unreadable_refs == 0 {
                if place == CardPlace::LanesTab {
                    ui.label(muted(NO_REFS));
                }
            } else {
                let mut in_place = refs.in_place;
                let mut lane = refs.lane;
                let mut draw = |ui: &mut Ui| {
                    board_report_refs(
                        ui,
                        refs.cache,
                        &report.artifact_refs,
                        report.unreadable_refs,
                        refs.selected,
                        in_place.as_deref_mut(),
                        lane.as_mut(),
                        refs.asked,
                    );
                };
                match place {
                    CardPlace::LanesTab => draw(ui),
                    CardPlace::Conversation { .. } => {
                        let shown = egui::ScrollArea::vertical()
                            .id_salt(("lane-card-refs", summary.lane_id.as_str()))
                            // The default minimum (64 points) can exceed the room.
                            .min_scrolled_height(0.0)
                            .max_height(refs_room)
                            .auto_shrink([false, true])
                            .show(ui, draw);
                        layout_probe::record(
                            ui.ctx(),
                            layout_probe::Slot::LaneRefs,
                            shown.inner_rect,
                        );
                    }
                }
            }
        }
        if let Some(ready) = ready {
            if ready.brief_changed_since {
                let warning = note(
                    ui,
                    RichText::new(icons::with_icon(icons::WARNING, OLDER_BRIEF_SHORT))
                        .color(palette().WARNING_FG),
                    format!(
                        "The Ready answers brief revision {}, and the brief was revised after it. It does not block a close.",
                        ready.brief_revision.0
                    ),
                );
                // The glyph is for the eye; assistive technology reads the words.
                warning.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Label, true, OLDER_BRIEF_SHORT)
                });
            }
            let review = review_line(ready.readiness);
            let hover = match &ready_note {
                Some(sentence) if !badge_is_ready => format!("{review}\n{sentence}"),
                _ => review.to_owned(),
            };
            note(ui, muted(review_short(ready.readiness)), hover);
        }
    }
    egui::CollapsingHeader::new("Brief")
        .id_salt(("lane-brief", summary.lane_id.as_str()))
        .default_open(false)
        .show(ui, |ui| {
            brief_body(ui, &summary.objective_preview, &[], None)
        });
    if !view.status.is_empty() {
        ui.label(muted(view.status));
    }
    choice
}
