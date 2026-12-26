//! The durable record of a summary boundary that has begun to replace a run's session (ADR
//! 0048 b2, S2-F1): written before anything is stopped, removed only once what it protects is
//! settled.
//!
//! It exists for what happens between the old session's kill and the host's commit. A session
//! that was killed can be resumed only from a completed copy; one that was killed with a tool
//! call waiting has none, and the run can go on only through the boundary it was killed for.
//! The record therefore names that boundary (its checkpoint, the host messages it replaces and
//! the digests of both sides), says whether the old copy could resume, and holds the identity
//! of the old process tree: the core that reads it again after a restart has lost its pin on
//! the namespace init (a pin lives in the process), so a new launch for the run goes on only
//! if every recorded process is observed not to run.
//!
//! An unreadable record refuses its run alone, with a diagnostic; it never stops another run.

use std::io::Write as _;

use serde::{Deserialize, Serialize};
use sha2::Digest as _;

use crate::sdk_boundary::RedoEvidence;

use super::{
    convert,
    finished::AcceptedInput,
    session::{ProcId, ProcSource},
    store::{self, Binding, RunDir},
};

const INTENT_FORMAT: u32 = 2;
pub(super) const INTENT_FILE: &str = "intent.json";

/// A process of the host: PID and start time, so that a reused PID is another process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Proc {
    pub pid: u32,
    pub start: u64,
}

impl From<ProcId> for Proc {
    fn from(id: ProcId) -> Self {
        Self {
            pid: id.pid,
            start: id.start,
        }
    }
}

impl From<Proc> for ProcId {
    fn from(proc: Proc) -> Self {
        Self {
            pid: proc.pid,
            start: proc.start,
        }
    }
}

/// The old session's processes, as recorded before the kill (and refreshed if the kill could
/// not be confirmed).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct TreeRecord {
    pub root: Option<Proc>,
    /// The init of the bridge's PID namespace: when it is gone, so is everything in the namespace.
    pub init: Option<Proc>,
    pub members: Vec<Proc>,
}

impl TreeRecord {
    pub(super) fn of(taken: Option<(ProcId, Option<ProcId>, Vec<ProcId>)>) -> Self {
        taken.map_or_else(Self::default, |(root, init, members)| Self {
            root: Some(root.into()),
            init: init.map(Into::into),
            members: members.into_iter().map(Into::into).collect(),
        })
    }

    fn all(&self) -> Vec<Proc> {
        let mut all: Vec<Proc> = self.root.into_iter().chain(self.init).collect();
        for member in &self.members {
            if !all.contains(member) {
                all.push(*member);
            }
        }
        all
    }
}

/// What makes two boundaries the same: the checkpoint, the host messages it replaced and the
/// projection the new session starts from, each by digest. Input confirmed after the cut stays
/// outside it: it follows both sides as a tail, and reaches the new session once, in its
/// first request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct IntentKey {
    pub checkpoint: String,
    /// The number of host messages before the checkpoint, and their digest.
    pub cut: usize,
    pub before_digest: String,
    /// The number of messages the new session starts from, and their digest.
    pub after_len: usize,
    pub after_digest: String,
}

fn digest_of(messages: &[&crate::Message]) -> String {
    let contents: Vec<String> = messages
        .iter()
        .map(|message| convert::content_digest(message))
        .collect();
    store::fingerprint(&contents)
}

impl IntentKey {
    pub(super) fn of(
        checkpoint: &str,
        before: &[&crate::Message],
        after: &[&crate::Message],
    ) -> Self {
        Self {
            checkpoint: checkpoint.to_owned(),
            cut: before.len(),
            before_digest: digest_of(before),
            after_len: after.len(),
            after_digest: digest_of(after),
        }
    }

    /// Whether the conversations now are this boundary's, possibly followed by input confirmed
    /// since: the same checkpoint over the same cut, and the same projection from it.
    pub(super) fn covers(
        &self,
        checkpoint: &str,
        before: &[&crate::Message],
        after: &[&crate::Message],
    ) -> bool {
        !self.checkpoint.is_empty()
            && self.cut > 0
            && self.checkpoint == checkpoint
            && before.len() >= self.cut
            && digest_of(&before[..self.cut]) == self.before_digest
            && self.covers_projection(after)
    }

    /// Whether `after` starts with the projection this boundary's new session starts from. It
    /// is the check for a request that holds no `before` (the checkpoint's commit already
    /// replaced it): the projection's first message is the checkpoint itself.
    pub(super) fn covers_projection(&self, after: &[&crate::Message]) -> bool {
        self.after_len > 0
            && after.len() >= self.after_len
            && digest_of(&after[..self.after_len]) == self.after_digest
    }
}

/// A session that took the run over at a summary boundary and holds no history: it has not been
/// sent the boundary's first request (B), or B's send was started and its outcome is not known.
/// It is kept in the run's session record, in the same write that names the session, so that
/// the record that says which session holds the run also says what that session was promised.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Awaiting {
    /// The boundary's identity: the checkpoint and the projection the session starts from.
    pub key: IntentKey,
    /// The session's own processes as they were when it took the run over: a core that reads
    /// the record again after a restart has lost its pin on the namespace init, so a new
    /// session is started only if every recorded process is observed not to run.
    pub tree: TreeRecord,
    /// B's send was started: the record was made durable before the first byte was written.
    /// What was written and not answered has an unknown outcome; it is never sent again.
    pub sent: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Intent {
    format: u32,
    pub run_id: String,
    pub boundary_id: String,
    pub key: IntentKey,
    /// The session that was replaced, and the calls it still waited on.
    pub old_session: Option<String>,
    pub old_pending: Vec<String>,
    /// The old session's copy is a completed one: a resume of it under the same ID is possible
    /// (no call waited, and an SDK position was confirmed).
    pub resumable: bool,
    pub tree: TreeRecord,
    /// The boundary's checkpoint is committed and its session took the run over, but that
    /// session never received its first request (B), or was refused it for certain: the session
    /// `old_session` names held no history and is reclaimed. The boundary is the same one (its
    /// ID, checkpoint and projection), and the next request of the run completes it on a session
    /// started for the target that request has.
    pub unsent: bool,
    /// Set only for the continuation of a run that had finished (see [`FinishedMark`]). A record
    /// of any other boundary carries none, and an older build that reads one ignores the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<FinishedMark>,
}

/// How far the continuation of a finished run has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum FinishedStage {
    /// The host accepted a user's input for the run and has not yet started the boundary: the
    /// record names no checkpoint.
    Pending,
    /// The boundary was started: its candidate session is staged and the host may commit its
    /// checkpoint. Nothing proves whether it did until a session takes the run over.
    Staged,
}

/// The durable mark of a finished run's continuation. It stands from the moment the input is
/// accepted until the new session has taken the run over, and keeps every other path from
/// starting a session of the run or summarizing it again meanwhile. It holds no text of the input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct FinishedMark {
    pub stage: FinishedStage,
    pub input: AcceptedInput,
    /// The number of the stop refusal this continuation was last refused with, if it was.
    pub refusal: Option<u64>,
    /// The host could not prove the run's last request was settled.
    pub unknown: bool,
    /// The last point (number of messages, System excluded) the host proved a turn complete.
    pub completed: Option<usize>,
    /// The boundary this one redoes: a staged mark that carries it is never redone again. Only
    /// a staged mark carries it. A build that does not know the field reads the mark as any
    /// staged one, and no build rewrites a staged mark, so the field is not lost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redo_of: Option<String>,
}

impl Intent {
    pub(super) fn new(
        run_id: &str,
        boundary_id: &str,
        key: IntentKey,
        old: Option<(&str, &[String], bool)>,
        tree: TreeRecord,
        unsent: bool,
    ) -> Self {
        Self {
            format: INTENT_FORMAT,
            run_id: run_id.to_owned(),
            boundary_id: boundary_id.to_owned(),
            unsent,
            key,
            old_session: old.map(|(session, _, _)| session.to_owned()),
            old_pending: old
                .map(|(_, pending, _)| pending.to_vec())
                .unwrap_or_default(),
            resumable: old.is_some_and(|(_, _, resumable)| resumable),
            tree,
            finished: None,
        }
    }

    /// The record of an accepted input of a finished run: no checkpoint, no old session and no
    /// tree, because the run holds no session.
    pub(super) fn finished_pending(run_id: &str, mark: FinishedMark) -> Self {
        Self {
            format: INTENT_FORMAT,
            run_id: run_id.to_owned(),
            boundary_id: String::new(),
            key: IntentKey {
                checkpoint: String::new(),
                cut: 0,
                before_digest: String::new(),
                after_len: 0,
                after_digest: String::new(),
            },
            old_session: None,
            old_pending: Vec::new(),
            resumable: false,
            tree: TreeRecord::of(None),
            unsent: false,
            finished: Some(mark),
        }
    }

    /// This pending mark, refused by the stop judgement with the number `refusal`.
    pub(super) fn with_refusal(&self, refusal: Option<u64>) -> Self {
        let mut refused = self.clone();
        if let Some(mark) = refused.finished.as_mut() {
            mark.refusal = refusal;
        }
        refused
    }

    /// This record of a pending mark, started as the boundary `boundary_id` over `key`.
    pub(super) fn finished_staged(&self, boundary_id: &str, key: IntentKey) -> Option<Self> {
        let mut mark = self.finished.clone()?;
        mark.stage = FinishedStage::Staged;
        let mut staged = Self::finished_pending(&self.run_id, mark);
        staged.boundary_id = boundary_id.to_owned();
        staged.key = key;
        Some(staged)
    }

    /// This staged mark, started again as the boundary `boundary_id` over `key`. `None` for a
    /// mark that is not staged or that is itself a redo: a continuation is redone once.
    pub(super) fn redo_staged(&self, boundary_id: &str, key: IntentKey) -> Option<Self> {
        let mut mark = self.finished.clone()?;
        if mark.stage != FinishedStage::Staged || mark.redo_of.is_some() {
            return None;
        }
        mark.redo_of = Some(self.boundary_id.clone());
        let mut staged = Self::finished_pending(&self.run_id, mark);
        staged.boundary_id = boundary_id.to_owned();
        staged.key = key;
        Some(staged)
    }
}

/// The error an I/O or a parse failure was, kept as the source of the refusal. Two causes are equal
/// when they say the same, which is all a comparison of refusals needs.
#[derive(Debug, Clone)]
pub(super) struct Cause(std::sync::Arc<dyn std::error::Error + Send + Sync>);

impl Cause {
    fn new(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(error))
    }
}

impl std::fmt::Display for Cause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for Cause {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

impl PartialEq for Cause {
    fn eq(&self, other: &Self) -> bool {
        format!("{}", self.0) == format!("{}", other.0)
    }
}

impl Eq for Cause {}

/// Why a run cannot go on with a new launch while its boundary is unsettled. Each case is its
/// own variant: what the host does next never depends on the wording.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(super) enum IntentRefusal {
    #[error("the boundary record {path} cannot be read: {source}")]
    Unreadable { path: String, source: Cause },
    #[error("the boundary record {path} cannot be parsed: {source}")]
    Unparsable { path: String, source: Cause },
    #[error(
        "the boundary record {path} is of another format ({found}, this build reads {expected})"
    )]
    OtherFormat {
        path: String,
        found: u32,
        expected: u32,
    },
    #[error("the boundary record could not be saved: {0}")]
    NotSaved(#[source] Cause),
    #[error("the run's session record could not be removed: {0}")]
    NotRemoved(#[source] Cause),
    #[error("the run's session record could not be read: {0}")]
    BindingUnreadable(#[source] Cause),
    #[error(
        "the boundary record {path} names no {what}, so it cannot be told which boundary it is"
    )]
    Incomplete { path: String, what: &'static str },
    #[error(
        "nothing is recorded that proves the old session's processes ended (the bridge's own process or its namespace init is missing), so no new session is started"
    )]
    TreeUnrecorded,
    #[error("{} process(es) of the old session still run ({}), so no new session is started", .0.len(), listed(.0))]
    TreeStillRunning(Vec<Proc>),
    #[error("the old session's processes cannot be observed ({0}), so no new session is started")]
    TreeUnobservable(String),
    #[error(
        "the session of boundary {boundary_id} (checkpoint {checkpoint}) was stopped while it waited on tool calls, and its boundary is not complete: the run goes on only by completing that boundary"
    )]
    Held {
        boundary_id: String,
        checkpoint: String,
    },
    #[error("the boundary asked for is not the unfinished one (checkpoint {held}): {detail}")]
    Mismatch { held: String, detail: String },
    #[error(
        "the first request of boundary {boundary_id} (checkpoint {checkpoint}) had started when the core stopped, and nothing proves whether the model received it: it is not sent again"
    )]
    FirstRequestUnknown {
        boundary_id: String,
        checkpoint: String,
    },
    #[error("{}", finished_unsettled(*.stage, *.redone, .boundary_id, .checkpoint))]
    FinishedUnsettled {
        stage: FinishedStage,
        /// The mark is of a continuation that was already started again once.
        redone: bool,
        boundary_id: String,
        checkpoint: String,
    },
}

/// What a run that holds the mark of a finished run's continuation is told: a started boundary
/// whose outcome nothing proves, or an accepted input that never reached its session.
fn finished_unsettled(
    stage: FinishedStage,
    redone: bool,
    boundary_id: &str,
    checkpoint: &str,
) -> String {
    match stage {
        FinishedStage::Staged if redone => format!(
            "the continuation boundary {boundary_id} (checkpoint {checkpoint}) of this finished run was already started again once by Continue, and its new Claude Agent SDK session never took the run over either; the run is not started afresh or summarized again, and nothing was sent. Start a new run or thread (its history stays readable)"
        ),
        FinishedStage::Staged => format!(
            "the continuation boundary {boundary_id} (checkpoint {checkpoint}) of this finished run was started, but its new Claude Agent SDK session never took the run over, and evorch cannot tell whether the host committed it. Nothing was done now: no session or summary was started and nothing was sent to the model. Press Continue with an empty composer on the root once more: that Continue redoes this continuation once from the host's own record, after confirming that the old processes are gone (its input is marked as a possible duplicate). A message is not accepted until then"
        ),
        FinishedStage::Pending => "a continuation of this finished run was accepted but has not reached its new Claude Agent SDK session (the core stopped or the continuation failed), so no SDK session of this run is started any other way and nothing was sent. Send a message to the thread's root conversation to continue it (it is checked again), or start a new run or thread".to_owned(),
    }
}

fn listed(procs: &[Proc]) -> String {
    procs
        .iter()
        .map(|proc| format!("{}@{}", proc.pid, proc.start))
        .collect::<Vec<_>>()
        .join(", ")
}

impl RunDir {
    fn intent_path(&self) -> std::path::PathBuf {
        self.0.join(INTENT_FILE)
    }

    /// Reads the record. `Ok(None)` is "no record"; one that cannot be read or parsed refuses
    /// this run alone. The mark of a finished run's continuation refuses every reader of this
    /// kind, before any other check: only the few that [`Self::read_intent_raw`] is made for
    /// look at it.
    pub(super) fn read_intent(&self) -> Result<Option<Intent>, IntentRefusal> {
        let Some((intent, _)) = self.parse_intent()? else {
            return Ok(None);
        };
        if intent.finished.is_some() {
            return Err(finished_refusal(&intent));
        }
        self.checked_intent(intent)
    }

    /// [`Self::read_intent`] for the readers that decide what to do with the mark of a finished
    /// run's continuation (`settle`, `stopped`, `pending_unsent` and the finished-run module). A
    /// record with no mark is checked exactly as before. A mark is accepted only in the shape it
    /// is written in: a pending one names no checkpoint, boundary, session or process, and a
    /// staged one names a boundary and a checkpoint and no session or process.
    pub(super) fn read_intent_raw(&self) -> Result<Option<Intent>, IntentRefusal> {
        let Some((intent, shown)) = self.parse_intent()? else {
            return Ok(None);
        };
        self.shaped_intent(intent, shown)
    }

    /// [`Self::read_intent_raw`] and the digest of the very bytes it was read from: what a
    /// redo of a started continuation is verified against, and checked again against.
    pub(super) fn read_intent_evidence(
        &self,
    ) -> Result<Option<(Intent, RedoEvidence)>, IntentRefusal> {
        let Some((bytes, shown)) = self.intent_bytes()? else {
            return Ok(None);
        };
        let evidence = RedoEvidence(sha2::Sha256::digest(&bytes).into());
        let intent = parse_bytes(&bytes, &shown)?;
        Ok(self
            .shaped_intent(intent, shown)?
            .map(|intent| (intent, evidence)))
    }

    fn shaped_intent(
        &self,
        intent: Intent,
        shown: String,
    ) -> Result<Option<Intent>, IntentRefusal> {
        let Some(mark) = &intent.finished else {
            return self.checked_intent(intent);
        };
        let key = &intent.key;
        let no_session = intent.old_session.is_none()
            && intent.old_pending.is_empty()
            && !intent.resumable
            && !intent.unsent
            && intent.tree == TreeRecord::default();
        let shaped = match mark.stage {
            FinishedStage::Pending => {
                no_session
                    && mark.redo_of.is_none()
                    && intent.boundary_id.is_empty()
                    && key.checkpoint.is_empty()
                    && key.cut == 0
                    && key.before_digest.is_empty()
                    && key.after_len == 0
                    && key.after_digest.is_empty()
            }
            FinishedStage::Staged => {
                no_session
                    && !intent.boundary_id.is_empty()
                    && !key.checkpoint.is_empty()
                    && key.cut > 0
                    && key.after_len > 0
            }
        };
        if !shaped {
            return Err(IntentRefusal::Incomplete {
                path: shown,
                what: "well-formed mark of a finished run's continuation",
            });
        }
        Ok(Some(intent))
    }

    /// The record as stored: its format is read first, and nothing else is checked.
    pub(super) fn parse_intent(&self) -> Result<Option<(Intent, String)>, IntentRefusal> {
        let Some((bytes, shown)) = self.intent_bytes()? else {
            return Ok(None);
        };
        let intent = parse_bytes(&bytes, &shown)?;
        Ok(Some((intent, shown)))
    }

    /// The stored bytes of the record and the path they are shown under.
    fn intent_bytes(&self) -> Result<Option<(Vec<u8>, String)>, IntentRefusal> {
        let path = self.intent_path();
        let shown = path.display().to_string();
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some((bytes, shown))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(IntentRefusal::Unreadable {
                path: shown,
                source: Cause::new(error),
            }),
        }
    }

    fn checked_intent(&self, intent: Intent) -> Result<Option<Intent>, IntentRefusal> {
        // A key over nothing would match any conversation (the digest of an empty list is
        // one value like any other): such a record is not the record of a boundary.
        let shown = self.intent_path().display().to_string();
        let empty = |what| IntentRefusal::Incomplete {
            path: shown.clone(),
            what,
        };
        if intent.key.checkpoint.is_empty() {
            return Err(empty("checkpoint"));
        }
        if intent.key.cut == 0 {
            return Err(empty("cut (the host messages it replaces)"));
        }
        if intent.key.after_len == 0 {
            return Err(empty(
                "projection (the messages the new session starts from)",
            ));
        }
        Ok(Some(intent))
    }

    /// Replaces the record atomically and durably: a reader sees the old one or the new one, and
    /// a kill that follows this write finds it on disk.
    pub(super) fn write_intent(&self, intent: &Intent) -> Result<(), IntentRefusal> {
        let write = || -> std::io::Result<()> {
            std::fs::create_dir_all(&self.0)?;
            let tmp = self.0.join(format!("{INTENT_FILE}.tmp"));
            let bytes = serde_json::to_vec_pretty(intent).map_err(std::io::Error::other)?;
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&tmp, self.intent_path())?;
            std::fs::File::open(&self.0)?.sync_all()
        };
        write().map_err(|error| IntentRefusal::NotSaved(Cause::new(error)))
    }

    pub(super) fn clear_intent(&self) -> std::io::Result<()> {
        match std::fs::remove_file(self.intent_path()) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

fn parse_bytes(bytes: &[u8], shown: &str) -> Result<Intent, IntentRefusal> {
    let unparsable = |error: serde_json::Error| IntentRefusal::Unparsable {
        path: shown.to_owned(),
        source: Cause::new(error),
    };
    // The format is read before anything else: a record of another format is told apart from a
    // broken one even when its fields differ from this format's.
    let raw: serde_json::Value = serde_json::from_slice(bytes).map_err(unparsable)?;
    let found = raw
        .get("format")
        .and_then(serde_json::Value::as_u64)
        .and_then(|format| u32::try_from(format).ok());
    if let Some(found) = found.filter(|found| *found != INTENT_FORMAT) {
        return Err(IntentRefusal::OtherFormat {
            path: shown.to_owned(),
            found,
            expected: INTENT_FORMAT,
        });
    }
    serde_json::from_value(raw).map_err(unparsable)
}

/// What one look at a recorded process finds. Three outcomes, never two: it runs, it does not
/// run (gone, a zombie, or its PID is another process now), or it cannot be observed.
#[derive(Debug, PartialEq, Eq)]
enum Seen {
    Running,
    NotRunning,
    Unobservable(String),
}

fn look(source: &dyn ProcSource, proc: Proc) -> Seen {
    match source.stat_recorded(proc.pid) {
        Ok(None) => Seen::NotRunning,
        Ok(Some(stat)) if stat.start != proc.start || stat.is_gone() => Seen::NotRunning,
        Ok(Some(_)) => Seen::Running,
        Err(error) => Seen::Unobservable(error),
    }
}

/// Judges the launcher's process group from `group` (the kernel in production). Only macOS
/// calls it; the tests run it everywhere.
#[cfg(any(target_os = "macos", test))]
fn confirm_group_gone(group: &dyn sandbox::group::Source, root: Proc) -> Result<(), IntentRefusal> {
    match sandbox::group::judge(
        group,
        sandbox::group::GroupRecord {
            leader: root.pid,
            leader_start: root.start,
        },
    ) {
        sandbox::group::Recorded::Gone => Ok(()),
        sandbox::group::Recorded::LeaderRunning => Err(IntentRefusal::TreeStillRunning(vec![root])),
        sandbox::group::Recorded::Unconfirmed(why) => Err(IntentRefusal::TreeUnobservable(why)),
    }
}

/// Whether every process the record names has ended, from `/proc` alone. A table that cannot be
/// listed, or that does not list this very process, proves nothing and is never read as
/// "everything is gone".
///
/// # Errors
/// The bridge's own process or the init was not recorded, a process runs, or the table cannot be
/// observed.
pub(super) fn confirm_gone(
    source: &dyn ProcSource,
    tree: &TreeRecord,
) -> Result<(), IntentRefusal> {
    let Some(root) = tree.root else {
        return Err(IntentRefusal::TreeUnrecorded);
    };
    // Linux: the end of the namespace's init ends every process of the tree. macOS has no PID
    // namespaces; the root is the launcher, which leads the launch's process group and exits
    // only once nothing else is in it (ADR 0053 D4), so its group is judged instead.
    #[cfg(target_os = "macos")]
    confirm_group_gone(source.group_source(), root)?;
    #[cfg(not(target_os = "macos"))]
    if tree.init.is_none() {
        let _ = root;
        return Err(IntentRefusal::TreeUnrecorded);
    }
    let listing = source.pids().map_err(IntentRefusal::TreeUnobservable)?;
    if !listing.contains(&std::process::id()) {
        return Err(IntentRefusal::TreeUnobservable(
            "the process table does not list this process".to_owned(),
        ));
    }
    let mut running = Vec::new();
    let mut unobservable = Vec::new();
    for proc in tree.all() {
        match look(source, proc) {
            Seen::NotRunning => {}
            Seen::Running => running.push(proc),
            Seen::Unobservable(error) => unobservable.push(format!("{}: {error}", proc.pid)),
        }
    }
    if !running.is_empty() {
        return Err(IntentRefusal::TreeStillRunning(running));
    }
    if !unobservable.is_empty() {
        return Err(IntentRefusal::TreeUnobservable(unobservable.join("; ")));
    }
    Ok(())
}

/// What a launch is for, when it meets an unsettled boundary.
pub(super) enum Purpose<'a> {
    /// An ordinary request of the run, whose conversation is `after`: it resumes the run's own
    /// copy. Only a record of an unsent boundary (see [`Intent::unsent`]) lets it go on, and
    /// only if `after` still starts from the projection that boundary's session was started
    /// from; it then completes that boundary.
    Request { after: &'a [&'a crate::Message] },
    /// The completion of the boundary that was held: the conversations as they are now.
    Restage {
        checkpoint: &'a str,
        before: &'a [&'a crate::Message],
        after: &'a [&'a crate::Message],
    },
}

/// How the run's record stands before a launch.
#[derive(Debug)]
pub(super) enum Settled {
    /// No unsettled boundary: the launch is judged as before.
    Clear,
    /// A boundary that left the old copy resumable was dropped (its record removed): the
    /// run's own copy resumes under its own ID as if the boundary had not begun.
    Dropped,
    /// The boundary is held: the old session was stopped with calls waiting, and only this
    /// boundary completes the run.
    Held(Box<Intent>),
    /// The host committed this boundary's checkpoint (the conversation starts from the projection
    /// the record names) and the run's own session record is still the old session's: the new
    /// session never took the run over. The boundary is completed for this request, on a new
    /// session, without summarizing again.
    Committed(Box<Intent>),
}

/// Settles an unsettled boundary before the run is launched again, by a request or a restage.
/// Nothing is launched on a tree that is not proven gone, and an unreadable record refuses
/// the run.
///
/// # Errors
/// See [`IntentRefusal`].
pub(super) fn settle(
    run_dir: &RunDir,
    run_id: &str,
    binding: Option<&Binding>,
    source: &dyn ProcSource,
    purpose: &Purpose<'_>,
) -> Result<Settled, IntentRefusal> {
    let Some(intent) = run_dir.read_intent_raw()? else {
        return Ok(Settled::Clear);
    };
    // The mark of a finished run's continuation has no old session to see gone: the run goes on
    // only when its own session took the run over, and nothing else settles it.
    if intent.finished.is_some() {
        return if finished_took_over(binding, &intent, run_id) {
            // The binding names the boundary: it took the run over, and only the removal of its
            // mark was lost. A mark that cannot be removed now is left for the next look.
            if let Err(error) = run_dir.clear_intent() {
                tracing::warn!(%error, "the mark of a completed finished-run boundary could not be removed");
            }
            Ok(Settled::Clear)
        } else {
            Err(finished_refusal(&intent))
        };
    }
    // Whichever way the record is settled, the old tree is seen again first: a record is
    // removed, and the run launched, only on a tree observed not to run.
    confirm_gone(source, &intent.tree)?;
    // The run's binding already names this boundary: it took the run over, and only the
    // removal of its record was lost.
    if binding.is_some_and(|binding| took_over(binding, &intent)) {
        // The tree is proven gone and the binding is the boundary's: a record that cannot be
        // removed now is only left for the next look, which finds the same.
        if let Err(error) = run_dir.clear_intent() {
            tracing::warn!(%error, "the record of a completed boundary could not be removed");
        }
        return Ok(Settled::Clear);
    }
    if let Purpose::Request { after } = purpose
        && !intent.unsent
        && intent.key.covers_projection(after)
    {
        // The host replaced the history with this boundary's checkpoint, so the old session
        // cannot be resumed (it holds the history that was replaced); what is left is the
        // boundary's own completion, on a session that takes the run over now.
        if binding.is_some_and(|record| {
            intent.old_session.as_deref() == Some(record.session_id.as_str())
                && intent.old_pending == record.pending
        }) {
            return Ok(Settled::Committed(Box::new(intent)));
        }
    }
    if intent.resumable {
        run_dir
            .clear_intent()
            .map_err(|error| IntentRefusal::NotSaved(Cause::new(error)))?;
        return Ok(Settled::Dropped);
    }
    match purpose {
        Purpose::Request { after } => {
            if !intent.unsent {
                return Err(IntentRefusal::Held {
                    boundary_id: intent.boundary_id,
                    checkpoint: intent.key.checkpoint,
                });
            }
            let reclaimed = intent.key.checkpoint.clone();
            let mismatch = |detail: &str| IntentRefusal::Mismatch {
                held: reclaimed.clone(),
                detail: detail.to_owned(),
            };
            if !intent.key.covers_projection(after) {
                return Err(mismatch(
                    "the conversation no longer starts from the projection the boundary's session was started from",
                ));
            }
            let record = binding.ok_or_else(|| mismatch("the run's session record is gone"))?;
            if intent.old_session.as_deref() != Some(record.session_id.as_str())
                || !record.pending.is_empty()
            {
                return Err(mismatch(
                    "the run's session record is not the one the boundary reclaimed",
                ));
            }
            Ok(Settled::Held(Box::new(intent)))
        }
        Purpose::Restage {
            checkpoint,
            before,
            after,
        } => {
            let held = intent.key.checkpoint.clone();
            let mismatch = |detail: &str| IntentRefusal::Mismatch {
                held: held.clone(),
                detail: detail.to_owned(),
            };
            if intent.unsent {
                return Err(mismatch(
                    "the boundary's session was reclaimed unsent: it is completed by the run's next request, not staged again",
                ));
            }
            if !intent.key.covers(checkpoint, before, after) {
                return Err(mismatch(
                    "the checkpoint, the cut or the projection differ from the ones recorded",
                ));
            }
            let record = binding.ok_or_else(|| mismatch("the run's session record is gone"))?;
            if intent.old_session.as_deref() != Some(record.session_id.as_str())
                || intent.old_pending != record.pending
            {
                return Err(mismatch(
                    "the run's session record is not the one the boundary stopped",
                ));
            }
            Ok(Settled::Held(Box::new(intent)))
        }
    }
}

/// The pending mark of the finished run `run_id` that a stage of its continuation completes. A
/// staged mark, another run's mark, another boundary's record or no record at all is a refusal.
///
/// # Errors
/// See [`IntentRefusal`].
pub(super) fn owned_pending(run_dir: &RunDir, run_id: &str) -> Result<Intent, IntentRefusal> {
    let mismatch = |detail: &str| IntentRefusal::Mismatch {
        held: String::new(),
        detail: detail.to_owned(),
    };
    let intent = run_dir
        .read_intent_raw()?
        .ok_or_else(|| mismatch("the finished run holds no accepted input to continue"))?;
    match &intent.finished {
        Some(mark) if mark.stage == FinishedStage::Staged => Err(finished_refusal(&intent)),
        Some(_) if intent.run_id == run_id => Ok(intent),
        Some(_) => Err(mismatch(
            "the record is the pending continuation of another run",
        )),
        None => Err(mismatch(
            "the run holds a boundary record that is not a pending continuation of a finished run",
        )),
    }
}

/// The started continuation of the finished run `run_id` that its one redo goes on over: the
/// very record (`evidence`) the host verified its history against, staged, of this run, and not
/// itself a redo.
///
/// # Errors
/// See [`IntentRefusal`].
pub(super) fn owned_staged(
    run_dir: &RunDir,
    run_id: &str,
    evidence: RedoEvidence,
) -> Result<Intent, IntentRefusal> {
    let mismatch = |detail: &str| IntentRefusal::Mismatch {
        held: String::new(),
        detail: detail.to_owned(),
    };
    let (intent, read) = run_dir
        .read_intent_evidence()?
        .ok_or_else(|| mismatch("the finished run holds no started continuation to redo"))?;
    let Some(mark) = &intent.finished else {
        return Err(mismatch(
            "the run holds a boundary record that is not a continuation of a finished run",
        ));
    };
    if mark.stage != FinishedStage::Staged || intent.run_id != run_id {
        return Err(mismatch(
            "the record is not the started continuation of this run",
        ));
    }
    if mark.redo_of.is_some() {
        return Err(finished_refusal(&intent));
    }
    if read != evidence {
        return Err(mismatch(
            "the record changed since the history was verified against it",
        ));
    }
    Ok(intent)
}

/// Whether the host's history is the one the started boundary of `intent` was made over. `v0`
/// is the visible conversation (System excluded) the boundary was started from; `v1` is what its
/// committed checkpoint (`checkpoint`) made of it, absent if it was not committed. Unlike
/// [`IntentKey::covers`], nothing may follow either: a redo summarizes exactly that history.
pub(super) fn verify_redo(
    intent: &Intent,
    checkpoint: &str,
    v0: &[&crate::Message],
    v1: Option<&[&crate::Message]>,
) -> bool {
    let key = &intent.key;
    let is = |messages: &[&crate::Message], len: usize, digest: &str| {
        messages.len() == len && digest_of(messages) == digest
    };
    if !is(v0, key.cut, &key.before_digest) {
        return false;
    }
    match v1 {
        Some(v1) => key.checkpoint == checkpoint && is(v1, key.after_len, &key.after_digest),
        // A history that already is the boundary's projection holds the checkpoint.
        None => !is(v0, key.after_len, &key.after_digest),
    }
}

/// A candidate that is no boundary's goes on only over no mark of a finished run's continuation,
/// in either stage. A record that cannot be read or parsed is a refusal too.
///
/// # Errors
/// See [`IntentRefusal`].
pub(super) fn refuse_finished(run_dir: &RunDir) -> Result<(), IntentRefusal> {
    match run_dir.parse_intent()? {
        Some((intent, _)) if intent.finished.is_some() => Err(finished_refusal(&intent)),
        _ => Ok(()),
    }
}

/// What the mark of a finished run's continuation refuses with.
pub(super) fn finished_refusal(intent: &Intent) -> IntentRefusal {
    IntentRefusal::FinishedUnsettled {
        stage: intent
            .finished
            .as_ref()
            .map_or(FinishedStage::Staged, |mark| mark.stage),
        redone: intent
            .finished
            .as_ref()
            .is_some_and(|mark| mark.redo_of.is_some()),
        boundary_id: intent.boundary_id.clone(),
        checkpoint: intent.key.checkpoint.clone(),
    }
}

/// Whether the session record is the one of the session that took the run over at the staged
/// boundary the mark is of: the run `run_id` named by the request, the mark and the record all
/// agree, the record names that boundary and its checkpoint, and the session awaits the first
/// request of exactly that boundary. Only a staged mark can be taken over.
pub(super) fn finished_took_over(binding: Option<&Binding>, intent: &Intent, run_id: &str) -> bool {
    let (Some(binding), Some(mark)) = (binding, intent.finished.as_ref()) else {
        return false;
    };
    mark.stage == FinishedStage::Staged
        && intent.run_id == run_id
        && binding.run_id == run_id
        && binding.transition.as_ref().is_some_and(|transition| {
            transition.boundary_id == intent.boundary_id
                && transition.checkpoint.as_deref() == Some(intent.key.checkpoint.as_str())
        })
        && binding
            .awaiting
            .as_ref()
            .is_some_and(|awaiting| awaiting.key == intent.key)
}

/// The mark of the finished run `run_id`, read for a decision that changes nothing: `Ok(true)`
/// when the run's session took the run over from the marked boundary (the mark is then stale),
/// and a refusal when it stands.
fn finished_standing(
    run_dir: &RunDir,
    run_id: &str,
    intent: &Intent,
) -> Result<bool, IntentRefusal> {
    let binding = run_dir.read().map_err(|error| {
        IntentRefusal::BindingUnreadable(Cause::new(std::io::Error::other(error.to_string())))
    })?;
    if finished_took_over(binding.as_ref(), intent, run_id) {
        return Ok(true);
    }
    Err(finished_refusal(intent))
}

/// Whether the run's binding is of a session that took the run over from the boundary the record
/// is of: it names the same boundary, and its session is not the one the record reclaimed. An
/// unsent boundary's own binding names the same boundary until a new session takes over, so it is
/// told apart by the session.
fn took_over(binding: &Binding, intent: &Intent) -> bool {
    binding
        .transition
        .as_ref()
        .is_some_and(|transition| transition.boundary_id == intent.boundary_id)
        && intent.old_session.as_deref() != Some(binding.session_id.as_str())
}

/// The run's session record, read for a decision about a record of an unsent boundary: what
/// cannot be read, is gone or is another run's is a refusal.
fn binding_of_unsent(run_dir: &RunDir, intent: &Intent) -> Result<Binding, IntentRefusal> {
    let mismatch = |detail: &str| IntentRefusal::Mismatch {
        held: intent.key.checkpoint.clone(),
        detail: detail.to_owned(),
    };
    let binding = run_dir
        .read()
        .map_err(|error| {
            IntentRefusal::BindingUnreadable(Cause::new(std::io::Error::other(error.to_string())))
        })?
        .ok_or_else(|| mismatch("the run's session record is gone"))?;
    if binding.run_id != intent.run_id {
        return Err(mismatch("the session record belongs to another run"));
    }
    let same_boundary = binding.transition.as_ref().is_some_and(|transition| {
        transition.boundary_id == intent.boundary_id
            && transition.checkpoint.as_deref() == Some(intent.key.checkpoint.as_str())
    });
    if !same_boundary {
        return Err(mismatch(
            "the session record names another boundary than the one reclaimed",
        ));
    }
    Ok(binding)
}

/// The record of the boundary the run holds that was not sent its first request, if the run's
/// session record is still the one that boundary reclaimed. A record of a boundary another
/// session already took over is stale, and is none. Nothing is changed.
///
/// # Errors
/// See [`IntentRefusal`].
pub(super) fn pending_unsent(
    run_dir: &RunDir,
    run_id: &str,
) -> Result<Option<Intent>, IntentRefusal> {
    let intent = run_dir.read_intent_raw()?;
    if let Some(finished) = intent.as_ref().filter(|intent| intent.finished.is_some()) {
        // Only looked at: a mark is removed by the request or stage that holds the run's slot.
        return finished_standing(run_dir, run_id, finished).map(|_| None);
    }
    let Some(intent) = intent.filter(|intent| intent.unsent) else {
        return Ok(None);
    };
    let binding = binding_of_unsent(run_dir, &intent)?;
    Ok((!took_over(&binding, &intent)).then_some(intent))
}

/// A boundary that stopped the run's session and has not been completed: no new session took the
/// run over. The host decides from its own checkpoints whether it committed the boundary (the
/// record is then settled by the run's next request, see [`Settled::Committed`]) or not (the
/// boundary is completed by staging it again, see [`Settled::Held`]).
#[derive(Debug)]
pub(super) struct Stopped {
    pub intent: Intent,
    /// Set when the run's session record is not the one the boundary stopped, so that staging
    /// the boundary again would be refused: such a record is never completed, only reported.
    pub refusal: Option<&'static str>,
}

/// The record of a boundary that stopped the run's session and was not completed, with the
/// reason it can no longer be completed if that is so. `None` when the run holds no such record:
/// it holds none, the boundary was reclaimed unsent, the old copy is resumable (the record is
/// dropped by the next launch), or a session already took the run over. Nothing is changed and no
/// process is looked at.
///
/// # Errors
/// The record, or the run's session record, cannot be read.
pub(super) fn stopped(run_dir: &RunDir, run_id: &str) -> Result<Option<Stopped>, IntentRefusal> {
    let intent = run_dir.read_intent_raw()?;
    if let Some(finished) = intent.as_ref().filter(|intent| intent.finished.is_some()) {
        // Only looked at: a mark is removed by the request or stage that holds the run's slot.
        return finished_standing(run_dir, run_id, finished).map(|_| None);
    }
    let Some(intent) = intent.filter(|intent| !intent.unsent && !intent.resumable) else {
        return Ok(None);
    };
    let binding = run_dir.read().map_err(|error| {
        IntentRefusal::BindingUnreadable(Cause::new(std::io::Error::other(error.to_string())))
    })?;
    if binding
        .as_ref()
        .is_some_and(|binding| took_over(binding, &intent))
    {
        return Ok(None);
    }
    let refusal = match &binding {
        None => Some("the run's session record is gone"),
        Some(record)
            if intent.old_session.as_deref() != Some(record.session_id.as_str())
                || intent.old_pending != record.pending =>
        {
            Some("the run's session record is not the one the boundary stopped")
        }
        Some(_) => None,
    };
    Ok(Some(Stopped { intent, refusal }))
}

/// What a request must be launched under to complete the boundary the run's session was stopped
/// for: the run, account and settings the stopped session was started with.
pub(super) struct StoppedIdentity<'a> {
    pub run_id: &'a str,
    pub profile: &'a str,
    pub account: &'a str,
    pub model: &'a str,
    pub system_digest: &'a str,
    pub catalog_digest: &'a str,
    pub max_output_tokens: Option<u64>,
    pub effort: Option<&'a str>,
}

/// What differs between the stopped session's record and the identity a restage would start under.
/// The versions are not compared: a build that stages the boundary again may be another one.
pub(super) fn identity_differences(
    binding: &Binding,
    intent: &Intent,
    now: &StoppedIdentity<'_>,
) -> Vec<&'static str> {
    let mut found = Vec::new();
    let mut note = |differs: bool, what: &'static str| {
        if differs {
            found.push(what);
        }
    };
    note(
        intent.run_id != now.run_id,
        "the run of the boundary record",
    );
    note(
        binding.run_id != now.run_id,
        "the run of the session record",
    );
    note(binding.profile != now.profile, "profile");
    note(binding.account != now.account, "account");
    note(binding.model != now.model, "model");
    note(binding.system_digest != now.system_digest, "instructions");
    note(binding.catalog_digest != now.catalog_digest, "tool catalog");
    note(
        binding.max_output_tokens != now.max_output_tokens,
        "output limit",
    );
    note(binding.effort.as_deref() != now.effort, "reasoning effort");
    found
}

/// The boundary the run's session record says its session awaits the first request of, and
/// whether that request had started. Nothing is changed.
///
/// # Errors
/// The record cannot be read.
pub(super) fn awaiting_of(run_dir: &RunDir) -> Result<Option<(String, Awaiting)>, IntentRefusal> {
    let Some(binding) = run_dir.read().map_err(|error| {
        IntentRefusal::BindingUnreadable(Cause::new(std::io::Error::other(error.to_string())))
    })?
    else {
        return Ok(None);
    };
    let boundary_id = binding
        .transition
        .as_ref()
        .map(|transition| transition.boundary_id.clone())
        .unwrap_or_default();
    Ok(binding.awaiting.map(|awaiting| (boundary_id, awaiting)))
}

/// Removes the run's own copy when its unsent boundary was reclaimed and its old tree is seen
/// gone; the copy of a run that went on is kept, and only the stale record goes. Returns the
/// record when the copy was removed.
///
/// # Errors
/// See [`IntentRefusal`]; nothing is removed then.
pub(super) fn close_unsent(
    run_dir: &RunDir,
    source: &dyn ProcSource,
) -> Result<Option<Intent>, IntentRefusal> {
    let Some(intent) = run_dir.read_intent()?.filter(|intent| intent.unsent) else {
        return close_awaiting(run_dir, source);
    };
    confirm_gone(source, &intent.tree)?;
    let binding = binding_of_unsent(run_dir, &intent)?;
    if took_over(&binding, &intent) {
        run_dir
            .clear_intent()
            .map_err(|error| IntentRefusal::NotRemoved(Cause::new(error)))?;
        return close_awaiting(run_dir, source);
    }
    run_dir
        .remove()
        .map_err(|error| IntentRefusal::NotRemoved(Cause::new(error)))?;
    Ok(Some(intent))
}

/// The run holds no record of a reclaimed boundary, but its session record names a session that
/// took the run over and awaits the first request (a restart found it so). Closing is as for a
/// reclaimed one once its processes are seen gone. A send that had started is not closed over: it
/// has an unknown outcome and the run does not go on elsewhere.
fn close_awaiting(
    run_dir: &RunDir,
    source: &dyn ProcSource,
) -> Result<Option<Intent>, IntentRefusal> {
    let Some(binding) = run_dir.read().map_err(|error| {
        IntentRefusal::BindingUnreadable(Cause::new(std::io::Error::other(error.to_string())))
    })?
    else {
        return Ok(None);
    };
    let Some(awaiting) = binding.awaiting.clone() else {
        return Ok(None);
    };
    let boundary_id = binding
        .transition
        .as_ref()
        .map(|transition| transition.boundary_id.clone())
        .unwrap_or_default();
    if awaiting.sent {
        return Err(IntentRefusal::FirstRequestUnknown {
            boundary_id,
            checkpoint: awaiting.key.checkpoint,
        });
    }
    confirm_gone(source, &awaiting.tree)?;
    run_dir
        .remove()
        .map_err(|error| IntentRefusal::NotRemoved(Cause::new(error)))?;
    Ok(Some(Intent::new(
        &binding.run_id,
        &boundary_id,
        awaiting.key,
        Some((&binding.session_id, &[], false)),
        awaiting.tree,
        true,
    )))
}

/// Records, durably, that B's send is about to begin: the run's session record is read, held to
/// be the one that names `session_id` and awaits the first request as `expected`, and written
/// again with the send marked as started. Nothing is written to the session before this
/// returns; if it does not, nothing was sent and the session still awaits the request.
///
/// # Errors
/// The record cannot be read, is gone, is not the awaiting one, or cannot be saved durably.
pub(super) fn begin_first_request(
    run_dir: &RunDir,
    session_id: &str,
    expected: &Awaiting,
) -> Result<(), IntentRefusal> {
    let mismatch = |detail: &str| IntentRefusal::Mismatch {
        held: expected.key.checkpoint.clone(),
        detail: detail.to_owned(),
    };
    let mut binding = run_dir
        .read()
        .map_err(|error| {
            IntentRefusal::BindingUnreadable(Cause::new(std::io::Error::other(error.to_string())))
        })?
        .ok_or_else(|| mismatch("the run's session record is gone"))?;
    if binding.session_id != session_id || binding.awaiting.as_ref() != Some(expected) {
        return Err(mismatch(
            "the run's session record is not the one that awaits the boundary's first request",
        ));
    }
    binding.awaiting = Some(Awaiting {
        sent: true,
        ..expected.clone()
    });
    run_dir
        .write_durable(&binding)
        .map_err(|error| IntentRefusal::NotSaved(Cause::new(error)))
}

/// A session that awaited the boundary's first request is found again after a restart: it is
/// started again only on a tree observed not to run, and only for a conversation that still
/// starts from the projection it was started from.
///
/// # Errors
/// See [`IntentRefusal`].
pub(super) fn restart_awaiting(
    awaiting: &Awaiting,
    source: &dyn ProcSource,
    conversation: &[&crate::Message],
) -> Result<(), IntentRefusal> {
    confirm_gone(source, &awaiting.tree)?;
    if !awaiting.key.covers_projection(conversation) {
        return Err(IntentRefusal::Mismatch {
            held: awaiting.key.checkpoint.clone(),
            detail: "the conversation no longer starts from the projection the boundary's session was started from".to_owned(),
        });
    }
    Ok(())
}

/// Who removes or keeps the record of a boundary as its candidate's fate is decided. Dropped
/// without [`Self::settle_adopted`], the candidate was not carried on: the record goes only if
/// the old session is confirmed gone and its copy is a completed one; otherwise it stays, with
/// the freshest account of the old tree, and keeps the run from being launched on it.
pub(super) struct IntentGuard {
    run_dir: RunDir,
    intent: Intent,
    gone: bool,
    done: bool,
    /// Only the guard of a finished run's staged boundary is ever armed: its candidate was
    /// handed to the host, which may have committed the checkpoint, so nothing proves the
    /// boundary was not started and the mark must stay (see [`Self::arm`]).
    armed: bool,
    /// What an unarmed guard of a redo writes back: the started mark it replaced.
    revert: Option<Intent>,
}

impl IntentGuard {
    /// Takes the record that was just written (or the held one, whose old tree is already
    /// proven gone).
    pub(super) fn new(run_dir: RunDir, intent: Intent, gone: bool) -> Self {
        Self {
            run_dir,
            intent,
            gone,
            done: false,
            armed: false,
            revert: None,
        }
    }

    /// A redo that fails before its candidate is armed leaves the mark as it found it.
    pub(super) fn reverting_to(mut self, original: Intent) -> Self {
        self.revert = Some(original);
        self
    }

    /// The candidate of this boundary is complete and handed on. From here a guard of a finished
    /// run's mark that is dropped keeps the staged mark, whether or not the host committed.
    pub(super) const fn arm(&mut self) {
        self.armed = true;
    }

    /// The old session's tree is confirmed gone.
    pub(super) const fn old_tree_gone(&mut self) {
        self.gone = true;
    }

    /// The old tree could not be confirmed: records what was seen of it, for the next look.
    pub(super) fn refresh_tree(&mut self, tree: TreeRecord) {
        if tree.init.is_some() || self.intent.tree.init.is_none() {
            self.intent.tree = tree;
        }
        if let Err(error) = self.run_dir.write_intent(&self.intent) {
            tracing::warn!(%error, "the boundary record could not be refreshed");
        }
    }

    /// The boundary's checkpoint is committed but no session took the run over: the record
    /// stays, whatever the old copy was, because the old copy holds the history the checkpoint
    /// replaced and the run goes on only by completing the boundary.
    pub(super) fn keep_committed(mut self) {
        self.done = true;
    }

    /// The candidate took the run over: the boundary is complete.
    pub(super) fn settle_adopted(mut self) {
        self.done = true;
        if let Err(error) = self.run_dir.clear_intent() {
            tracing::warn!(%error, "the record of a completed boundary could not be removed");
        }
    }
}

impl Drop for IntentGuard {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        if let Some(mark) = &self.intent.finished {
            // A stage that failed or was cancelled before its candidate was armed started nothing:
            // the accepted input is what remains, and it goes back to being pending. Once armed,
            // the host may have committed the boundary, and the staged mark stays.
            if !self.armed {
                let restored = self.revert.take().unwrap_or_else(|| {
                    Intent::finished_pending(
                        &self.intent.run_id,
                        FinishedMark {
                            stage: FinishedStage::Pending,
                            ..mark.clone()
                        },
                    )
                });
                if let Err(error) = self.run_dir.write_intent(&restored) {
                    tracing::warn!(%error, "the earlier mark of a finished run could not be restored");
                }
            }
            return;
        }
        if !(self.gone && self.intent.resumable) {
            return;
        }
        if let Err(error) = self.run_dir.clear_intent() {
            tracing::warn!(%error, "the record of a dropped boundary could not be removed");
        }
    }
}

#[cfg(test)]
pub(super) mod tests;
