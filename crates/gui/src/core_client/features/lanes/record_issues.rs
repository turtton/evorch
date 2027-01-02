//! The lane records of the selected thread that the core finds a problem with: their read,
//! one request at a time, and the words the board lists them with.

use workbench_protocol::{
    ids::PageCursor,
    namespaces::lanes::{
        LaneNoticeProblem, LaneNoticeReceipt, LaneNoticeState, LaneRecordIssue,
        LaneRecordIssueKind, LaneWithdrawalCause, LaneWithdrawalNotice,
    },
    views::Page,
    wire::Revision,
};

/// The records of one page.
pub(super) const PAGE_LIMIT: u32 = 32;

pub(super) const EXPLANATION: &str = "These lane notices are kept, but this version cannot read \
    them, cannot match them to their record, or cannot prove they were received. A notice is \
    listed only while the current checks still find one of these problems.";

/// What the screen holds of the selected thread's records. Every page held is of one
/// `revision` of the listing.
#[derive(Default)]
pub(super) struct RecordIssues {
    pub(super) items: Vec<LaneRecordIssue>,
    pub(super) next: Option<PageCursor>,
    revision: Option<Revision>,
    /// Pages held now, and how many were shown or asked for: a refresh reads them again.
    pages: usize,
    target_pages: usize,
    /// The listing is to be read again from its first page.
    pub(super) stale: bool,
    pub(super) more_requested: bool,
    /// Why the last read failed; the pages held before it are gone.
    pub(super) failure: Option<String>,
}

impl RecordIssues {
    /// Nothing held yet; `read` says whether there is a thread to read.
    pub(super) fn unread(read: bool) -> Self {
        Self {
            stale: read,
            ..Self::default()
        }
    }

    /// Whether a page of the listing is held.
    pub(super) fn answered(&self) -> bool {
        self.pages > 0
    }

    /// Whether the listing is answered with no record and no further page.
    pub(super) fn known_empty(&self) -> bool {
        self.answered() && self.items.is_empty() && self.next.is_none()
    }

    /// The cursor of the next read and whether its page follows the ones held, if a read is
    /// due. The caller sends it only when no read is in flight.
    pub(super) fn due(&mut self) -> Option<(Option<PageCursor>, bool)> {
        if !(self.stale || self.more_requested) {
            return None;
        }
        let append = self.more_requested && !self.stale;
        if !append {
            self.target_pages = self
                .target_pages
                .max(self.pages.max(1) + usize::from(self.more_requested));
        }
        self.stale = false;
        self.more_requested = false;
        if !append {
            return Some((None, false));
        }
        let cursor = self.next.clone()?;
        self.target_pages = self.target_pages.max(self.pages + 1);
        Some((Some(cursor), true))
    }

    pub(super) fn answer(&mut self, append: bool, page: Page<LaneRecordIssue>) {
        if append {
            // The core refuses such a cursor; pages of two listings are never joined.
            if self.revision != Some(page.snapshot_revision) {
                self.fail("the list changed while it was read".to_owned());
                return;
            }
            self.items.extend(page.items);
            self.pages += 1;
        } else {
            self.items = page.items;
            self.revision = Some(page.snapshot_revision);
            self.pages = 1;
        }
        self.next = page.next_cursor;
        self.failure = None;
        // Pages loaded before a refresh are read again, one at a time.
        if self.pages < self.target_pages && self.next.is_some() {
            self.more_requested = true;
        }
    }

    /// Nothing is read again by itself; a change announced meanwhile still is.
    pub(super) fn fail(&mut self, reason: String) {
        *self = Self {
            stale: self.stale,
            failure: Some(reason),
            ..Self::default()
        };
    }
}

/// The line of one record.
pub(super) fn line(record: &LaneRecordIssue) -> String {
    let lane = record
        .lane_id
        .as_ref()
        .map_or("a lane", |lane| lane.as_str());
    match &record.issue {
        LaneRecordIssueKind::Notice(notice) => {
            let kind = notice.kind.as_deref().unwrap_or("unknown kind");
            let number = notice
                .instruction_seq
                .map_or_else(String::new, |seq| format!(" #{}", seq.0));
            let reason = match notice.reason {
                LaneNoticeProblem::Unreadable => "cannot be read by this version",
                LaneNoticeProblem::UnknownKind => "of a kind this version does not know",
                LaneNoticeProblem::Mismatch => "does not match its record",
                LaneNoticeProblem::StaleRevision => "from an earlier management of the lane",
                LaneNoticeProblem::ReceiptConflict => "its receipt id is held by another notice",
                LaneNoticeProblem::ReceiptUnproven => "its receipt cannot be proven",
            };
            let state = match notice.state {
                LaneNoticeState::Pending => "waiting",
                LaneNoticeState::Acknowledged => "acknowledged",
                LaneNoticeState::Retired => "retired",
                LaneNoticeState::Withdrawn => "withdrawn",
                LaneNoticeState::Unknown => "state unknown",
            };
            let receipt = match notice.receipt {
                LaneNoticeReceipt::NotReceived => "no receipt marker",
                LaneNoticeReceipt::Received => "received",
                LaneNoticeReceipt::ReceivedUnproven => "receipt unproven",
            };
            let holds = if notice.holds_back_instructions {
                "; oldest pending instruction; more pending"
            } else {
                ""
            };
            format!("{lane}: {kind}{number} — {reason}; {state}; {receipt}{holds}")
        }
        LaneRecordIssueKind::InstructionsWithdrawn(record) => {
            let cause = match record.cause {
                LaneWithdrawalCause::ManagementChange => "management change",
                LaneWithdrawalCause::UpdateClosedLane => "update of a closed lane",
                LaneWithdrawalCause::UpdateEarlierManagement => "update of an earlier management",
            };
            let notice = match &record.notice {
                LaneWithdrawalNotice::NotYet => "not yet sent".to_owned(),
                LaneWithdrawalNotice::Sent => "sent".to_owned(),
                LaneWithdrawalNotice::Unreachable { reason } => {
                    format!("could not be sent: {reason}")
                }
            };
            format!(
                "{lane}: {} undelivered instructions withdrawn ({cause}) at revision {}; notice {notice}",
                record.withdrawn_instructions, record.change_revision.0
            )
        }
        LaneRecordIssueKind::UnreadableWithdrawalRecord(_) => {
            format!("{lane}: a withdrawal record this version cannot read")
        }
    }
}
