//! Durable immutable admission and fenced learning attempts.
//! Attempt changes, private staging and atomic publication live in `attempts`.
pub(crate) mod attempts;
pub use attempts::*;

use crate::{Database, StorageError};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

/// Who may run a job again after its origin died: only a core, and only its own config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LearningOriginKind {
    Core,
    Gui,
}

impl LearningOriginKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Core => "Core",
            Self::Gui => "Gui",
        }
    }
    fn parse(text: &str) -> Result<Self, StorageError> {
        match text {
            "Core" => Ok(Self::Core),
            "Gui" => Ok(Self::Gui),
            other => Err(corrupt(format!("unknown learning origin kind {other}"))),
        }
    }
}

/// The process (and incarnation of it) that owns a job.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LearningOrigin {
    pub kind: LearningOriginKind,
    /// Random per incarnation. A process that `exec`s keeps its pid, so the pid alone
    /// cannot tell the successor from its predecessor; the instance can.
    pub instance: String,
    pub pid: u32,
    /// `/proc/<pid>/stat` start time, so a recycled pid is not mistaken for the origin.
    pub start_ticks: Option<u64>,
    pub boot_id: Option<String>,
    /// Pid namespace, so a pid that this namespace cannot see is "unknown", not "dead".
    pub pid_ns: Option<String>,
    /// Identity of the config directory a core serves; a core only takes over its own.
    pub config_identity: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LearningJobState {
    Pending,
    Started,
    Interrupted,
    Finished,
    Failed,
    Abandoned,
}

impl LearningJobState {
    pub const ALL: [Self; 6] = [
        Self::Pending,
        Self::Started,
        Self::Interrupted,
        Self::Finished,
        Self::Failed,
        Self::Abandoned,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Started => "Started",
            Self::Interrupted => "Interrupted",
            Self::Finished => "Finished",
            Self::Failed => "Failed",
            Self::Abandoned => "Abandoned",
        }
    }
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending | Self::Started | Self::Interrupted)
    }
    fn parse(text: &str) -> Result<Self, StorageError> {
        Self::ALL
            .into_iter()
            .find(|state| state.as_str() == text)
            .ok_or_else(|| corrupt(format!("unknown learning job state {text}")))
    }
}

/// Everything admission stores. `evidence_json` is opaque to storage and immutable.
#[derive(Debug, Clone)]
pub struct NewLearningJob {
    pub task_id: String,
    pub roots: Vec<String>,
    pub goal: bool,
    /// A close or idle pass: it spends the daily quota but claims no root, so it never
    /// blocks a Goal or a Done. Progress keeps it from repeating itself.
    pub boundary: bool,
    pub daily_limit: u32,
    pub origin: LearningOrigin,
    pub project: String,
    pub source_run_id: String,
    pub prompt: String,
    pub evidence_json: String,
    /// What this admission records as seen, stored in the same transaction.
    pub progress: Vec<crate::learning_progress::ProgressWrite>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LearningAdmission {
    Admitted,
    /// A compare-and-swap progress write found newer progress; nothing was stored.
    ProgressConflict,
    /// The task or one of its roots was already admitted.
    Duplicate,
    QuotaExhausted,
    /// The caller's fence was already set when the writer took its turn, so nothing was
    /// stored and no quota was spent.
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LearningJob {
    pub task_id: String,
    pub state: LearningJobState,
    pub goal: bool,
    pub project: String,
    pub source_run_id: String,
    pub origin: LearningOrigin,
    pub revision: u64,
    pub attempt: u32,
    pub max_attempts: u32,
    pub generation: u64,
    pub suspension_id: Option<String>,
    pub publication: Option<String>,
    pub extraction_run: Option<String>,
    pub review_run: Option<String>,
    pub admitted_at_ns: i64,
    pub started_at_ns: Option<i64>,
    pub finished_at_ns: Option<i64>,
    pub reason: Option<String>,
}

/// Evidence whose digest was verified against the stored one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LearningJobEvidence {
    pub prompt: String,
    pub evidence_json: String,
}

#[derive(Debug)]
pub(crate) enum Write {
    /// The optional fence is held across the whole admission transaction, commit included.
    Admit(
        Box<NewLearningJob>,
        i64,
        Option<std::sync::Arc<AdmissionFence>>,
    ),
    Attempt(Box<LearningAttemptWrite>, i64),
    /// Records the listed roots as seen without a job, a claim or quota.
    Baseline(Vec<crate::learning_progress::ProgressWrite>),
    Adopt {
        task_id: String,
        from_instance: String,
        revision: u64,
        to: Box<LearningOrigin>,
    },
}

/// What orders a caller's cancel against an admission's commit.
///
/// The writer holds the fence across the whole admission transaction, commit included, and
/// [`AdmissionFence::cancel`] takes the same lock. So a cancel that returned is either seen by
/// the writer, which then stores nothing and spends no quota, or it waited for the commit and
/// came after the admission, which it does not affect. There is no moment in between.
#[derive(Default)]
pub struct AdmissionFence {
    lock: std::sync::Mutex<()>,
    cancelled: std::sync::atomic::AtomicBool,
    #[cfg(any(test, feature = "test-support"))]
    hold: std::sync::Mutex<Option<std::sync::Arc<std::sync::Barrier>>>,
}

impl std::fmt::Debug for AdmissionFence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdmissionFence")
            .field("cancelled", &self.is_cancelled())
            .finish_non_exhaustive()
    }
}

impl AdmissionFence {
    #[must_use]
    pub fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::default()
    }

    /// Withdraws the admission. Waits for an admission that is committing right now, so when
    /// this returns the writer either has committed it or will see the cancel.
    pub fn cancel(&self) {
        let _ordered = self.enter();
        self.cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn enter(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Test hook: the writer waits twice on `barrier` after its last write and before the
    /// commit, once to meet the test and once to part from it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn hold_before_commit(&self, barrier: std::sync::Arc<std::sync::Barrier>) {
        *self
            .hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(barrier);
    }

    #[cfg(any(test, feature = "test-support"))]
    fn wait_before_commit(&self) {
        let barrier = self
            .hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(barrier) = barrier {
            barrier.wait();
            barrier.wait();
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Written {
    Admission(LearningAdmission),
    Applied(bool),
}

pub(crate) fn write(conn: &Connection, write: Write) -> Result<Written, StorageError> {
    let previous: i64 = conn.pragma_query_value(None, "synchronous", |row| row.get(0))?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    let result = write_full(conn, write);
    conn.pragma_update(None, "synchronous", previous)?;
    result
}

fn write_full(conn: &Connection, write: Write) -> Result<Written, StorageError> {
    match write {
        Write::Admit(job, at_ns, fence) => {
            admit(conn, &job, at_ns, fence.as_deref()).map(Written::Admission)
        }
        Write::Baseline(writes) => in_transaction(conn, |tx| {
            if !crate::learning_progress::matches_stored(tx, &writes)? {
                return Ok(false);
            }
            crate::learning_progress::apply(tx, &writes)?;
            Ok(true)
        })
        .map(Written::Applied),
        Write::Attempt(command, at_ns) => {
            attempts::write(conn, *command, at_ns).map(Written::Applied)
        }
        Write::Adopt {
            task_id,
            from_instance,
            revision,
            to,
        } => in_transaction(conn, |tx| {
            if to.kind != LearningOriginKind::Core
                || to.config_identity.as_deref().is_none_or(str::is_empty)
            {
                return Ok(false);
            }
            Ok(tx.execute(
                "UPDATE learning_jobs SET origin_instance=?4, origin_pid=?5, origin_start_ticks=?6,
                        origin_boot_id=?7, origin_pid_ns=?8, config_identity=?9, revision=revision+1
                 WHERE task_id=?1 AND state='Pending' AND origin_kind='Core'
                   AND origin_instance=?2 AND revision=?3 AND config_identity=?9",
                params![
                    task_id,
                    from_instance,
                    i64::try_from(revision).map_err(|_| StorageError::OutOfRange("revision"))?,
                    to.instance,
                    i64::from(to.pid),
                    to.start_ticks
                        .map(i64::try_from)
                        .transpose()
                        .map_err(|_| StorageError::OutOfRange("start ticks"))?,
                    to.boot_id,
                    to.pid_ns,
                    to.config_identity,
                ],
            )? == 1)
        })
        .map(Written::Applied),
    }
}

fn in_transaction<T>(
    conn: &Connection,
    body: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T, StorageError>,
) -> Result<T, StorageError> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let value = body(&tx)?;
    tx.commit()?;
    Ok(value)
}

fn admit(
    conn: &Connection,
    job: &NewLearningJob,
    at_ns: i64,
    fence: Option<&AdmissionFence>,
) -> Result<LearningAdmission, StorageError> {
    // UTC days, shared across reopen and concurrent runtime instances.
    let day = at_ns.div_euclid(86_400_000_000_000);
    // Held until the transaction below has committed or rolled back: a cancel is either
    // already visible here, and nothing is written, or it waits and lands after the commit.
    let _ordered = fence.map(AdmissionFence::enter);
    if fence.is_some_and(AdmissionFence::is_cancelled) {
        return Ok(LearningAdmission::Cancelled);
    }
    in_transaction(conn, |tx| {
        if !crate::learning_progress::matches_stored(tx, &job.progress)? {
            return Ok(LearningAdmission::ProgressConflict);
        }
        let kind = crate::learning::ClaimKind::of(job.goal, job.boundary);
        if !crate::learning::claim_in(tx, &job.task_id, &job.roots, kind, job.daily_limit, day)? {
            return refusal(tx, job, day);
        }
        let origin = &job.origin;
        tx.execute(
            "INSERT INTO learning_jobs(task_id, state, is_goal, project, source_run_id,
                 origin_kind, origin_instance, origin_pid, origin_start_ticks, origin_boot_id,
                 origin_pid_ns, config_identity, admitted_at_ns, max_attempts)
             VALUES(?1,'Pending',?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            params![
                job.task_id,
                job.goal,
                job.project,
                job.source_run_id,
                origin.kind.as_str(),
                origin.instance,
                i64::from(origin.pid),
                origin
                    .start_ticks
                    .map(i64::try_from)
                    .transpose()
                    .map_err(|_| StorageError::OutOfRange("start ticks"))?,
                origin.boot_id,
                origin.pid_ns,
                origin.config_identity,
                at_ns,
                MAX_LEARNING_ATTEMPTS,
            ],
        )?;
        tx.execute(
            "INSERT INTO learning_job_evidence(task_id, prompt, evidence_json, sha256)
             VALUES(?1,?2,?3,?4)",
            params![
                job.task_id,
                job.prompt,
                job.evidence_json,
                digest(&job.prompt, &job.evidence_json)
            ],
        )?;
        crate::learning_progress::apply(tx, &job.progress)?;
        #[cfg(any(test, feature = "test-support"))]
        if let Some(fence) = fence {
            fence.wait_before_commit();
        }
        Ok(LearningAdmission::Admitted)
    })
}

/// Why `claim_in` refused, so a caller can tell a repeat from an exhausted quota.
fn refusal(
    tx: &rusqlite::Transaction<'_>,
    job: &NewLearningJob,
    day: i64,
) -> Result<LearningAdmission, StorageError> {
    let count: u32 = tx.query_row(
        "SELECT count(*) FROM learning_claims WHERE utc_day=?1",
        [day],
        |row| row.get(0),
    )?;
    let known: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM learning_claims WHERE task_id=?1)",
        [&job.task_id],
        |row| row.get(0),
    )?;
    let root_seen = job.roots.iter().any(|root| {
        tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM learning_claim_roots r JOIN learning_claims c USING(task_id)
             WHERE r.run_id=?1 AND (?2=0 OR c.is_goal=0))",
            params![root, job.goal || job.boundary],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(true)
    });
    Ok(if known || root_seen || count < job.daily_limit {
        LearningAdmission::Duplicate
    } else {
        LearningAdmission::QuotaExhausted
    })
}

pub(crate) fn digest(prompt: &str, evidence_json: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update((prompt.len() as u64).to_le_bytes());
    hasher.update(prompt.as_bytes());
    hasher.update(evidence_json.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn corrupt(message: String) -> StorageError {
    StorageError::Serialization(message)
}

pub(crate) const JOB_COLUMNS: &str = "task_id, state, is_goal, project, source_run_id, origin_kind,
    origin_instance, origin_pid, origin_start_ticks, origin_boot_id, origin_pid_ns,
    config_identity, revision, admitted_at_ns, started_at_ns, finished_at_ns, reason,
    attempt, max_attempts, generation, suspension_id, publication, extraction_run, review_run";

pub(crate) fn job_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<LearningJob, StorageError>> {
    let kind: String = row.get(5)?;
    let state: String = row.get(1)?;
    let pid: i64 = row.get(7)?;
    let ticks: Option<i64> = row.get(8)?;
    let job = (|| {
        Ok(LearningJob {
            task_id: row.get(0)?,
            state: LearningJobState::parse(&state)?,
            goal: row.get(2)?,
            project: row.get(3)?,
            source_run_id: row.get(4)?,
            origin: LearningOrigin {
                kind: LearningOriginKind::parse(&kind)?,
                instance: row.get(6)?,
                pid: u32::try_from(pid).map_err(|_| StorageError::OutOfRange("pid"))?,
                start_ticks: ticks
                    .map(u64::try_from)
                    .transpose()
                    .map_err(|_| StorageError::OutOfRange("start ticks"))?,
                boot_id: row.get(9)?,
                pid_ns: row.get(10)?,
                config_identity: row.get(11)?,
            },
            revision: row.get(12)?,
            admitted_at_ns: row.get(13)?,
            started_at_ns: row.get(14)?,
            finished_at_ns: row.get(15)?,
            reason: row.get(16)?,
            attempt: row.get(17)?,
            max_attempts: row.get(18)?,
            generation: row.get(19)?,
            suspension_id: row.get(20)?,
            publication: row.get(21)?,
            extraction_run: row.get(22)?,
            review_run: row.get(23)?,
        })
    })();
    Ok(job)
}

impl Database {
    pub fn learning_job(&self, task_id: &str) -> Result<Option<LearningJob>, StorageError> {
        self.conn
            .query_row(
                &format!("SELECT {JOB_COLUMNS} FROM learning_jobs WHERE task_id=?1"),
                [task_id],
                job_row,
            )
            .optional()?
            .transpose()
    }

    /// Jobs in any of `states`, oldest admission first.
    pub fn learning_jobs(
        &self,
        states: &[LearningJobState],
    ) -> Result<Vec<LearningJob>, StorageError> {
        self.read_learning_jobs(states, false)
    }

    /// Jobs in any of `states`, oldest admission first, for a listing: a row that cannot be
    /// decoded is left out and reported, so one bad record never hides the others.
    pub fn learning_jobs_listed(
        &self,
        states: &[LearningJobState],
    ) -> Result<Vec<LearningJob>, StorageError> {
        if states.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = vec!["?"; states.len()].join(",");
        let mut statement = self.conn.prepare(&format!(
            "SELECT {JOB_COLUMNS} FROM learning_jobs WHERE state IN ({placeholders})
             ORDER BY admitted_at_ns, task_id"
        ))?;
        let mut rows = statement.query(rusqlite::params_from_iter(
            states.iter().map(|s| s.as_str()),
        ))?;
        let mut jobs = Vec::new();
        while let Some(row) = rows.next()? {
            match job_row(row).map_err(StorageError::from).and_then(|job| job) {
                Ok(job) => jobs.push(job),
                Err(e) if e.is_data_decode_error() => {
                    tracing::warn!(
                        task_id = ?row.get::<_, String>(0).ok(),
                        "corrupt learning job left out of a listing"
                    );
                }
                Err(e) => return Err(e),
            }
        }
        Ok(jobs)
    }

    /// The `limit` newest jobs whose source is one of `sources`, newest first. A row that
    /// cannot be decoded is left out and reported through the diagnostic log, so one bad
    /// record never hides the others.
    pub fn learning_jobs_of_sources(
        &self,
        sources: &[String],
        limit: usize,
    ) -> Result<Vec<LearningJob>, StorageError> {
        if sources.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let placeholders = vec!["?"; sources.len()].join(",");
        let mut statement = self.conn.prepare(&format!(
            "SELECT {JOB_COLUMNS} FROM learning_jobs WHERE source_run_id IN ({placeholders})
             ORDER BY admitted_at_ns DESC, task_id DESC"
        ))?;
        let mut rows = statement.query(rusqlite::params_from_iter(sources.iter()))?;
        let mut jobs = Vec::new();
        while jobs.len() < limit {
            let Some(row) = rows.next()? else { break };
            match job_row(row).map_err(StorageError::from).and_then(|job| job) {
                Ok(job) => jobs.push(job),
                Err(e) if e.is_data_decode_error() => {
                    tracing::warn!(
                        task_id = ?row.get::<_, String>(0).ok(),
                        "corrupt learning job left out of a listing"
                    );
                }
                Err(e) => return Err(e),
            }
        }
        Ok(jobs)
    }

    /// The `limit` most recently admitted jobs in any state, newest first. A row that cannot
    /// be decoded is left out and reported, so one bad record never hides the others.
    pub fn learning_jobs_recent(&self, limit: usize) -> Result<Vec<LearningJob>, StorageError> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT {JOB_COLUMNS} FROM learning_jobs
             ORDER BY admitted_at_ns DESC, task_id DESC LIMIT ?1"
        ))?;
        let mut rows = statement.query([i64::try_from(limit).unwrap_or(i64::MAX)])?;
        let mut jobs = Vec::new();
        while let Some(row) = rows.next()? {
            match job_row(row).map_err(StorageError::from).and_then(|job| job) {
                Ok(job) => jobs.push(job),
                Err(e) if e.is_data_decode_error() => {
                    tracing::warn!(
                        task_id = ?row.get::<_, String>(0).ok(),
                        "corrupt learning job left out of a listing"
                    );
                }
                Err(e) => return Err(e),
            }
        }
        Ok(jobs)
    }

    /// Component-isolated scan for cold cleanup. Bad rows retain their original
    /// state/evidence and emit a diagnostic; database failures remain fatal.
    pub fn learning_jobs_isolated(
        &self,
        states: &[LearningJobState],
    ) -> Result<Vec<LearningJob>, StorageError> {
        self.read_learning_jobs(states, true)
    }

    fn read_learning_jobs(
        &self,
        states: &[LearningJobState],
        isolate: bool,
    ) -> Result<Vec<LearningJob>, StorageError> {
        if states.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = vec!["?"; states.len()].join(",");
        let mut statement = self.conn.prepare(&format!(
            "SELECT {JOB_COLUMNS} FROM learning_jobs WHERE state IN ({placeholders})
             ORDER BY admitted_at_ns, task_id"
        ))?;
        let mut rows = statement.query(rusqlite::params_from_iter(
            states.iter().map(|s| s.as_str()),
        ))?;
        let mut jobs = Vec::new();
        // Advancing SQLite is a database operation, separate from decoding one
        // row. Never turn an I/O failure partway through a scan into partial success.
        while let Some(row) = rows.next()? {
            match job_row(row).map_err(StorageError::from).and_then(|job| job) {
                Ok(job) => jobs.push(job),
                Err(e) if isolate && e.is_data_decode_error() => {
                    // No payload or raw decode error: it can contain stored data.
                    tracing::warn!(
                        task_id = ?row.get::<_, String>(0).ok(),
                        "corrupt learning job isolated"
                    );
                }
                Err(e) => return Err(e),
            }
        }
        Ok(jobs)
    }

    /// The evidence of a live job; `None` once the job ended. A digest mismatch is an error.
    pub fn learning_job_evidence(
        &self,
        task_id: &str,
    ) -> Result<Option<LearningJobEvidence>, StorageError> {
        let row: Option<(String, String, String)> = self
            .conn
            .query_row(
                "SELECT prompt, evidence_json, sha256 FROM learning_job_evidence WHERE task_id=?1",
                [task_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((prompt, evidence_json, stored)) = row else {
            return Ok(None);
        };
        if digest(&prompt, &evidence_json) != stored {
            return Err(corrupt(format!(
                "learning evidence of {task_id} does not match its digest"
            )));
        }
        Ok(Some(LearningJobEvidence {
            prompt,
            evidence_json,
        }))
    }
}

#[cfg(test)]
mod tests;
