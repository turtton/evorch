//! The lane ledger's writes and reads through the single writer.

use std::sync::mpsc;

use rusqlite::Connection;

use super::{Command, StorageHandle};
use crate::StorageError;
use crate::lanes::{
    LaneBrief, LaneCreation, LaneListPage, LaneListRequest, LaneRecord, LaneReport,
    LaneReportAppended, LaneReportInput, LaneUpdate, NewLane, UnreadableLanes,
};

/// A job for the writer thread.
pub(super) type LaneJob = Box<dyn FnOnce(&Connection) + Send>;

impl StorageHandle {
    /// Tells the leads of the withdrawals an update collected that have not been told, at most
    /// `limit` of them after record `after_id`. Returns the record to continue after, or `None`
    /// when none is left.
    ///
    /// # Errors
    /// Returns an error if the records cannot be read or the writer is closed. One record that
    /// fails is left for a later call.
    pub fn send_pending_lane_withdrawal_notices(
        &self,
        after_id: i64,
        limit: usize,
        at_ns: i64,
    ) -> Result<Option<i64>, StorageError> {
        self.lane_job(true, move |conn| {
            crate::repo::lane_withdrawals::send_pending(conn, after_id, limit, at_ns)
        })
    }

    /// Queues a notice as the lane ledger does, for tests of a notice that no product path
    /// makes. A remote lead's notice is written to its journal.
    ///
    /// # Errors
    /// Returns an error for a stale or unknown lane, a removed thread, SQLite failure or a
    /// closed writer.
    #[cfg(feature = "test-support")]
    pub fn enqueue_lane_notice_for_test(
        &self,
        notice: crate::lane_delivery::LaneNotification,
    ) -> Result<String, StorageError> {
        self.lane_job(true, move |conn| {
            crate::repo::lane_delivery::enqueue_for_test(conn, notice)
        })
    }

    /// Runs `sql` in one immediate transaction on the writer connection, so that a test can
    /// set up or damage stored state without opening the database a second time.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    #[cfg(feature = "test-support")]
    pub fn execute_batch_for_test(&self, sql: &str) -> Result<(), StorageError> {
        let sql = sql.to_owned();
        self.lane_job(true, move |conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            tx.execute_batch(&sql)?;
            tx.commit()?;
            Ok(())
        })
    }

    /// The first column of the one row `sql` selects.
    ///
    /// # Errors
    /// Returns an error when no row matches, the value does not decode, SQLite fails or the
    /// writer is closed.
    #[cfg(feature = "test-support")]
    pub fn query_row_for_test<T: rusqlite::types::FromSql + Send + 'static>(
        &self,
        sql: &str,
    ) -> Result<T, StorageError> {
        let sql = sql.to_owned();
        self.lane_read(move |conn| Ok(conn.query_row(&sql, [], |row| row.get(0))?))
    }

    /// The problems of stored notices as `thread` is told them.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    #[cfg(feature = "test-support")]
    pub fn lane_record_issues_for_test(
        &self,
        thread: &str,
    ) -> Result<Vec<crate::lane_delivery::LaneRecordIssueRow>, StorageError> {
        let thread = thread.to_owned();
        self.lane_read(move |conn| crate::repo::lane_delivery::record_issues(conn, &thread))
    }

    /// Every column of every row of `table` by rowid. Values are kept as SQLite holds them, so
    /// that a column that does not decode still compares.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    #[cfg(feature = "test-support")]
    pub fn table_rows_for_test(
        &self,
        table: &str,
    ) -> Result<
        std::collections::BTreeMap<i64, std::collections::BTreeMap<String, String>>,
        StorageError,
    > {
        let sql = format!("SELECT rowid,* FROM {table}");
        self.lane_read(move |conn| {
            let mut statement = conn.prepare(&sql)?;
            let names: Vec<String> = statement
                .column_names()
                .into_iter()
                .map(str::to_owned)
                .collect();
            let mut rows = statement.query([])?;
            let mut all = std::collections::BTreeMap::new();
            while let Some(row) = rows.next()? {
                let mut columns = std::collections::BTreeMap::new();
                for (index, name) in names.iter().enumerate().skip(1) {
                    columns.insert(name.clone(), format!("{:?}", row.get_ref(index)?));
                }
                all.insert(row.get(0)?, columns);
            }
            Ok(all)
        })
    }

    fn lane_write<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Connection) -> Result<T, StorageError> + Send + 'static,
    ) -> Result<T, StorageError> {
        self.lane_job(true, work)
    }

    fn lane_read<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Connection) -> Result<T, StorageError> + Send + 'static,
    ) -> Result<T, StorageError> {
        self.lane_job(false, work)
    }

    pub(crate) fn lane_job<T: Send + 'static>(
        &self,
        writes: bool,
        work: impl FnOnce(&Connection) -> Result<T, StorageError> + Send + 'static,
    ) -> Result<T, StorageError> {
        let mut admission = writes.then(|| self.request_admission()).flatten();
        let outcome = self.activity_job(work);
        Self::retain_failed_admission(&mut admission, &outcome);
        outcome
    }
    /// Writer jobs changing archive, lineage or lane authority. The stamp is not
    /// held during I/O; the write is marked in flight until the transaction returns.
    pub(crate) fn thread_ledger_job<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Connection) -> Result<T, StorageError> + Send + 'static,
    ) -> Result<T, StorageError> {
        let clock = self.thread_ledger_clock().clone();
        self.lane_job(true, move |conn| clock.write(|| work(conn)))
    }

    /// Transactions that may set or clear `current_close_id`, but do not
    /// change retained/restart authority:
    /// - explicit close, lane user input and lane notification adoption;
    /// - direct and outbox-backed reports, including monitor and recovery failures;
    /// - direct and instruction-based brief replacement.
    ///
    /// The writer actor also fences receipt inserts (plain, context or snapshot
    /// writes). Management/topology and retention tombstones use the existing
    /// thread ledger fence, which invalidates both observations.
    pub(crate) fn close_archive_job<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Connection) -> Result<T, StorageError> + Send + 'static,
    ) -> Result<T, StorageError> {
        let clock = self.thread_ledger_clock().clone();
        self.lane_job(true, move |conn| clock.write_close(|| work(conn)))
    }

    /// A lane job without a foreground admission: the caller registers one, or the work is
    /// not a foreground intent (the gate stamps are not moved by it).
    pub(crate) fn activity_job<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Connection) -> Result<T, StorageError> + Send + 'static,
    ) -> Result<T, StorageError> {
        let (reply, result) = mpsc::channel();
        let job: LaneJob = Box::new(move |conn| {
            let _ = reply.send(work(conn));
        });
        self.0
            .send(Command::Lane(job))
            .map_err(|_| StorageError::WriterClosed)?;
        result.recv().map_err(|_| StorageError::WriterClosed)?
    }

    /// Creates a lane, or returns the lane an earlier identical request created
    /// (`created == false`, no event due). Writes the lane's thread row (lineage kind
    /// `lane`) in the same transaction, so a crash before the root starts loses
    /// nothing: [`Self::unstarted_lanes`] finds the intent again.
    ///
    /// # Errors
    /// Oversized or empty input, a secret-bearing text, a reused creation key with a
    /// different brief, an ID owned by another lane, a tombstoned thread/run or a closed writer.
    pub fn create_lane(&self, new: NewLane) -> Result<LaneCreation, StorageError> {
        self.thread_ledger_job(move |conn| crate::repo::lanes::create(conn, &new))
    }

    /// Records a root start or restart: the generation moves from
    /// `expected_generation` (0 for the first start) to the next one and the lane's
    /// root run becomes `root_run_id`.
    ///
    /// # Errors
    /// `StaleRevision { kind: "generation" }` when another start won, `LaneNotFound`, a
    /// blocked creation intent (StartBlocked), a tombstoned run or a closed writer.
    pub fn start_lane_run(
        &self,
        lane_id: &str,
        expected_generation: u64,
        root_run_id: &str,
        at_ns: i64,
    ) -> Result<LaneRecord, StorageError> {
        let (lane_id, root_run_id) = (lane_id.to_owned(), root_run_id.to_owned());
        self.thread_ledger_job(move |conn| {
            crate::repo::lanes::start_run(conn, &lane_id, expected_generation, &root_run_id, at_ns)
        })
    }

    /// Blocks a creation intent that was cancelled, failed locally or stopped by the
    /// operator. A started lane and an already blocked intent are unchanged; the first
    /// reason wins, except that an operator stop (resumable) is hardened by a later
    /// cancellation or failure (permanent), never the other way round.
    ///
    /// # Errors
    /// Invalid or secret-bearing reason (maximum 1 KiB), missing lane or a closed
    /// writer. Success is the durable cancellation boundary.
    pub fn block_lane_start(
        &self,
        lane_id: &str,
        reason: &str,
        at_ns: i64,
    ) -> Result<LaneUpdate, StorageError> {
        let (lane_id, reason) = (lane_id.to_owned(), reason.to_owned());
        self.lane_write(move |conn| crate::repo::lanes::block_start(conn, &lane_id, &reason, at_ns))
    }

    /// Lets an intent that [`block_lane_start`](Self::block_lane_start) stopped for the
    /// operator ([`LANE_START_OPERATOR_STOP`](crate::lanes::LANE_START_OPERATOR_STOP))
    /// be recovered and started again. A cancelled or locally failed intent stays
    /// blocked (`StartBlocked`); a started or unblocked lane is unchanged.
    ///
    /// # Errors
    /// `StartBlocked`, a missing lane or a closed writer.
    pub fn resume_lane_start(&self, lane_id: &str, at_ns: i64) -> Result<LaneUpdate, StorageError> {
        let lane_id = lane_id.to_owned();
        self.lane_write(move |conn| crate::repo::lanes::resume_start(conn, &lane_id, at_ns))
    }

    /// Appends a report. The ledger numbers it (1, 2, 3, …) and never changes it
    /// afterwards; the producer cannot choose the sequence.
    ///
    /// # Errors
    /// An empty or oversized report (summary over 3 KiB (3,072 UTF-8 bytes), over 8
    /// artifact references, over 4 KiB serialized in all), a secret-bearing text,
    /// `LaneNotFound` or a closed writer.
    pub fn append_lane_report(
        &self,
        lane_id: &str,
        expected_management_revision: u64,
        report: LaneReportInput,
        at_ns: i64,
    ) -> Result<LaneReportAppended, StorageError> {
        let lane_id = lane_id.to_owned();
        self.close_archive_job(move |conn| {
            crate::repo::lanes::append_report(
                conn,
                &lane_id,
                expected_management_revision,
                &report,
                at_ns,
            )
        })
    }

    /// Replaces the brief from `expected_revision`, the brief revision the caller read.
    ///
    /// # Errors
    /// `StaleRevision { kind: "brief" }`, an invalid brief or one whose policy differs
    /// from the lane's, `LaneNotFound` or a closed writer.
    pub fn revise_lane_brief(
        &self,
        lane_id: &str,
        expected_revision: u64,
        brief: LaneBrief,
        at_ns: i64,
    ) -> Result<LaneUpdate, StorageError> {
        let lane_id = lane_id.to_owned();
        self.close_archive_job(move |conn| {
            crate::repo::lanes::revise_brief(conn, &lane_id, expected_revision, &brief, at_ns)
        })
    }

    /// Records real activity (for example a turn of the lane) at `at_ns`; the stored
    /// time only moves forward. Reads and monitor ticks must not call this.
    ///
    /// # Errors
    /// `LaneNotFound` or a closed writer.
    pub fn touch_lane_activity(
        &self,
        lane_id: &str,
        at_ns: i64,
    ) -> Result<LaneRecord, StorageError> {
        let lane_id = lane_id.to_owned();
        self.lane_write(move |conn| crate::repo::lanes::touch_activity(conn, &lane_id, at_ns))
    }

    /// Registers the semantic key of a notification (lane, management revision, kind and
    /// the question / artifact revision / failure episode it is about). `true` when the
    /// key is new, `false` for a repeat. The vessel for the delivery contract of Phase 1c.
    ///
    /// # Errors
    /// `StaleRevision { kind: "management" }`, `LaneNotFound` or a closed writer.
    pub fn register_lane_delivery_key(
        &self,
        lane_id: &str,
        management_revision: u64,
        event_kind: &str,
        dedupe_key: &str,
        at_ns: i64,
    ) -> Result<bool, StorageError> {
        let (lane_id, event_kind, dedupe_key) = (
            lane_id.to_owned(),
            event_kind.to_owned(),
            dedupe_key.to_owned(),
        );
        self.lane_write(move |conn| {
            crate::repo::lanes::register_delivery_key(
                conn,
                &lane_id,
                management_revision,
                &event_kind,
                &dedupe_key,
                at_ns,
            )
        })
    }

    /// One page of the lanes a lead manages: newest real activity first, ties by lane
    /// ID, at most 20 entries and 16 KiB. Lanes whose close stands are left out unless
    /// `include_closed` is set. A listing that needs more than one page is
    /// frozen on its first page, so the pages of one listing neither repeat nor skip a
    /// lane; a cursor whose listing was evicted is `LaneCursor(Stale)`, and so is one
    /// whose next returned lane was closed after the listing began (without `include_closed`).
    ///
    /// # Errors
    /// `LaneCursor(..)` for a stale, foreign or malformed cursor, an empty lead, or a
    /// closed writer. A first page may store its listing.
    pub fn lane_list(&self, request: LaneListRequest) -> Result<LaneListPage, StorageError> {
        self.lane_write(move |conn| crate::repo::lanes::list(conn, &request))
    }

    /// One lane, read through the writer so it is current with the caller's last write.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn lane(&self, lane_id: &str) -> Result<Option<LaneRecord>, StorageError> {
        let lane_id = lane_id.to_owned();
        self.lane_read(move |conn| crate::repo::lanes::get(conn, &lane_id))
    }

    /// The lane whose root lives in `thread_id`, if the thread is a lane.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn lane_by_thread(&self, thread_id: &str) -> Result<Option<LaneRecord>, StorageError> {
        let thread_id = thread_id.to_owned();
        self.lane_read(move |conn| crate::repo::lanes::get_by_thread(conn, &thread_id))
    }

    /// Reports of a lane after `after_seq`, oldest first, at most 50 rows; a row that does not
    /// decode is listed in the page's `unreadable` instead of failing the read.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn lane_reports(
        &self,
        lane_id: &str,
        after_seq: u64,
        limit: usize,
    ) -> Result<crate::lanes::LaneReportPage, StorageError> {
        let lane_id = lane_id.to_owned();
        self.lane_read(move |conn| crate::repo::lanes::reports(conn, &lane_id, after_seq, limit))
    }

    /// The report with exactly this sequence, or `None` when there is none; a row that does
    /// not decode is an error and no other report stands in for it.
    ///
    /// # Errors
    /// Returns an error for SQLite failure, a row that does not decode, or a closed writer.
    pub fn lane_report(&self, lane_id: &str, seq: u64) -> Result<Option<LaneReport>, StorageError> {
        let lane_id = lane_id.to_owned();
        self.lane_read(move |conn| crate::repo::lanes::report_at(conn, &lane_id, seq))
    }

    /// Whether `report` is an `activated_claim_requires_chat_resume` notice that a human's
    /// explicit chat continuation already used up (it names its own episode and the episode
    /// names it). Any other report is not.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn lane_report_consumed(&self, report: LaneReport) -> Result<bool, StorageError> {
        self.lane_read(move |conn| crate::repo::lanes::dismissed_resume_report(conn, &report))
    }

    /// [`crate::Database::lane_current_report`] through the writer.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn lane_current_report(&self, lane_id: &str) -> Result<Option<LaneReport>, StorageError> {
        let lane_id = lane_id.to_owned();
        self.lane_read(move |conn| {
            let Some(lane) = crate::repo::lanes::get(conn, &lane_id)? else {
                return Ok(None);
            };
            crate::repo::lanes::current_report(conn, &lane)
        })
    }

    /// Internal live membership scan without creating/evicting lane_list cursors.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn managed_lanes(&self, lead_thread_id: &str) -> Result<Vec<LaneRecord>, StorageError> {
        let lead = lead_thread_id.to_owned();
        self.lane_read(move |conn| crate::repo::lanes::managed_lanes(conn, &lead))
    }

    /// What the uncollected-lane accounting needs of each lane `lead_thread_id` manages,
    /// read in one writer job so membership, close and latest report agree. Read only.
    /// A lane whose row does not decode is left out and named in the returned warning.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn lane_collection_view(
        &self,
        lead_thread_id: &str,
    ) -> Result<(Vec<crate::lanes::LaneCollectionEntry>, UnreadableLanes), StorageError> {
        let lead = lead_thread_id.to_owned();
        self.lane_read(move |conn| crate::repo::lanes::collection_view(conn, &lead))
    }

    /// Read an existing creation intent, including after detach or before start.
    /// This does not create, start, update or acknowledge anything.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn lane_by_creation_key(
        &self,
        origin_thread_id: &str,
        creation_key: &str,
    ) -> Result<Option<LaneRecord>, StorageError> {
        let origin = origin_thread_id.to_owned();
        let key = creation_key.to_owned();
        self.lane_read(move |conn| crate::repo::lanes::get_by_creation_key(conn, &origin, &key))
    }

    /// Recoverable creation intents a crash left, in lane ID order, at most
    /// `limit` (200 at most). Cancelled or locally failed intents are excluded.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn unstarted_lanes(&self, limit: usize) -> Result<Vec<LaneRecord>, StorageError> {
        self.lane_read(move |conn| crate::repo::lanes::unstarted(conn, limit))
    }

    /// Exclude graph-owned seed/root IDs before applying the scan limit. The
    /// initial scan and retry existence check must use the same frozen set.
    ///
    /// # Errors
    /// Returns an error for unreadable seeds, SQLite failure or a closed writer.
    pub fn unstarted_lanes_excluding(
        &self,
        limit: usize,
        excluded_runs: &std::collections::BTreeSet<String>,
    ) -> Result<Vec<LaneRecord>, StorageError> {
        let excluded = excluded_runs.clone();
        self.lane_read(move |conn| crate::repo::lanes::unstarted_excluding(conn, limit, &excluded))
    }

    /// [`Self::unstarted_lanes_excluding`] for recovery: a lane whose row does not decode is
    /// left out and named in the returned warning, and neither it nor a lane of
    /// `skipped_lanes` uses up `limit`.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn unstarted_lanes_excluding_lenient(
        &self,
        limit: usize,
        excluded_runs: &std::collections::BTreeSet<String>,
        skipped_lanes: &std::collections::BTreeSet<String>,
    ) -> Result<(Vec<LaneRecord>, UnreadableLanes), StorageError> {
        let excluded = excluded_runs.clone();
        let skipped = skipped_lanes.clone();
        self.lane_read(move |conn| {
            crate::repo::lanes::unstarted_excluding_lenient(conn, limit, &excluded, &skipped)
        })
    }

    /// Tells the lead of each unstarted lane whose row does not decode that the lane was not
    /// started: a `Failed` notice without a report for a local lead, a `start_failed` journal
    /// row for a remote one. Each is queued once however often this is called. Returns the
    /// local leads that have such a notice.
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer. A notice that one lane cannot
    /// be given is logged and does not stop the others.
    pub fn notify_unreadable_unstarted_lanes(
        &self,
        excluded_runs: &std::collections::BTreeSet<String>,
        at_ns: i64,
    ) -> Result<Vec<String>, StorageError> {
        let excluded = excluded_runs.clone();
        self.lane_job(true, move |conn| {
            crate::repo::lane_delivery::notify_unreadable_unstarted(conn, &excluded, at_ns)
        })
    }
}
