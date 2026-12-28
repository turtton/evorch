//! Ending a lane by a person's decision: close it as done (unverified) or discard it.
//!
//! The ledger records `human_closed` or `discarded`. Both only end the ledger entry: no run
//! is stopped, no thread or worktree is deleted and nothing is detached. What the person
//! reads comes from the core's close preview, and the revisions that preview named are the
//! ones the close command carries; a lane that moved since is refused by the ledger and
//! nothing is recorded. The dialog never sends a close again by itself.
//!
//! A press on the confirmation sends nothing yet ([`CloseDialog::confirm`]): the lane is read once
//! more, and the close is sent only if that read says exactly what the person confirmed. Whatever
//! else happens first (another answer, no answer, an announced change, a lost connection) drops
//! the press, and they have to confirm again. The ledger compares its revisions only, so what
//! moves none of them between that read and the record is not noticed.
//!
//! The preview follows the lane: a change the core announces, and a close the ledger refused as
//! stale, read it again without being asked. The questions its runs leave open and whether one of
//! them works are part of it and move no revision of the lane, so the ledger would accept a close
//! decided on the old ones: their own events are followed too. A preview that differs from the
//! one the person saw cannot be confirmed until they say they read it
//! ([`CloseDialog::acknowledge`]), so a press meant for the old content never ends a lane in the
//! new state.
use workbench_protocol::{
    ids::ThreadId,
    lane_attention::LaneId,
    lane_management::{CloseLane, LaneCloseRecordKind, MAX_CLOSE_NOTE_BYTES},
    namespaces::lanes::{LaneArtifactRevisionKind, LaneClosePreview, LaneCurrentClose},
    views::RunPhase,
};

use crate::panes::lane_widgets::{self, CloseBodyView, CloseDialogView, ReadyView};
pub(super) use crate::panes::lane_widgets::{
    CloseChoice, CloseDialogAction as DialogAction, NO_READY_WARNING, OLDER_BRIEF_WARNING,
};
#[cfg(test)]
pub(super) use crate::panes::lane_widgets::{MEANING, REMAINS, RUNNING_WARNING};

/// The kind of a recorded close in words that never read like a verified one.
pub(super) const fn close_label(kind: LaneCloseRecordKind) -> &'static str {
    lane_widgets::close_kind_label(kind)
}

/// The row's badge of a lane whose close stands, named "Lane close: …" for assistive
/// technology as the sidebar's is.
pub(super) fn badge(ui: &mut egui::Ui, close: &LaneCurrentClose) {
    lane_widgets::close_badge(
        ui,
        lane_widgets::close_badge_text(close.kind),
        close_label(close.kind),
    );
}

/// The warning a person closing a lane as done reads about its Ready, if any. A Ready for an
/// earlier brief is for reference only.
pub(super) fn ready_warning(preview: &LaneClosePreview) -> Option<&'static str> {
    match &preview.ready {
        None => Some(NO_READY_WARNING),
        Some(ready) if ready.brief_revision != preview.brief_revision => Some(OLDER_BRIEF_WARNING),
        Some(_) => None,
    }
}

/// What the dialog has read so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ClosePhase {
    Loading,
    Loaded(Box<LaneClosePreview>),
    Unavailable(String),
}

/// The open confirmation.
#[derive(Debug, Clone)]
pub(super) struct CloseDialog {
    /// Which opening of a confirmation this is, counted by the feature and never reused: an
    /// answer for an earlier one (a read or a close that was sent) must not act on this one,
    /// not even for the same lane.
    pub(super) generation: u64,
    pub(super) lane: LaneId,
    pub(super) choice: CloseChoice,
    /// The start of the lane's objective, as the row or detail that opened the dialog showed.
    pub(super) title: String,
    pub(super) phase: ClosePhase,
    pub(super) note: String,
    /// What the last confirmation answered, when it did not record the close.
    pub(super) notice: Option<String>,
    /// The lane moved after the preview was read: nothing is confirmed until it is read again.
    pub(super) stale: bool,
    /// The preview the person was shown and may decide on; a different one has to be read first.
    seen: Option<Box<LaneClosePreview>>,
    /// Which read the screen waits for; an answer for an older one is dropped.
    pub(super) read_seq: u64,
    /// A read has to be asked for the next time the screen is drawn.
    pub(super) read_due: bool,
    /// The read of `read_seq` is not answered yet.
    reading: bool,
    /// The lane changed while a read was on its way: one more follows the answer.
    changed_since: bool,
    /// What the preview shows changed then: the answer on its way may be from before it, so it is
    /// not decided on either.
    moved_since: bool,
    /// What the person confirmed, until it is sent or dropped.
    intent: Option<Intent>,
}

/// A close the person confirmed on the preview they saw ([`CloseDialog::seen`]), which stays the
/// one to compare with: another can only be acknowledged once the intent is gone.
#[derive(Debug, Clone)]
struct Intent {
    order: CloseLane,
    /// A read made after the press said what the person saw.
    checked: bool,
}

impl CloseDialog {
    pub(super) fn new(generation: u64, lane: LaneId, choice: CloseChoice, title: String) -> Self {
        Self {
            generation,
            lane,
            choice,
            title,
            phase: ClosePhase::Loading,
            note: String::new(),
            notice: None,
            stale: false,
            seen: None,
            read_seq: 0,
            read_due: true,
            reading: false,
            changed_since: false,
            moved_since: false,
            intent: None,
        }
    }

    /// The person confirms what is shown. It is read once more first; a read already under way was
    /// made before the press, so its answer is not waited for.
    pub(super) fn confirm(&mut self, sending: bool) {
        let Some(order) = self.order(sending) else {
            return;
        };
        self.notice = None;
        self.intent = Some(Intent {
            order,
            checked: false,
        });
        self.read_seq += 1;
        self.reading = false;
        self.read_due = true;
    }

    /// The confirmed close to send now, given out once.
    pub(super) fn take_checked(&mut self) -> Option<CloseLane> {
        self.intent
            .take_if(|intent| intent.checked)
            .map(|intent| intent.order)
    }

    /// Forgets what the person confirmed, and says that nothing was sent.
    pub(super) fn drop_intent(&mut self) {
        if self.intent.take().is_some() {
            self.notice = Some(lane_widgets::NOT_SENT_NOTICE.to_owned());
        }
    }

    /// Asks for the preview again, after the read under way if there is one. What was read stays
    /// on screen until the answer comes; `moved` is whether it is known to be outdated, and then
    /// nothing is confirmed on it.
    pub(super) fn read_again(&mut self, moved: bool) {
        self.drop_intent();
        self.stale |= moved;
        if self.reading {
            self.changed_since = true;
            self.moved_since |= moved;
        } else {
            self.read_due = true;
        }
    }

    /// Asks for the preview again and shows none until it comes: what was read is not relied on.
    pub(super) fn start_over(&mut self) {
        self.drop_intent();
        self.phase = ClosePhase::Loading;
        self.read_due = true;
        self.changed_since = false;
    }

    /// The read that is due, if any, as the sequence its answer must carry.
    pub(super) fn begin_read(&mut self) -> Option<u64> {
        if !std::mem::take(&mut self.read_due) {
            return None;
        }
        self.read_seq += 1;
        self.reading = true;
        self.changed_since = false;
        self.moved_since = false;
        if !matches!(self.phase, ClosePhase::Loaded(_)) {
            self.phase = ClosePhase::Loading;
        }
        Some(self.read_seq)
    }

    /// The answer of the read under way: the preview, or why there is none.
    pub(super) fn read_ended(&mut self, answer: Result<Box<LaneClosePreview>, String>) {
        self.reading = false;
        self.stale = std::mem::take(&mut self.moved_since);
        self.phase = match answer {
            Ok(preview) => {
                if self.seen.is_none() {
                    self.seen = Some(preview.clone());
                }
                ClosePhase::Loaded(preview)
            }
            Err(reason) => ClosePhase::Unavailable(reason),
        };
        let as_seen = matches!(self.phase, ClosePhase::Loaded(_)) && !self.needs_acknowledgement();
        match &mut self.intent {
            Some(intent) if as_seen => intent.checked = true,
            _ => self.drop_intent(),
        }
        if std::mem::take(&mut self.changed_since) {
            self.read_due = true;
        }
    }

    /// The core announced a change of the lane: it is read again, once however many changes
    /// arrive while a read is under way.
    pub(super) fn lane_changed(
        &mut self,
        lane: &workbench_protocol::namespaces::lanes::LaneSummary,
    ) {
        self.read_again(self.moved_by(lane));
    }

    /// A run of the lane's thread is in `phase` now. A run changes with every request it makes:
    /// only a change of whether one works, as the preview says it, has the lane read again. A run
    /// that waits for an approval may count as either, so it says nothing.
    pub(super) fn run_changed(&mut self, phase: RunPhase) {
        let works = match phase {
            RunPhase::Pending | RunPhase::Running => true,
            RunPhase::WaitingForApproval => return,
            _ => false,
        };
        let differs = matches!(&self.phase, ClosePhase::Loaded(now) if now.running != works);
        if self.reading || differs {
            self.read_again(true);
        }
    }

    /// The lane's thread, once the preview said it.
    pub(super) fn thread(&self) -> Option<&ThreadId> {
        match &self.phase {
            ClosePhase::Loaded(preview) => Some(&preview.thread_id),
            ClosePhase::Loading | ClosePhase::Unavailable(_) => None,
        }
    }

    /// Whether the preview on screen is not the one the person decided on so far.
    pub(super) fn needs_acknowledgement(&self) -> bool {
        matches!((&self.phase, &self.seen), (ClosePhase::Loaded(now), Some(seen)) if now != seen)
    }

    /// The person says they read what is on screen now.
    pub(super) fn acknowledge(&mut self) {
        if let ClosePhase::Loaded(preview) = &self.phase {
            self.seen = Some(preview.clone());
        }
    }

    /// Why this screen cannot decide, in a sentence; `None` when it can. Reading and typing
    /// change nothing, so a blocker is only ever a reason not to send.
    pub(super) fn blocker(&self, sending: bool) -> Option<String> {
        if sending {
            return Some("Waiting for the close result…".to_owned());
        }
        if self.intent.is_some() {
            return Some(lane_widgets::CHECKING_BLOCKER.to_owned());
        }
        if self.stale {
            return Some(lane_widgets::STALE_BLOCKER.to_owned());
        }
        match &self.phase {
            ClosePhase::Loading => Some(lane_widgets::LOADING_BLOCKER.to_owned()),
            ClosePhase::Unavailable(reason) => Some(reason.clone()),
            ClosePhase::Loaded(preview) => preview
                .current_close
                .as_ref()
                .map(|close| lane_widgets::already_ended(close_label(close.kind))),
        }
    }

    /// The reason is required and bounded by what the ledger accepts.
    pub(super) fn note_error(&self) -> Option<&'static str> {
        let note = self.note.trim();
        if note.is_empty() {
            Some(lane_widgets::REASON_REQUIRED)
        } else if note.len() > MAX_CLOSE_NOTE_BYTES {
            Some(lane_widgets::REASON_TOO_LONG)
        } else {
            None
        }
    }

    pub(super) fn can_confirm(&self, sending: bool) -> bool {
        matches!(self.phase, ClosePhase::Loaded(_))
            && !self.needs_acknowledgement()
            && self.blocker(sending).is_none()
            && self.note_error().is_none()
    }

    /// The command for what is shown now: the revisions and the Ready are the preview's.
    fn order(&self, sending: bool) -> Option<CloseLane> {
        let ClosePhase::Loaded(preview) = &self.phase else {
            return None;
        };
        self.can_confirm(sending).then(|| CloseLane {
            lane_id: self.lane.clone(),
            kind: self.choice.human_kind(),
            ready_seq: preview.ready.as_ref().map(|ready| ready.report_seq),
            expected_management_revision: preview.management_revision,
            expected_request_revision: preview.request_revision,
            note: self.note.trim().to_owned(),
        })
    }

    /// Whether an event for the lane means the preview on screen is no longer the lane.
    fn moved_by(&self, lane: &workbench_protocol::namespaces::lanes::LaneSummary) -> bool {
        let ClosePhase::Loaded(preview) = &self.phase else {
            return false;
        };
        lane.management_revision != preview.management_revision
            || lane.brief_revision != preview.brief_revision
            || lane.current_close != preview.current_close
    }
}

/// Draws the confirmation. It decides nothing: it returns what was pressed.
pub(super) fn draw(
    ctx: &egui::Context,
    dialog: &mut CloseDialog,
    sending: bool,
) -> Option<DialogAction> {
    let blocker = dialog.blocker(sending);
    let note_error = dialog.note_error();
    let can_confirm = dialog.can_confirm(sending);
    let loading = matches!(dialog.phase, ClosePhase::Loading);
    let changed = !sending && !dialog.stale && dialog.needs_acknowledgement();
    let can_retry = !sending && matches!(dialog.phase, ClosePhase::Unavailable(_));
    let (running, body) = match &dialog.phase {
        ClosePhase::Loaded(preview) => (preview.running, Some(body(preview))),
        ClosePhase::Loading | ClosePhase::Unavailable(_) => (false, None),
    };
    lane_widgets::close_dialog(
        ctx,
        CloseDialogView {
            id: "core-client-lane-close",
            choice: dialog.choice,
            title: &dialog.title,
            running,
            blocker,
            loading,
            body,
            note: &mut dialog.note,
            note_max_height: Some(120.0),
            note_error,
            notice: dialog.notice.as_deref(),
            changed,
            can_retry,
            can_confirm,
        },
    )
}

/// What the core's preview says, as the shared confirmation shows it. The core sends no
/// review state or pull request facts with it, so those lines are left out.
fn body(preview: &LaneClosePreview) -> CloseBodyView<'_> {
    CloseBodyView {
        ready_warning: ready_warning(preview),
        open_questions: lane_widgets::open_questions_line(u64::from(preview.open_question_count)),
        objective: &preview.objective,
        acceptance_criteria: &preview.acceptance_criteria,
        ready: preview.ready.as_ref().map(|ready| {
            let revision = ready.artifact_revision.as_ref().map(|revision| {
                let kind = match revision.kind {
                    LaneArtifactRevisionKind::CommitSha => "commit",
                    LaneArtifactRevisionKind::Sha256 => "sha256",
                };
                (kind, revision.value.as_str())
            });
            let total = usize::try_from(ready.artifact_ref_count).unwrap_or(usize::MAX);
            ReadyView {
                seq: ready.report_seq.0,
                for_reference: ready.brief_revision != preview.brief_revision,
                summary: &ready.summary,
                evidence: lane_widgets::evidence_line(revision.is_some(), total),
                artifacts: lane_widgets::artifact_lines(revision, &ready.artifact_refs, total),
                artifact_count: total + usize::from(revision.is_some()),
            }
        }),
        review: None,
        pull_request: None,
    }
}
