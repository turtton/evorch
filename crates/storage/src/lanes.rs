//! The lane ledger (ADR 0044 Phase 1b): the durable contract for lanes.
//!
//! A lane is an independent Orchestrator thread opened by a lead. This module is the
//! public surface of the ledger that records what the thread row cannot:
//!
//! - **identity and origin** (immutable): the lane and thread IDs, the thread and run
//!   that opened it, the creation key that makes a retry idempotent;
//! - **management** (mutable, with a revision): the current lead and the policy.
//!   Detaching a lane changes only these; the origin stays. `threads.parent_thread_id`
//!   is never the management relation (a host mirror cannot erase it);
//! - the **brief** and its revision, the **start seed** and the execution
//!   **generation** that let a crash before the root started be repaired;
//! - the **reports**: numbered by the ledger, immutable, with the latest one a pointer.
//!
//! Every mutation is a compare-and-swap on the revision the caller read
//! (`StorageError::StaleRevision`), runs in one transaction and returns the new state.
//! The runtime publishes the matching event (`LaneRecord::created_event` and its
//! siblings) **only after** the call returned `Ok`; the ledger never publishes.
//!
//! This module never starts/stops a run or rewrites conversation history. Durable
//! management transitions, authorization fences and projection repair contracts live
//! in [`crate::lane_management`]; the host owns sidebar projection and family locks.

use event_bus::LedgerEvent;
use serde::{Deserialize, Serialize};

pub use event_bus::{
    LANE_ARTIFACT_REFS_MAX, LANE_LIST_PAGE_MAX, LANE_LIST_PAGE_MAX_BYTES, LANE_QUESTION_REFS_MAX,
    LANE_REPORT_MAX_BYTES, LANE_SUMMARY_MAX_BYTES, LaneArtifactRef, LaneBrief, LaneInput,
    LaneInputKind, LanePolicy, LaneReport, LaneReportArtifactRef, LaneReportInput,
    LaneReportProducer, LaneScope, LaneStatus, LaneValidationError, LaneValidationKind,
    LaneWorkspaceDeclaration,
};

pub use crate::error::{LaneConflictReason, LaneCursorError};

/// Largest start seed, in UTF-8 bytes.
pub const LANE_START_SEED_MAX_BYTES: usize = 64 * 1024;
/// Largest identifier or key (lane, thread, run, creation key, delivery key), in bytes.
pub const LANE_ID_MAX_BYTES: usize = 256;
/// Most reports one [`Database::lane_reports`](crate::Database::lane_reports) call returns.
pub const LANE_REPORTS_PAGE_MAX: usize = 50;
/// Longest objective shown by [`LaneListItem::objective_preview`], in bytes.
pub const LANE_OBJECTIVE_PREVIEW_MAX_BYTES: usize = 256;
/// `lane_list` listings kept per lead before the oldest is evicted.
pub const LANE_LIST_SNAPSHOTS_PER_LEAD: usize = 16;
/// `lane_list` listings kept in all before the oldest is evicted.
pub const LANE_LIST_SNAPSHOTS_MAX: usize = 256;

/// A request to create a lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLane {
    /// Chosen by the runtime before anything starts, so a retry names the same lane.
    pub lane_id: String,
    /// The thread the lane root lives in.
    pub thread_id: String,
    /// The thread of the lead that opens the lane. Immutable.
    pub origin_thread_id: String,
    /// The lead run that opens the lane. Immutable.
    pub origin_run_id: String,
    /// Idempotency key, unique per origin thread (for example the tool call ID). A
    /// second request with the same key and the same brief returns the first lane; the
    /// same key with another brief is [`LaneConflictReason::CreationKeyReused`].
    pub creation_key: String,
    /// `report_policy` decides the initial policy: attached and summary start under the
    /// origin thread as lead, detached starts without a lead.
    pub brief: LaneBrief,
    /// What the runtime needs to start the root (opaque to the ledger); kept so a crash
    /// before the start loses nothing. Never sent to a model by the ledger.
    pub start_seed: String,
    /// Written to the lane's thread row at creation. When no ID is supplied,
    /// the origin's stored ID is used only if its root matches `project_root`.
    pub project_id: Option<String>,
    pub project_root: Option<String>,
    pub title: Option<String>,
    /// Unix nanoseconds, from the caller's clock.
    pub at_ns: i64,
}

/// A stored lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneRecord {
    pub lane_id: String,
    pub thread_id: String,
    pub origin_thread_id: String,
    pub origin_run_id: String,
    pub creation_key: String,
    pub scope: LaneScope,
    /// The lead that manages the lane now; `None` once detached.
    pub lead_thread_id: Option<String>,
    pub policy: LanePolicy,
    /// Raised by every change of lead or policy. Starts at 1.
    pub management_revision: u64,
    /// Membership epoch of the current independent family; None while managed.
    pub detached_since_management_revision: Option<u64>,
    /// The brief; its `report_policy` is the current [`Self::policy`].
    pub brief: LaneBrief,
    /// Raised by every changed brief. Starts at 1.
    pub brief_revision: u64,
    pub start_seed: String,
    /// A cancelled or locally failed creation intent. Never recovered automatically.
    pub start_blocked_reason: Option<String>,
    /// The current root run; `None` until the first start.
    pub root_run_id: Option<String>,
    /// 0 until the root started, then raised by every start or restart.
    pub generation: u64,
    /// The sequence of the latest report; 0 when there is none.
    pub latest_report_seq: u64,
    pub created_at_ns: i64,
    pub updated_at_ns: i64,
    /// The latest real activity (creation, a report, an explicit touch). Reads,
    /// monitor ticks and redraws never move it.
    pub last_activity_at_ns: i64,
}

/// The `start_blocked_reason` of an intent the operator stopped before its root started.
/// Unlike a cancellation or a local failure it can be resumed explicitly
/// ([`StorageHandle::resume_lane_start`](crate::StorageHandle::resume_lane_start)); a
/// restart or a crash scan never recovers it.
pub const LANE_START_OPERATOR_STOP: &str = "operator_stop: stopped before root start";

impl LaneRecord {
    /// Whether the creation intent was stopped by the operator and may be resumed.
    #[must_use]
    pub fn is_operator_stopped(&self) -> bool {
        self.start_blocked_reason.as_deref() == Some(LANE_START_OPERATOR_STOP)
    }

    /// Whether the root run was ever started.
    #[must_use]
    pub const fn is_started(&self) -> bool {
        self.generation > 0
    }

    /// The event for a creation that committed. Publish it only after the call that
    /// returned this record.
    #[must_use]
    pub fn created_event(&self) -> LedgerEvent {
        LedgerEvent::LaneCreated {
            lane_id: self.lane_id.clone(),
            thread_id: self.thread_id.clone(),
            origin_run_id: self.origin_run_id.clone(),
            origin_thread_id: self.origin_thread_id.clone(),
            lead_thread_id: self.lead_thread_id.clone(),
            policy: self.policy,
            management_revision: self.management_revision,
        }
    }

    /// The event for a report that committed. `run_id` is the producing run, if any.
    #[must_use]
    pub fn report_appended_event(
        &self,
        report: &LaneReport,
        run_id: Option<String>,
    ) -> LedgerEvent {
        LedgerEvent::LaneReportAppended {
            lane_id: self.lane_id.clone(),
            thread_id: self.thread_id.clone(),
            run_id,
            report_seq: report.report_seq,
            status: report.status,
            needs_human: report.needs_human,
        }
    }

    /// The event for a management change that committed.
    #[must_use]
    pub fn management_changed_event(&self, run_id: Option<String>) -> LedgerEvent {
        LedgerEvent::LaneManagementChanged {
            lane_id: self.lane_id.clone(),
            thread_id: self.thread_id.clone(),
            run_id,
            lead_thread_id: self.lead_thread_id.clone(),
            policy: self.policy,
            management_revision: self.management_revision,
        }
    }

    /// The event for a brief revision that committed.
    #[must_use]
    pub fn brief_revised_event(&self, run_id: Option<String>) -> LedgerEvent {
        LedgerEvent::LaneBriefRevised {
            lane_id: self.lane_id.clone(),
            thread_id: self.thread_id.clone(),
            run_id,
            brief_revision: self.brief_revision,
        }
    }
}

/// The result of [`StorageHandle::create_lane`](crate::StorageHandle::create_lane).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneCreation {
    pub lane: LaneRecord,
    /// `false` when the request repeated an earlier one: the existing lane is returned
    /// and no event is due.
    pub created: bool,
}

/// The result of a revision-checked update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneUpdate {
    pub lane: LaneRecord,
    /// `false` when the request asked for what is already stored: the revision did not
    /// move and no event is due.
    pub changed: bool,
}

/// A report that helps answer a question group, and where it stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionContextRow {
    pub report: LaneReport,
    /// Reported after the questions were asked.
    pub after: bool,
    /// Names one of the group's questions in its `question_refs`.
    pub explicit: bool,
}

/// The lane reports around a question group: the latest before it, the first after and
/// those that name one of its questions, by report sequence, each once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionGroupReports {
    pub lane_thread_id: String,
    pub reports: Vec<QuestionContextRow>,
    /// Sequences of reports the read found but whose row does not decode, ascending, each once.
    pub unreadable: Vec<u64>,
}

/// One window of a lane's report history: the reports that decoded, and the sequences in the
/// same window whose rows do not decode (ascending, each once). A database failure fails the
/// read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LaneReportPage {
    pub reports: Vec<LaneReport>,
    pub unreadable: Vec<u64>,
}

impl LaneReportPage {
    /// The highest sequence the window covered, readable or not: the next `after_seq`.
    #[must_use]
    pub fn last_seq(&self) -> Option<u64> {
        let readable = self.reports.last().map(|report| report.report_seq);
        readable.max(self.unreadable.last().copied())
    }
}

/// The result of [`StorageHandle::append_lane_report`](crate::StorageHandle::append_lane_report).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneReportAppended {
    pub lane: LaneRecord,
    pub report: LaneReport,
}

/// Which lanes `lane_list` returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneListRequest {
    /// The lead whose managed lanes are listed. A lane that stops being managed by it
    /// (a detach) disappears from later pages; callers re-check read authority on every
    /// page.
    pub lead_thread_id: String,
    /// Only lanes under this policy; `None` for every managed lane.
    pub policy: Option<LanePolicy>,
    /// The `next_cursor` of the previous page; `None` starts a listing.
    pub cursor: Option<String>,
    /// Clamped to `1..=`[`LANE_LIST_PAGE_MAX`].
    pub limit: usize,
    /// `false` lists only lanes with no close standing; `true` lists every managed lane.
    /// Part of what a cursor is bound to: a continuation must repeat it.
    pub include_closed: bool,
}

/// A lane whose latest report row no longer decodes (another build's row, or damage).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatestReportUnreadable;

/// One entry of a `lane_list` page. Bounded: the brief is shown by its objective's
/// first bytes and its workspace declaration (for comparing branches and worktrees).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LaneListItem {
    pub lane_id: String,
    pub thread_id: String,
    pub policy: LanePolicy,
    pub management_revision: u64,
    pub brief_revision: u64,
    /// The value `lane_close` takes as `expected_request_revision`; it moves on lane
    /// input and on every new report.
    pub request_revision: u64,
    /// A close (by the lead, a human or a discard) stands as of this read. The lane's next
    /// real input or report clears it.
    pub closed: bool,
    /// The start of the objective, cut at a character boundary. A preview, not the brief.
    pub objective_preview: String,
    pub workspace: LaneWorkspaceDeclaration,
    pub root_run_id: Option<String>,
    pub generation: u64,
    pub created_at_ns: i64,
    pub last_activity_at_ns: i64,
    pub latest_report: Option<LaneReport>,
    /// The lane's latest report is stored but no longer readable, so `latest_report` is absent
    /// although the lane reported. Only this lane is affected: operations that need the report
    /// refuse with `lane_records_unreadable`. Omitted when false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub latest_report_unreadable: bool,
    /// Only for a lane running on a cluster core: where its link stands and why it may not
    /// progress (a stopped binding, operations waiting or of unknown outcome).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<serde_json::Value>,
}

/// One managed lane as the uncollected-lane accounting reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneCollectionEntry {
    pub lane_id: String,
    pub management_revision: u64,
    pub brief_revision: u64,
    /// A close (by the lead, a human or a discard) currently stands.
    pub closed: bool,
    /// Also `None` when the latest report cannot be decoded (the lane is then not terminal).
    pub latest_report: Option<LaneReport>,
}

/// One page of `lane_list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LaneListPage {
    /// At most [`LANE_LIST_PAGE_MAX`] entries; the whole page, serialized, is at most
    /// [`LANE_LIST_PAGE_MAX_BYTES`] bytes (cursor and fixed fields counted).
    pub items: Vec<LaneListItem>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
    /// The ledger revision the listing describes. All pages of one listing report the
    /// revision of its first page.
    pub snapshot_revision: u64,
    /// Lanes whose row could not be decoded and are therefore not in `items`: the rows in
    /// this page's range; on a first page, also the rows that have no place in the order.
    /// Not serialized when every row read.
    #[serde(skip_serializing_if = "UnreadableLanes::is_empty")]
    pub unreadable_lanes: UnreadableLanes,
}

/// Most lanes a warning names; the rest are only counted.
pub const LANE_UNREADABLE_NAMED_MAX: usize = 4;

/// Lanes a listing left out because their row does not decode (another build's row, or
/// damage). Bounded: at most [`LANE_UNREADABLE_NAMED_MAX`] ids, the rest only counted. An id
/// is named only by `note`, which keeps row content, error text and anything that looks like
/// a secret out of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UnreadableLanes {
    pub lane_ids: Vec<String>,
    pub omitted: u32,
}

impl UnreadableLanes {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lane_ids.is_empty() && self.omitted == 0
    }

    /// Records one lane that could not be read. `lane_id` is `None` when even the id column
    /// did not decode. The lane is named only if names are left, the id is a plain line
    /// within [`LANE_ID_MAX_BYTES`] and the secret check passes; otherwise it is counted.
    pub(crate) fn note(&mut self, lane_id: Option<&str>) {
        let name = lane_id.filter(|id| {
            self.lane_ids.len() < LANE_UNREADABLE_NAMED_MAX && lane_id_is_nameable(id)
        });
        match name {
            Some(id) => self.lane_ids.push(id.to_owned()),
            None => self.omitted = self.omitted.saturating_add(1),
        }
    }
}

/// Whether the id of a lane that cannot be read may be named in a log line, a reply or a
/// cursor: a plain line within [`LANE_ID_MAX_BYTES`] that passes the secret check. An id of
/// a damaged lane is untrusted text, so anything that fails is only counted.
pub(crate) fn lane_id_is_nameable(id: &str) -> bool {
    !id.trim().is_empty()
        && id.len() <= LANE_ID_MAX_BYTES
        && !id.chars().any(char::is_control)
        && crate::entity::SecretGuard::from_env()
            .check_text("lane_list", "unreadable_lane_id", id)
            .is_ok()
}

/// Longest stored event kind of a lane notice that is shown.
const LANE_EVENT_KIND_SHOWN_MAX_BYTES: usize = 64;

/// Whether the stored event kind of a lane notice may be shown. The column is untrusted text
/// once a row is damaged or was written by another build.
pub(crate) fn kind_is_showable(kind: &str) -> bool {
    !kind.is_empty()
        && kind.len() <= LANE_EVENT_KIND_SHOWN_MAX_BYTES
        && kind
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        && crate::entity::SecretGuard::from_env()
            .check_text("lane_record_issues", "event_kind", kind)
            .is_ok()
}

impl crate::Database {
    /// The lane notices addressed to `thread_id`, or of a lane it leads or is, that the
    /// current checks find a problem with, in row order. Read-only. Call it inside
    /// [`crate::Database::read_snapshot`] so that the rows and their ledger agree.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails. A row that cannot be read is listed.
    pub fn lane_record_issues(
        &self,
        thread_id: &str,
    ) -> Result<Vec<crate::lane_delivery::LaneRecordIssueRow>, crate::StorageError> {
        crate::repo::lane_delivery::record_issues(&self.conn, thread_id)
    }

    /// The withdrawal records of the lanes `thread_id` is or leads. Call it in the same
    /// [`crate::Database::read_snapshot`] as [`Self::lane_record_issues`].
    ///
    /// # Errors
    /// Returns an error if SQLite access fails. A record that cannot be read is listed.
    pub fn lane_withdrawal_records(
        &self,
        thread_id: &str,
    ) -> Result<Vec<crate::lane_delivery::LaneWithdrawalRow>, crate::StorageError> {
        crate::repo::lane_withdrawals::records(&self.conn, thread_id)
    }

    /// One lane, unless its thread was deleted by retention.
    ///
    /// # Errors
    /// Returns an error if SQLite access or row decoding fails.
    pub fn lane(&self, lane_id: &str) -> Result<Option<LaneRecord>, crate::StorageError> {
        crate::repo::lanes::get(&self.conn, lane_id)
    }

    /// The lane whose root lives in `thread_id`, if the thread is a lane.
    ///
    /// # Errors
    /// Returns an error if SQLite access or row decoding fails.
    pub fn lane_by_thread(
        &self,
        thread_id: &str,
    ) -> Result<Option<LaneRecord>, crate::StorageError> {
        crate::repo::lanes::get_by_thread(&self.conn, thread_id)
    }

    /// Every live lane that a lead manages now, as `(lane_id, lead_thread_id)` in lane ID
    /// order. A read-only scan, used to learn who each lane's lead is when nothing has
    /// announced it yet (after a restart).
    ///
    /// # Errors
    /// Returns an error if SQLite access or row decoding fails.
    pub fn managed_lane_leads(&self) -> Result<Vec<(String, String)>, crate::StorageError> {
        crate::repo::lanes::managed_lane_leads(&self.conn)
    }

    /// The threads of the lanes opened from `origin_thread_id`, in lane ID order: every
    /// live lane whose origin it is, closed ones included and whoever manages them now. A
    /// detach or a reattach changes the lead, never the origin.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails.
    pub fn lane_threads_opened_from(
        &self,
        origin_thread_id: &str,
    ) -> Result<Vec<String>, crate::StorageError> {
        crate::repo::lanes::live_thread_ids_opened_from(&self.conn, origin_thread_id)
    }

    /// The lanes `lead_thread_id` currently manages, in lane ID order. A read
    /// only membership scan: unlike `lane_list` it stores no cursor listing.
    ///
    /// # Errors
    /// Returns an error if SQLite access or row decoding fails.
    pub fn managed_lanes(
        &self,
        lead_thread_id: &str,
    ) -> Result<Vec<LaneRecord>, crate::StorageError> {
        crate::repo::lanes::managed_lanes(&self.conn, lead_thread_id)
    }

    /// The detached lanes (no lead manages them now) that `lead_thread_id` can find again,
    /// in lane ID order: those opened from it, and those it managed last (the lead of the
    /// most recent reattach or move, taken from the management receipts). A lane moved from A to B
    /// and detached there is found from B (and still from A, its origin). A read-only
    /// scan, so a client can find a detached lane again.
    ///
    /// # Errors
    /// Returns an error if SQLite access or row decoding fails.
    pub fn detached_lanes_for(
        &self,
        lead_thread_id: &str,
    ) -> Result<Vec<LaneRecord>, crate::StorageError> {
        crate::repo::lanes::detached_lanes_for(&self.conn, lead_thread_id)
    }

    /// [`Self::managed_lanes`] that leaves out a lane whose row does not decode and names
    /// it in the returned warning instead. Any other failure is still an error.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails.
    pub fn managed_lanes_lenient(
        &self,
        lead_thread_id: &str,
    ) -> Result<(Vec<LaneRecord>, UnreadableLanes), crate::StorageError> {
        crate::repo::lanes::managed_lanes_lenient(&self.conn, lead_thread_id)
    }

    /// [`Self::detached_lanes_for`] that leaves out a lane whose row does not decode and
    /// names it in the returned warning instead. Any other failure is still an error.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails.
    pub fn detached_lanes_for_lenient(
        &self,
        lead_thread_id: &str,
    ) -> Result<(Vec<LaneRecord>, UnreadableLanes), crate::StorageError> {
        crate::repo::lanes::detached_lanes_for_lenient(&self.conn, lead_thread_id)
    }

    /// The leads that can find `lane_id` again once it is detached (see
    /// [`Self::detached_lanes_for`]); empty for an unknown lane.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails.
    pub fn lane_finders(&self, lane_id: &str) -> Result<Vec<String>, crate::StorageError> {
        crate::repo::lanes::lane_finders(&self.conn, lane_id)
    }

    /// Reports of a lane after `after_seq`, oldest first, at most [`LANE_REPORTS_PAGE_MAX`]
    /// rows. A row that does not decode is listed in [`LaneReportPage::unreadable`] (and
    /// counts toward the window) instead of failing the read.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails.
    pub fn lane_reports(
        &self,
        lane_id: &str,
        after_seq: u64,
        limit: usize,
    ) -> Result<LaneReportPage, crate::StorageError> {
        crate::repo::lanes::reports(&self.conn, lane_id, after_seq, limit)
    }

    /// The report with exactly this sequence, or `None` when the lane has none. A row that
    /// does not decode is an error; no other report stands in for it.
    ///
    /// # Errors
    /// Returns an error if SQLite access or row decoding fails.
    pub fn lane_report(
        &self,
        lane_id: &str,
        seq: u64,
    ) -> Result<Option<LaneReport>, crate::StorageError> {
        crate::repo::lanes::report_at(&self.conn, lane_id, seq)
    }

    /// The lane's report as every reader of its present state sees it: the latest report, or
    /// none when that is an `activated_claim_requires_chat_resume` notice a human's explicit
    /// chat continuation already used up. History stays in [`Self::lane_reports`].
    ///
    /// # Errors
    /// Returns an error if SQLite access or row decoding fails.
    pub fn lane_current_report(
        &self,
        lane_id: &str,
    ) -> Result<Option<LaneReport>, crate::StorageError> {
        let Some(lane) = crate::repo::lanes::get(&self.conn, lane_id)? else {
            return Ok(None);
        };
        crate::repo::lanes::current_report(&self.conn, &lane)
    }

    /// [`Self::lane_current_report`] at a per-lane isolation boundary (#1899): the same liveness
    /// read first, so an unknown or deleted lane is `Ok(Ok(None))`; then a latest report that no
    /// longer decodes is `Ok(Err(LatestReportUnreadable))` for this lane alone, logged.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails, the lane row does not decode, or reading the
    /// report fails other than by decoding.
    pub fn lane_current_report_isolated(
        &self,
        lane_id: &str,
    ) -> Result<Result<Option<LaneReport>, LatestReportUnreadable>, crate::StorageError> {
        let Some(lane) = crate::repo::lanes::get(&self.conn, lane_id)? else {
            return Ok(Ok(None));
        };
        crate::repo::lanes::current_report_isolated(&self.conn, &lane)
    }

    /// The reports around a question group of a lane, bounded (see [`QuestionGroupReports`]).
    ///
    /// # Errors
    /// Returns an error if SQLite access or row decoding fails.
    pub fn question_group_reports(
        &self,
        group_id: &str,
    ) -> Result<Option<QuestionGroupReports>, crate::StorageError> {
        crate::repo::lanes::group_context(&self.conn, group_id)
    }

    /// Recoverable creation intents whose root never started, in lane ID order
    /// (at most 200). Explicitly cancelled or locally failed intents are excluded.
    ///
    /// # Errors
    /// Returns an error if SQLite access or row decoding fails.
    pub fn unstarted_lanes(&self, limit: usize) -> Result<Vec<LaneRecord>, crate::StorageError> {
        crate::repo::lanes::unstarted(&self.conn, limit)
    }

    /// The same scan and bounds as [`Self::unstarted_lanes`], excluding graph-owned
    /// root/seed run identities BEFORE LIMIT. Also use this for retry existence checks.
    ///
    /// # Errors
    /// Returns an error on unreadable seeds or SQLite failures (never starts them).
    pub fn unstarted_lanes_excluding(
        &self,
        limit: usize,
        excluded_runs: &std::collections::BTreeSet<String>,
    ) -> Result<Vec<LaneRecord>, crate::StorageError> {
        crate::repo::lanes::unstarted_excluding(&self.conn, limit, excluded_runs)
    }
}

#[cfg(test)]
mod unreadable_tests {
    use super::*;

    #[test]
    fn a_lane_is_named_only_when_its_id_is_plain_and_names_are_left() {
        let secret = format!("sk-{}", "abcdefghijklmnopqrstuvwxyz0123456789");
        let mut warning = UnreadableLanes::default();
        for id in [
            None,
            Some(""),
            Some("  "),
            Some("two\nlines"),
            Some(secret.as_str()),
            Some(&"x".repeat(LANE_ID_MAX_BYTES + 1)),
        ] {
            warning.note(id);
        }
        assert!(warning.lane_ids.is_empty());
        assert_eq!(warning.omitted, 6);

        let mut warning = UnreadableLanes::default();
        for n in 0..LANE_UNREADABLE_NAMED_MAX + 2 {
            warning.note(Some(&format!("lane-{n}")));
        }
        assert_eq!(warning.lane_ids.len(), LANE_UNREADABLE_NAMED_MAX);
        assert_eq!(warning.omitted, 2);
        assert!(!serde_json::to_string(&warning).unwrap().contains(&secret));
    }
}

#[cfg(test)]
mod shown_text_tests {
    use super::*;

    #[test]
    fn a_kind_and_a_lane_id_are_shown_only_when_plain() {
        // Token-shaped and made of the characters a kind may use.
        let token = format!("gh{}_{}", "p", "z".repeat(36));
        assert!(kind_is_showable("future_kind2"));
        for kind in [
            "",
            "Ready",
            "two\nlines",
            "has space",
            token.as_str(),
            &"k".repeat(LANE_EVENT_KIND_SHOWN_MAX_BYTES + 1),
        ] {
            assert!(!kind_is_showable(kind), "{kind:?}");
        }
        assert!(kind_is_showable(
            &"k".repeat(LANE_EVENT_KIND_SHOWN_MAX_BYTES)
        ));
        assert!(lane_id_is_nameable(&"x".repeat(LANE_ID_MAX_BYTES)));
        for id in ["", "two\nlines", token.as_str()] {
            assert!(!lane_id_is_nameable(id), "{id:?}");
        }
    }
}
