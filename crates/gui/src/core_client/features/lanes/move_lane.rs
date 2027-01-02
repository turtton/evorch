//! Giving a lane another lead by a person's drag in the sidebar: a detached lane is attached to
//! the root Orchestrator it is dropped on, and a managed lane is moved to it.
//!
//! The drag asks the core for the lane's management state; the drop waits for that answer.
//! What the sidebar showed when the drag started (the lane was detached, or led by a lead) must
//! still be what the core says, or nothing is sent. A lead that is running or waiting is moved
//! away from only after the person confirms; one that stopped is moved away from at once.
//! A refusal is shown by [`LanesFeature`] until it is dismissed or the next move starts, whatever
//! else is read meanwhile.
use super::{
    FeatureContext, FeatureError, FeatureReply, LaneManagementAction, LaneManagementState,
    LaneSummary, LanesFeature, LanesReply, Pending, Query, QueryReply, ThreadId, failure,
};
use crate::theme::text::muted;
use crate::theme::tokens::palette;
use workbench_protocol::{
    ids::RunId,
    lane_management::{LaneManagementPolicy, LeadExecution},
    namespaces::LanesQuery,
};

/// What the sidebar showed of the lane's lead when the drag started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneObserved {
    /// No lead manages the lane.
    Detached,
    /// The lane is managed by this lead.
    Lead(ThreadId),
}

/// Told when what the drag showed is not what the core says, or the lane changed after it.
pub const CHANGED: &str = "Lane management changed; refresh and drag again.";
/// Told for a lane that a remote (federated) lead manages.
pub const REMOTE: &str = "This lane is led by a remote (federated) lead and cannot be moved here.";
const LATE: &str = "The lead started after you dropped the lane.";

/// The names a refusal is told with: the lane and the lead it was dropped on.
#[derive(Debug, Clone, Default)]
pub(super) struct Names {
    pub lane: String,
    pub new: String,
}

/// The code of the core's refusal from the text of a `FeatureError`: the core's message is the
/// code, and the client frames it as "core refused the request: <kind>: <code>".
fn refusal_code(message: &str) -> &str {
    message.rsplit(": ").next().unwrap_or(message)
}

/// What a person reads for the core's refusal of a move or a reattach (a bare code, or the
/// client's text that ends in it), or `None` for a code that has no words of its own. The words
/// are the same on every surface.
pub fn management_refusal_text(code: &str, lane: &str, new: &str) -> Option<String> {
    Some(match refusal_code(code) {
        "stale_management_revision"
        | "stale_family_revision"
        | "stale_management"
        | "stale_request" => CHANGED.to_owned(),
        "invalid_attach_target" => {
            "The destination is not an eligible root Orchestrator or its root was replaced; \
             refresh and drag again."
                .to_owned()
        }
        "lane_pinned" => "Unpin the detached lane before attaching it.".to_owned(),
        "lane_archived" => {
            "Restore the detached lane from the archive before attaching it.".to_owned()
        }
        "federated_lead" => REMOTE.to_owned(),
        "human_action_required" => "Only a person can move a lane.".to_owned(),
        "question_exceeds_page_bytes" => format!(
            "\u{201c}{lane}\u{201d} has a pending question too large to hand over to \u{201c}{new}\u{201d}. \
             Answer or route the lane's pending questions first, then move it."
        ),
        "lane_records_unreadable" => format!(
            "\u{201c}{lane}\u{201d} was not moved: some of its saved records (its latest report, \
             questions or undelivered notices) cannot be read by this version, so nothing was \
             changed. Other lanes are not affected. Report the lane and this error to the core \
             operator. On Desktop, you can use \u{201c}Report a problem\u{2026}\u{201d} if available."
        ),
        "storage_unavailable" => {
            "Could not move the lane right now; nothing changed. Try again.".to_owned()
        }
        _ => return None,
    })
}

/// The lead a lane was dropped on, and the root run the drop named.
#[derive(Debug, Clone)]
pub(super) struct Target {
    pub thread: ThreadId,
    pub root: RunId,
}

/// The confirmation for moving a lane away from a lead that is running or waiting.
#[derive(Debug, Clone)]
pub(super) struct MoveDialog {
    pub old: ThreadId,
    pub old_name: String,
    /// The lead started after the drop: the move was sent without confirmation and refused.
    pub late: bool,
}

/// The one drag a person is carrying out.
#[derive(Debug)]
pub(super) struct MoveFlow {
    pub generation: u64,
    pub thread: ThreadId,
    pub observed: LaneObserved,
    pub state: Option<LaneManagementState>,
    pub target: Option<Target>,
    pub dialog: Option<MoveDialog>,
    pub names: Names,
    /// The state is to be asked for at the next pass, and one is not in flight.
    pub due: bool,
    pub reading: bool,
    /// The command was sent and not answered.
    pub sent: bool,
    /// The lane changed after its state was read.
    pub stale: bool,
}

fn matches_observed(observed: &LaneObserved, state: &LaneManagementState) -> bool {
    match observed {
        LaneObserved::Detached => {
            state.lead_thread_id.is_none() && state.policy == LaneManagementPolicy::Detached
        }
        LaneObserved::Lead(lead) => {
            state.lead_thread_id.as_ref() == Some(lead)
                && state.policy != LaneManagementPolicy::Detached
        }
    }
}

pub(super) fn name_of(ctx: &FeatureContext<'_>, thread: &ThreadId) -> String {
    ctx.cache().threads.get(thread.as_str()).map_or_else(
        || thread.as_str().to_owned(),
        |summary| summary.title.clone(),
    )
}

impl LanesFeature {
    /// A lane row in the sidebar was picked up. A drag still in the air is replaced.
    pub(super) fn drag_started(&mut self, thread: ThreadId, observed: LaneObserved, name: String) {
        self.move_notice = None;
        self.move_generation += 1;
        self.moving = Some(MoveFlow {
            generation: self.move_generation,
            thread,
            observed,
            state: None,
            target: None,
            dialog: None,
            names: Names {
                lane: name,
                new: String::new(),
            },
            due: true,
            reading: false,
            sent: false,
            stale: false,
        });
    }

    /// The lane was dropped on a root Orchestrator that may lead it.
    pub(super) fn dropped(
        &mut self,
        thread: &ThreadId,
        (target, root, name): (ThreadId, RunId, String),
    ) {
        if let Some(flow) = self.moving.as_mut().filter(|flow| &flow.thread == thread) {
            flow.names.new = name;
            flow.target = Some(Target {
                thread: target,
                root,
            });
        }
    }

    /// The lane was released where it cannot go.
    pub(super) fn drop_refused(&mut self, reason: String) {
        self.moving = None;
        self.move_notice = Some(reason);
    }

    /// An event of a lane: what the drag read of it is no longer the lane if it moved on.
    pub(super) fn move_event(&mut self, lane: &LaneSummary) {
        if let Some(flow) = self.moving.as_mut()
            && flow.thread == lane.thread_id
            && let Some(state) = &flow.state
            && (lane.management_revision != state.management_revision
                || lane.lead_thread_id != state.lead_thread_id)
        {
            flow.stale = true;
        }
    }

    /// The answer to the state read of the drag of `generation`.
    pub(super) fn move_state_answered(
        &mut self,
        generation: u64,
        reply: Result<LaneManagementState, FeatureError>,
    ) {
        let Some(flow) = self
            .moving
            .as_mut()
            .filter(|flow| flow.generation == generation)
        else {
            return;
        };
        flow.reading = false;
        match reply {
            Err(error) => {
                let notice =
                    management_refusal_text(&error.message, &flow.names.lane, &flow.names.new)
                        .unwrap_or_else(|| failure("Move lane", &error));
                self.moving = None;
                self.move_notice = Some(notice);
            }
            Ok(state) => {
                // An event that came after the read was sent: what it read may be out of date.
                let moved_since = self.answering.is_some_and(|sent| {
                    self.changed_at
                        .get(&flow.thread)
                        .is_some_and(|changed| *changed > sent)
                });
                if moved_since {
                    flow.due = true;
                } else if matches_observed(&flow.observed, &state) {
                    flow.state = Some(state);
                } else {
                    self.moving = None;
                    self.move_notice = Some(CHANGED.to_owned());
                }
            }
        }
    }

    /// A success on the tag whose unknown outcome is on screen takes that notice away; a notice
    /// that has since been replaced or dismissed is left alone.
    pub(super) fn clear_unknown_notice(&mut self, tag: u64) {
        let unknown = self.unknown_notice.take_if(|(unknown, _)| *unknown == tag);
        if let Some((_, text)) = unknown
            && self.move_notice.as_ref() == Some(&text)
        {
            self.move_notice = None;
        }
    }

    /// The answer to the move or reattach command that was sent.
    pub(super) fn move_command_answered(
        &mut self,
        tag: u64,
        (generation, label): (u64, &'static str),
        result: Result<String, FeatureError>,
    ) {
        let mine = self
            .moving
            .as_ref()
            .is_some_and(|flow| flow.generation == generation);
        match result {
            Ok(withdrawn) => {
                self.clear_unknown_notice(tag);
                if !withdrawn.is_empty() {
                    self.status = format!("{label}: accepted{withdrawn}");
                }
                if mine {
                    self.moving = None;
                }
            }
            Err(error) if error.outcome_unknown => {
                // The same tag answers again with what the core resolved.
                self.pending
                    .insert(tag, Pending::MoveCommand { generation, label });
                let text = failure(label, &error);
                self.unknown_notice = Some((tag, text.clone()));
                self.move_notice = Some(text);
                if mine {
                    self.moving = None;
                }
            }
            Err(error) => {
                if mine
                    && refusal_code(&error.message) == "lead_live_confirmation_required"
                    && let Some(flow) = self.moving.as_mut()
                    && flow.dialog.is_none()
                    && let Some(old) = flow.state.as_ref().and_then(|s| s.lead_thread_id.clone())
                {
                    flow.sent = false;
                    flow.dialog = Some(MoveDialog {
                        old_name: old.as_str().to_owned(),
                        old,
                        late: true,
                    });
                    return;
                }
                let (lane, new) = self
                    .moving
                    .as_ref()
                    .filter(|_| mine)
                    .map(|flow| (flow.names.lane.clone(), flow.names.new.clone()))
                    .unwrap_or_default();
                self.move_notice = Some(
                    management_refusal_text(&error.message, &lane, &new)
                        .unwrap_or_else(|| failure(label, &error)),
                );
                if mine {
                    self.moving = None;
                }
            }
        }
        self.refresh_after_command();
    }

    /// Reads the lane's state when it is due, and acts on the drop once the state and the
    /// target are both in.
    pub(super) fn drive_move(&mut self, ctx: &mut FeatureContext<'_>) {
        let Some(flow) = self.moving.as_mut() else {
            return;
        };
        if flow.due && !flow.reading && !ctx.reads_held() {
            flow.due = false;
            flow.reading = true;
            let (generation, thread) = (flow.generation, flow.thread.clone());
            let tag = self.tag(Pending::MoveState { generation });
            ctx.query(
                tag,
                Query::Lanes(LanesQuery::GetThreadLaneManagement { thread_id: thread }),
            );
            return;
        }
        if flow.sent || flow.dialog.is_some() || flow.reading || flow.due {
            return;
        }
        let (Some(state), Some(target)) = (flow.state.clone(), flow.target.clone()) else {
            return;
        };
        if flow.stale {
            self.moving = None;
            self.move_notice = Some(CHANGED.to_owned());
            return;
        }
        if target.thread == flow.thread || state.lead_thread_id.as_ref() == Some(&target.thread) {
            self.moving = None;
            return;
        }
        if state.policy == LaneManagementPolicy::Detached {
            self.send_move(ctx, None);
            return;
        }
        match state.lead_execution {
            Some(LeadExecution::Stopped) => self.send_move(ctx, None),
            Some(LeadExecution::Remote) => {
                self.moving = None;
                self.move_notice = Some(REMOTE.to_owned());
            }
            // Running or waiting, or not told: what is not shown to have stopped is confirmed.
            Some(LeadExecution::Live) | None => {
                if let Some(old) = state.lead_thread_id.clone() {
                    let old_name = name_of(ctx, &old);
                    flow.dialog = Some(MoveDialog {
                        old,
                        old_name,
                        late: false,
                    });
                }
            }
        }
    }

    /// Sends the move, or the reattach of a detached lane, for the drag's lane and target.
    fn send_move(&mut self, ctx: &mut FeatureContext<'_>, confirmed: Option<ThreadId>) {
        let Some(flow) = self.moving.as_mut() else {
            return;
        };
        let (Some(state), Some(target)) = (flow.state.clone(), flow.target.clone()) else {
            return;
        };
        flow.sent = true;
        let generation = flow.generation;
        let (label, action, family) = if state.policy == LaneManagementPolicy::Detached {
            (
                "Reattach lane",
                LaneManagementAction::Reattach {
                    lead_thread_id: target.thread,
                    expected_lead_root_run_id: target.root,
                },
                state.family_revision.clone(),
            )
        } else {
            (
                "Move lane",
                LaneManagementAction::Move {
                    lead_thread_id: target.thread,
                    expected_lead_root_run_id: target.root,
                    confirmed_live_lead: confirmed,
                },
                None,
            )
        };
        self.manage(
            ctx,
            Pending::MoveCommand { generation, label },
            &state.lane_id,
            state.management_revision,
            action,
            family,
        );
    }

    /// The refusal that stands, with the button that dismisses it. Drawn whether or not a thread
    /// is selected, and kept across reads.
    pub(super) fn draw_move_notice(&mut self, ui: &mut egui::Ui) {
        let Some(notice) = self.move_notice.clone() else {
            return;
        };
        let mut dismissed = false;
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(palette().ERROR_FG, notice);
            let close = ui.small_button("\u{d7}").on_hover_text("Dismiss");
            crate::theme::widgets::accessible(&close, "Dismiss lane move notice");
            dismissed = close.clicked();
        });
        if dismissed {
            self.move_notice = None;
        }
    }

    /// Draws the confirmation for moving the lane away from a lead that is running, and runs the
    /// answer.
    pub(super) fn draw_move_dialog(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
        let Some(flow) = self.moving.as_ref() else {
            return;
        };
        let Some(dialog) = flow.dialog.clone() else {
            return;
        };
        let (lane, new) = (flow.names.lane.clone(), flow.names.new.clone());
        let (stale, sent) = (flow.stale, flow.sent);
        let mut confirm = false;
        let mut cancel = false;
        let modal =
            egui::Modal::new(egui::Id::unique("core-client-lane-move")).show(ui.ctx(), |ui| {
                ui.heading("Move lane?");
                ui.label(format!(
                "\u{201c}{lane}\u{201d} is managed by \u{201c}{old}\u{201d}, which is running or \
                 waiting. Moving makes \u{201c}{new}\u{201d} its lead: its unanswered questions to \
                 \u{201c}{old}\u{201d} go to \u{201c}{new}\u{201d}, notices not yet delivered to \
                 \u{201c}{old}\u{201d} are dropped, and \u{201c}{new}\u{201d} is told the lane's \
                 latest status.",
                old = dialog.old_name
            ));
                if dialog.late {
                    ui.label(muted(LATE));
                }
                if stale {
                    ui.label(muted(CHANGED));
                }
                ui.horizontal(|ui| {
                    let button = ui.add_enabled(!stale && !sent, egui::Button::new("Move lane"));
                    confirm = button.clicked();
                    cancel = ui.button("Cancel").clicked();
                });
            });
        if modal.should_close() {
            cancel = true;
        }
        if cancel {
            self.moving = None;
        } else if confirm {
            self.send_move(ctx, Some(dialog.old));
        }
    }
}

/// Whether a reply is the lane's management state, for the drag's read.
pub(super) fn state_of(reply: FeatureReply) -> Option<Result<LaneManagementState, FeatureError>> {
    match reply {
        FeatureReply::Query(Ok(QueryReply::Lanes(LanesReply::LaneManagement(state)))) => {
            Some(Ok(state))
        }
        FeatureReply::Query(Err(error)) => Some(Err(error)),
        _ => None,
    }
}
