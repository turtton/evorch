//! The lanes' part of the Agents list: the current root run of each open lane the thread
//! manages, one row each. A row says what the lane's root is doing and leads to the lane
//! thread, where the root's own subagents are listed; it has no Stop, which is the lane
//! thread's.
use workbench_protocol::views::{RunPhase, RunWaitingKind};

use crate::core_client::subagent_panes::scope::{AgentsAction, LaneRow, ListView, role_name};
use crate::panes::phase_glyph::Glyph;
use crate::panes::run_card_widgets::{
    RunCardHeader, RunMark, StatusTone, role_label, run_card, run_card_header,
};
use crate::theme::text::muted;
use crate::theme::tokens::{ThreadRunPhase, phase_color, phase_hint, phase_label};
use crate::theme::widgets::ghost;

const OPEN_HINT: &str = "Open this lane thread to see its subagents";

/// What a lane's root is doing, in a few words: the phase, and for a wait the reason the core
/// gave.
fn status(row: &LaneRow) -> String {
    match (row.phase, row.waiting_kind) {
        (RunPhase::WaitingForUser, Some(RunWaitingKind::TurnCompleted)) => {
            "Waiting for next input".to_owned()
        }
        (RunPhase::WaitingForUser, Some(RunWaitingKind::BlockingQuestions)) => {
            "Waiting for an answer".to_owned()
        }
        _ => phase_label(row.shown).to_owned(),
    }
}

fn mark(shown: ThreadRunPhase) -> RunMark<'static> {
    match Glyph::of(shown) {
        Some(glyph) => RunMark::Glyph {
            glyph,
            color: phase_color(shown),
            hint: phase_hint(shown),
        },
        None => RunMark::Dot {
            color: phase_color(shown),
            active: shown == ThreadRunPhase::Running,
        },
    }
}

/// One row of a lane: returns what was pressed.
fn row(ui: &mut egui::Ui, row: &LaneRow) -> Option<AgentsAction> {
    let status = format!(
        "{} · {}",
        role_label(role_name(row.role), None),
        status(row)
    );
    let header = RunCardHeader {
        run_id: row.run.as_str(),
        name: &row.title,
        drill_hint: Some(OPEN_HINT),
        mark: mark(row.shown),
        status: &status,
        status_tone: if row.shown.needs_user() {
            StatusTone::Attention
        } else {
            StatusTone::Muted
        },
        status_hover: None,
        model: "",
        model_hover: None,
    };
    let open = AgentsAction::OpenLane {
        project: row.project.clone(),
        thread: row.thread.clone(),
    };
    run_card(ui, row.run.as_str(), |ui| {
        let mut action = run_card_header(ui, &header).then(|| open.clone());
        ui.horizontal_wrapped(|ui| {
            if let Some(plan) = row.plan {
                ui.label(muted(format!("Plan {}/{}", plan.completed, plan.total)));
            }
            let label = if row.children > 0 {
                format!("Subagents ({})", row.children)
            } else {
                "Open lane".to_owned()
            };
            if ui
                .add(ghost(muted(label)))
                .on_hover_text(OPEN_HINT)
                .clicked()
            {
                action = Some(open.clone());
            }
        });
        action
    })
}

/// The rows of the lanes in `view`, and what is left unread of them. Returns what was
/// pressed.
pub(super) fn draw(ui: &mut egui::Ui, view: &ListView) -> Option<AgentsAction> {
    let mut action = None;
    for lane in &view.rows {
        if let Some(pressed) = row(ui, lane) {
            action = Some(pressed);
        }
    }
    if view.reading > 0 {
        let noun = if view.reading == 1 { "lane" } else { "lanes" };
        ui.label(muted(format!("Reading {} {noun}…", view.reading)));
    }
    if !view.failed.is_empty() {
        let noun = if view.failed.len() == 1 {
            "lane"
        } else {
            "lanes"
        };
        ui.label(format!("Could not read {} {noun}.", view.failed.len()));
        if ui.button("Retry loading lanes").clicked() {
            action = Some(AgentsAction::RetryLanes);
        }
    }
    if view.rows.is_empty() && view.reading == 0 && view.failed.is_empty() {
        ui.label(muted("No open lanes with a current run"));
    }
    action
}
