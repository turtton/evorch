//! Process-wide state of the resident SDK sessions (ADR 0048, decision 1).
//!
//! One session belongs to one evorch run. Provider clients are rebuilt on every
//! settings reload while runs keep going, so the sessions live here and not in a
//! client: a reload must not kill a run's session, and a terminal run must be able
//! to end its own, whichever client served it.
//!
//! A request *takes* its session out of the table and puts it back when the step
//! finished. If the request is abandoned (the run was cancelled) the session is
//! dropped with the request, which kills the Claude Code process group: a session
//! that was cut in the middle of an inference is never reused.
//!
//! What outlives a session is the run's directory (`runs/<name>/`: the transcript
//! copy and the binding, see [`super::store`]). Dropping a session kills its
//! processes and keeps that directory, so a run that was only stopped for a restart
//! can be resumed. Only the end of the run ([`release_run`]) and the deletion of its
//! thread ([`forget_run`]) remove it; a run that only ended keeps the two records of a summary
//! boundary that is not finished, so that its next request settles it as a restart does.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError, RwLock},
};

use sandbox::SpawnLedger;

mod recovery_gate;
mod restart_stop;
use recovery_gate::RetireMark;
pub(super) use recovery_gate::{GateRefusal, RecoveryGuard, take_for_recovery};
use restart_stop::holds_stopping_marker;
pub use restart_stop::{RestartStop, RestartStopping, begin_restart_stop};

use super::{
    intent::{self, IntentKey},
    session::{BridgeSession, HostProc, ProcSource, RetireError, Retired},
    store::{CopyExtent, End, HostPosition, RunDir, SdkPosition, Transition, Versions},
};

/// How long a dropped session's tree is looked at again before the drop gives up (and
/// says so). Nobody waits on a drop for a confirmation; this only bounds the task.
pub(super) const DROP_RETIRE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// What the core owns on behalf of every session: the ledger that accounts for each
/// child, this process's directory for per-session scratch (the relay socket), and
/// the directory of the runs' persistent copies.
#[derive(Clone)]
pub(super) struct HostServices {
    pub ledger: SpawnLedger,
    pub work_root: PathBuf,
    runs_root: PathBuf,
}

/// The length of a run's directory name under the session directory.
pub(super) const RUN_NAME_LEN: usize = 12;

impl HostServices {
    /// A short name keeps the relay's socket path inside the 108-byte limit.
    pub(super) fn run_name(run_id: &str) -> String {
        super::convert::digest(&[run_id])[..RUN_NAME_LEN].to_owned()
    }

    pub(super) fn run_dir(&self, run_id: &str) -> RunDir {
        RunDir(self.runs_root.join(Self::run_name(run_id)))
    }

    pub(super) fn scratch_dir(&self, run_id: &str) -> PathBuf {
        self.work_root.join(Self::run_name(run_id))
    }

    /// The scratch directory of the run's candidate session. It is not the live session's
    /// ([`Self::scratch_dir`]): that one is still being removed when the old session is
    /// dropped, and a candidate must not share anything with it. A run has one candidate
    /// at a time (its slot is held), so a fixed name is enough, and one character longer
    /// keeps the relay socket path inside its limit.
    ///
    /// A candidate that was adopted keeps its scratch directory as the run's session. The next
    /// candidate then takes the other of the two names (`avoid` is the old session's), so that
    /// the old session's removal of its own directory cannot reach the new one.
    pub(super) fn candidate_scratch_dir(&self, run_id: &str, avoid: Option<&Path>) -> PathBuf {
        let name = Self::run_name(run_id);
        let first = self.work_root.join(format!("{name}s"));
        if avoid == Some(first.as_path()) {
            self.work_root.join(format!("{name}t"))
        } else {
            first
        }
    }
}

static HOST: RwLock<Option<HostServices>> = RwLock::new(None);
static SESSIONS: Mutex<Option<HashMap<String, Slot>>> = Mutex::new(None);
/// Sessions being stopped and swept on their drop task, with the run each belongs to.
static RETIRING: Mutex<Vec<(String, tokio::task::JoinHandle<()>)>> = Mutex::new(Vec::new());
/// What the drop task of a run's session found when it retired the session's process tree: the
/// outcome of the retirement itself, by run (the last session of each). It is what a caller that
/// ended a run asks for to know that the processes are gone: an empty session table is not that.
type Retirements = Option<HashMap<String, Vec<Result<(), String>>>>;
static RETIREMENTS: Mutex<Retirements> = Mutex::new(None);

fn retirements() -> MutexGuard<'static, Retirements> {
    RETIREMENTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How many children the launches of each run spawned (read off the ledger around each start),
/// until the run is ended and asked about. A run whose launches spawned none had no process to
/// confirm gone; a run with no record at all is one nothing is known of.
static LAUNCHES: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

fn launches() -> MutexGuard<'static, Option<HashMap<String, u64>>> {
    LAUNCHES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A launch of `run_id` ended (a session or a refusal) having spawned `spawned` children.
pub(super) fn note_launch(run_id: &str, spawned: u64) {
    *launches()
        .get_or_insert_with(HashMap::new)
        .entry(run_id.to_owned())
        .or_default() += spawned;
}

/// Why a launch did not become a session, as a word of a closed set: the kind of failure and
/// never its text, which for a live launch may carry what the service or the profile said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchFailure {
    /// Before anything was prepared: the host services, the bundle or the settings were refused.
    Preflight,
    /// The run's directories could not be made or cleared.
    LocalSetup,
    /// The bundle's files do not match what the core trusts.
    Bundle,
    /// The credential or the account was refused.
    CredentialCheck,
    /// The inference sandbox could not be made.
    Sandbox,
    /// The relay socket, the bridge directories or the child could not be made.
    Spawn,
    /// The bridge spoke out of turn or in an unknown way.
    Protocol,
    /// The bridge did not become ready as the host expects.
    Startup,
    /// The first attempt of the launch could not be confirmed gone.
    FirstAttemptNotGone,
    /// The bridge's tool catalog is not the expected one.
    CatalogMismatch,
    /// The offline stand-in was refused.
    Upstream,
    /// The bridge reported a fatal error.
    BridgeFatal,
    /// The bridge's pipe ended.
    BridgeEnded,
    /// The bridge did not answer in time.
    BridgeTimeout,
    /// The table of resident session trees is full: nothing was started.
    ResidentLimit,
    /// The session was already retired.
    Retired,
}

impl LaunchFailure {
    /// The word recorded for the failure.
    pub const fn word(self) -> &'static str {
        match self {
            Self::Preflight => "preflight",
            Self::LocalSetup => "local_setup",
            Self::Bundle => "bundle",
            Self::CredentialCheck => "credential_check",
            Self::Sandbox => "sandbox",
            Self::Spawn => "spawn",
            Self::Protocol => "protocol",
            Self::Startup => "startup",
            Self::FirstAttemptNotGone => "first_attempt_not_gone",
            Self::CatalogMismatch => "catalog_mismatch",
            Self::Upstream => "upstream",
            Self::BridgeFatal => "bridge_fatal",
            Self::BridgeEnded => "bridge_ended",
            Self::BridgeTimeout => "bridge_timeout",
            Self::ResidentLimit => "resident_limit",
            Self::Retired => "retired",
        }
    }
}

/// What a launch that failed left to say about itself: its kind, and whether it tried to spawn
/// its child. Without a spawn attempt, no process of the launch can have existed, so no request
/// of it can have reached the service; with one, a failure does not say whether a process exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaunchFailureNote {
    pub failure: LaunchFailure,
    pub spawn_attempted: bool,
}

type FailureNotes = Option<HashMap<String, (Option<LaunchFailure>, bool)>>;
static LAUNCH_FAILURES: Mutex<FailureNotes> = Mutex::new(None);

fn failure_notes() -> MutexGuard<'static, FailureNotes> {
    LAUNCH_FAILURES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// A launch of `run_id` begins: what an earlier launch of the run noted is forgotten.
pub(super) fn begin_launch(run_id: &str) {
    failure_notes()
        .get_or_insert_with(HashMap::new)
        .insert(run_id.to_owned(), (None, false));
}

/// The launch of `run_id` became a session: nothing of it is left to say.
pub(super) fn end_launch(run_id: &str) {
    if let Some(notes) = failure_notes().as_mut() {
        notes.remove(run_id);
    }
}

/// The launch of `run_id` is about to try to spawn its child (the bridge).
pub(super) fn note_spawn_attempted(run_id: &str) {
    if let Some(note) = failure_notes().as_mut().and_then(|n| n.get_mut(run_id)) {
        note.1 = true;
    }
}

/// The launch of `run_id` failed this way.
pub(super) fn note_launch_failure(run_id: &str, failure: LaunchFailure) {
    if let Some(note) = failure_notes().as_mut().and_then(|n| n.get_mut(run_id)) {
        note.0 = Some(failure);
    }
}

/// What the last launch of `run_id` noted of its failure, once: a measurement reads it right
/// after the failed call.
pub fn take_launch_failure(run_id: &str) -> Option<LaunchFailureNote> {
    let (failure, spawn_attempted) = failure_notes().as_mut()?.remove(run_id)?;
    Some(LaunchFailureNote {
        failure: failure?,
        spawn_attempted,
    })
}

/// A launch of `run_id` that did not become a session retired its own tree; this is how that
/// went.
pub(super) fn note_launch_retirement(run_id: &str, outcome: Result<(), String>) {
    retirements()
        .get_or_insert_with(HashMap::new)
        .entry(run_id.to_owned())
        .or_default()
        .push(outcome);
}

/// Auxiliary requests (title, routing, escalation review) by the run that owns them: the run
/// under review, or the synthetic run of a title or a routing question. When the owner ends or
/// is deleted ([`release_run`], [`forget_run`]) every request it has is withdrawn.
type AuxiliaryRequests =
    Option<HashMap<String, Vec<(u64, std::sync::Arc<tokio::sync::watch::Sender<bool>>)>>>;
static AUXILIARY_REQUESTS: Mutex<AuxiliaryRequests> = Mutex::new(None);
static NEXT_AUXILIARY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn auxiliary_requests() -> MutexGuard<'static, AuxiliaryRequests> {
    AUXILIARY_REQUESTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// The place of one auxiliary request in its owner's table; it leaves the table when dropped.
pub(super) struct AuxiliaryRegistration {
    owner: String,
    id: u64,
}

/// Registers an auxiliary request of `owner`. `withdraw` is set to `true` when the owner ends.
pub(super) fn register_auxiliary(
    owner: &str,
    withdraw: std::sync::Arc<tokio::sync::watch::Sender<bool>>,
) -> Result<AuxiliaryRegistration, String> {
    let id = NEXT_AUXILIARY.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let mut requests = auxiliary_requests();
    if is_deleted(owner) {
        return Err(deleted_error(owner));
    }
    requests
        .get_or_insert_with(HashMap::new)
        .entry(owner.to_owned())
        .or_default()
        .push((id, withdraw));
    Ok(AuxiliaryRegistration {
        owner: owner.to_owned(),
        id,
    })
}

impl Drop for AuxiliaryRegistration {
    fn drop(&mut self) {
        let mut table = auxiliary_requests();
        if let Some(requests) = table.as_mut()
            && let Some(entries) = requests.get_mut(&self.owner)
        {
            entries.retain(|(id, _)| *id != self.id);
            if entries.is_empty() {
                requests.remove(&self.owner);
            }
        }
    }
}

/// Withdraws every auxiliary request of `run_id`.
fn withdraw_auxiliary(run_id: &str) {
    let entries = auxiliary_requests()
        .as_mut()
        .and_then(|requests| requests.get(run_id).cloned())
        .unwrap_or_default();
    for (_, withdraw) in entries {
        withdraw.send_replace(true);
    }
}

/// The latest position of a run's session that the host and the SDK both confirmed: the only
/// place a side question (`/btw`, ADR 0048 §1) may fork from. It is published together with the
/// session going back into its slot, and withdrawn with the run's end, a summary boundary and
/// the next confirmed position; it is never persisted, so it does not outlive the core.
#[derive(Debug, Clone)]
pub(super) struct ForkPoint {
    /// The SDK session the position is of: the one a fork resumes.
    pub session_id: String,
    /// The run's own config directory and the extent of the confirmed bytes of its copy.
    pub config_dir: PathBuf,
    pub extent: CopyExtent,
    pub sdk: SdkPosition,
    /// The host conversation (without the instructions) the position stands for.
    pub host: HostPosition,
    pub key: ForkKey,
}

/// What the wire of a fork shares with the run's last request: where it is sent, as whom, and
/// the instructions, tool catalog, model and settings it carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ForkKey {
    pub profile: String,
    pub account: String,
    pub versions: Versions,
    pub model: String,
    pub system_digest: String,
    pub catalog_digest: String,
    pub generation: super::client::Generation,
}

type ForkPoints = Option<HashMap<String, ForkPoint>>;
static FORK_POINTS: Mutex<ForkPoints> = Mutex::new(None);

fn fork_points() -> MutexGuard<'static, ForkPoints> {
    FORK_POINTS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn forget_fork_point(run_id: &str) {
    if let Some(points) = fork_points().as_mut() {
        points.remove(run_id);
    }
}

/// Starts a fork of the run's latest fork point: the point is read and the fork is registered
/// as one of the run's auxiliary requests in one step, so the end of the run either finds the
/// registration and withdraws it, or has already removed the point and nothing starts.
pub(super) fn begin_fork(
    run_id: &str,
    withdraw: std::sync::Arc<tokio::sync::watch::Sender<bool>>,
) -> Result<(ForkPoint, AuxiliaryRegistration), String> {
    let points = fork_points();
    let point = points.as_ref().and_then(|points| points.get(run_id)).cloned().ok_or_else(|| {
        format!(
            "{run_id} has no confirmed position to answer from: its first turn has not ended, it was restarted, or it has ended"
        )
    })?;
    let registration = register_auxiliary(run_id, withdraw)?;
    drop(points);
    Ok((point, registration))
}

/// The run's fork point as it is now.
pub(super) fn fork_point_of(run_id: &str) -> Option<ForkPoint> {
    fork_points()
        .as_ref()
        .and_then(|points| points.get(run_id))
        .cloned()
}

/// Lets [`wait_retired`] wait for an auxiliary request's owner task, which retires its tree on
/// its own and leaves nothing behind once it ends.
pub(super) fn track_retiring(owner: &str, task: tokio::task::JoinHandle<()>) {
    let mut retiring = RETIRING.lock().unwrap_or_else(PoisonError::into_inner);
    retiring.retain(|(_, task)| !task.is_finished());
    retiring.push((owner.to_owned(), task));
}

/// What became of a run's session when the run was ended and waited for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEnd {
    /// The process tree of every session (or failed launch) of the run was retired and
    /// observed gone.
    Retired,
    /// The run's launches spawned no process at all (the ledger registered no child): there was
    /// nothing to confirm gone.
    NotStarted,
    /// A retirement did not confirm the tree gone (or could not look): the processes may still
    /// run, whatever the session table says.
    NotConfirmed(String),
    /// Nothing says either way: no retirement result, and no launch that spawned nothing. This
    /// is a not-confirmed too: an empty session table, a run id nothing was launched under, or
    /// a launch that spawned a child and left no record of its retirement all end here.
    Unknown,
}

impl RunEnd {
    /// Whether the end of the run is confirmed: the processes are gone, or there were none.
    pub const fn is_confirmed(&self) -> bool {
        matches!(self, Self::Retired | Self::NotStarted)
    }
}

/// Ends each run as [`release_run`] does, waits for every session that was stopping, and says
/// per run what the retirement found. A run's earlier outcome is forgotten first, so what is
/// returned is this end's.
pub async fn release_runs_confirmed(runs: &[String]) -> Vec<(String, RunEnd)> {
    // Nothing recorded before is thrown away here: a retirement that finished before this end
    // (a launch that failed after its child started) is the evidence this end is judged by.
    for run in runs {
        release_run(run);
    }
    wait_retired().await;
    let mut found = retirements();
    let mut spawned = launches();
    runs.iter()
        .map(|run| {
            let outcomes = found
                .as_mut()
                .and_then(|found| found.remove(run))
                .unwrap_or_default();
            let spawned = spawned.as_mut().and_then(|spawned| spawned.remove(run));
            let end = if let Some(error) = outcomes.iter().find_map(|o| o.as_ref().err()) {
                RunEnd::NotConfirmed(error.clone())
            } else if !outcomes.is_empty() {
                RunEnd::Retired
            } else if spawned == Some(0) {
                RunEnd::NotStarted
            } else {
                RunEnd::Unknown
            };
            (run.clone(), end)
        })
        .collect()
}

/// Children the ledger lost without a confirmed reap, over the life of this process.
pub fn unconfirmed_children() -> u64 {
    host_services().map_or(0, |host| host.ledger.child_stats().unconfirmed)
}

/// The process table one run's dropped session looks at instead of `/proc`: a test's own, to make
/// a retirement that cannot confirm (the `live-test-endpoints` feature, which no product build
/// carries).
#[cfg(feature = "live-test-endpoints")]
type RetireOverride = Option<(String, std::sync::Arc<dyn ProcSource>)>;
#[cfg(feature = "live-test-endpoints")]
static RETIRE_SOURCE: Mutex<RetireOverride> = Mutex::new(None);

/// Makes the retirement of `run`'s dropped session look at `source` (`None` restores `/proc`).
/// Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn retire_with_proc_source_for_tests(source: RetireOverride) {
    *RETIRE_SOURCE.lock().unwrap_or_else(PoisonError::into_inner) = source;
}

#[cfg(feature = "live-test-endpoints")]
pub(super) fn retire_source_override(run_id: &str) -> Option<std::sync::Arc<dyn ProcSource>> {
    RETIRE_SOURCE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .filter(|(run, _)| run == run_id)
        .map(|(_, source)| source.clone())
}

#[cfg(not(feature = "live-test-endpoints"))]
pub(super) const fn retire_source_override(
    _run_id: &str,
) -> Option<std::sync::Arc<dyn ProcSource>> {
    None
}

#[cfg(feature = "live-test-endpoints")]
static STAGE_SOURCE: Mutex<RetireOverride> = Mutex::new(None);

/// Makes the summary stages of `run` judge the old session's stop through `source` (`None`
/// restores `/proc`). Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn observe_stages_with_proc_source_for_tests(source: RetireOverride) {
    *STAGE_SOURCE.lock().unwrap_or_else(PoisonError::into_inner) = source;
}

#[cfg(feature = "live-test-endpoints")]
pub(super) fn stage_source_override(run_id: &str) -> Option<std::sync::Arc<dyn ProcSource>> {
    STAGE_SOURCE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .filter(|(run, _)| run == run_id)
        .map(|(_, source)| source.clone())
}

#[cfg(not(feature = "live-test-endpoints"))]
pub(super) const fn stage_source_override(_run_id: &str) -> Option<std::sync::Arc<dyn ProcSource>> {
    None
}

/// Runs whose end was published while a session or request of theirs was still
/// alive: whoever drops that session removes the run's persistent directory too.
static ENDED: Mutex<Option<HashMap<String, End>>> = Mutex::new(None);
/// Runs whose host could not save their terminal history: a terminal end removes nothing of
/// their directory (see [`keep_record`]).
static KEPT_RECORDS: Mutex<Option<std::collections::HashSet<String>>> = Mutex::new(None);

fn kept_records() -> MutexGuard<'static, Option<std::collections::HashSet<String>>> {
    KEPT_RECORDS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a terminal end of `run_id` keeps its session record and transcript copy. The host
/// says so before it ends the run: `true` when the run's terminal snapshot was not saved, so the
/// record may be all that holds what the run did since the last save; `false` once a later one
/// is. Processes, the resident slot and the scratch directories go with the end all the same,
/// and deleting the run's thread removes the record. Held in memory, like the end itself.
pub fn keep_record(run_id: &str, keep: bool) {
    let mut kept = kept_records();
    if keep {
        kept.get_or_insert_with(Default::default)
            .insert(run_id.to_owned());
    } else if let Some(kept) = kept.as_mut() {
        kept.remove(run_id);
    }
}
/// Requests that hold a run's slot: a request abandoned by a cancellation is dropped
/// on its own task, a moment after the run ended.
static IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Runs whose directory is being ended after their stopping sessions, and how many such ends are
/// pending: a request of such a run waits (see [`take`]).
static ENDING: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);
/// Woken whenever one of the ends in [`ENDING`] is done.
static ENDING_DONE: tokio::sync::Notify = tokio::sync::Notify::const_new();

fn ending() -> MutexGuard<'static, Option<HashMap<String, usize>>> {
    ENDING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether the end of `run_id` (its terminal release or a deletion) has begun and is not done:
/// its session is still stopping, or its directory is still to be reclaimed. Whatever record the
/// run holds then is going away (or is about to be kept, for an unfinished summary boundary,
/// which only the finished end settles), so it vouches for nothing yet. Read with [`ENDED`] held, the
/// lock under which an end is handed from its notice to its mark (see [`take_pending_end`]).
pub fn run_end_pending(run_id: &str) -> bool {
    let ended = ended();
    ended
        .as_ref()
        .is_some_and(|ended| ended.contains_key(run_id))
        || ending()
            .as_ref()
            .is_some_and(|runs| runs.contains_key(run_id))
}

/// Whether an end of `run_id`'s directory is still being carried out (a request of the run
/// waits for it). Tests only.
#[cfg(any(test, feature = "live-test-endpoints"))]
pub fn end_pending_for_tests(run_id: &str) -> bool {
    ending()
        .as_ref()
        .is_some_and(|runs| runs.contains_key(run_id))
}

/// One pending end of a run's directory, as a mark in [`ENDING`] that is removed when the mark is
/// dropped, however the end finished (a task cancelled with its runtime included).
struct EndingMark(String);

impl EndingMark {
    fn begin(run_id: &str) -> Self {
        *ending()
            .get_or_insert_with(HashMap::new)
            .entry(run_id.to_owned())
            .or_default() += 1;
        Self(run_id.to_owned())
    }
}

impl Drop for EndingMark {
    fn drop(&mut self) {
        if let Some(runs) = ending().as_mut()
            && let Some(count) = runs.get_mut(&self.0)
        {
            *count -= 1;
            if *count == 0 {
                runs.remove(&self.0);
            }
        }
        ENDING_DONE.notify_waiters();
    }
}

/// Holds an end of `run_id`'s directory as pending until the returned value is dropped, as a
/// stopping session's drop task does: a run whose end is under way that the test decides when to
/// finish. Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn hold_run_end_for_tests(run_id: &str) -> impl Drop {
    EndingMark::begin(run_id)
}

/// Takes the end published for `run_id` while a session or request of it was alive, if any, and
/// marks it pending in the same step: both are done while [`ENDED`] is held, so a reader of
/// [`run_end_pending`] never sees a gap between the end being taken and its mark being set.
fn take_pending_end(run_id: &str) -> Option<(End, EndingMark)> {
    ended()
        .as_mut()
        .and_then(|ended| ended.remove(run_id))
        .map(|end| (end, EndingMark::begin(run_id)))
}

/// Runs whose thread was deleted, for the life of the process: nothing of such a run is started
/// again, neither by a request that was still waiting for its slot nor by one that arrives later.
/// Run IDs are never reused, so the set grows only by the runs deleted since the core started.
static DELETED: Mutex<Option<std::collections::HashSet<String>>> = Mutex::new(None);

fn deleted() -> MutexGuard<'static, Option<std::collections::HashSet<String>>> {
    DELETED.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn is_deleted(run_id: &str) -> bool {
    deleted().as_ref().is_some_and(|runs| runs.contains(run_id))
}

fn stopping_error(run_id: &str) -> String {
    format!("{run_id}: the core is stopping for a restart: no Claude Agent SDK session is taken")
}

fn deleted_error(run_id: &str) -> String {
    format!("{run_id} was deleted with its thread: nothing more is started for it")
}

/// The runtime that served the last request: where a caller that is on no runtime (the thread
/// retention worker that deletes a thread) lets the run's stopping sessions and its directory's
/// end run, and what it waits for.
static RUNTIME: Mutex<Option<tokio::runtime::Handle>> = Mutex::new(None);

fn remember_runtime() {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        *RUNTIME.lock().unwrap_or_else(PoisonError::into_inner) = Some(handle);
    }
}

fn remembered_runtime() -> Option<tokio::runtime::Handle> {
    RUNTIME
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// The session of a run whose ordinary request was refused for certain (a 429 with nothing of an
/// answer seen) and that was then stopped kill-first with its tree seen gone, by run. It is what
/// lets a role-chain member switch summarize a copy that holds an entry the host never
/// confirmed: this process saw that the model did nothing for it. It is held in memory only, so
/// a restart in between leaves the outcome unknown and the copy refused; a use or the end of
/// the run removes it.
static REFUSED: Mutex<Option<HashMap<String, Refused>>> = Mutex::new(None);

/// What a refused attempt leaves to be checked against the session's copy: the session, and what
/// the host itself recorded (never the copy's own account): the position the copy was confirmed at
/// when the turn began, and the assistant messages of the turn it received since. `open_batch` is
/// the calls whose results the request carried (empty for a new input). `profile` and `account`
/// are the identity the refused session was launched under (the record it left names them): the
/// member the run moves to may be another profile, and the old record is judged as its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Refused {
    pub session_id: String,
    pub profile: String,
    pub account: String,
    pub base: SdkPosition,
    /// The IDs of the assistant messages the host received in the open turn.
    pub received: Vec<String>,
    pub open_batch: Vec<String>,
}

fn refused_attempts() -> MutexGuard<'static, Option<HashMap<String, Refused>>> {
    REFUSED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Notes that the session of `run_id` was refused for certain and is gone.
pub(super) fn note_refused_attempt(run_id: &str, refused: Refused) {
    refused_attempts()
        .get_or_insert_with(HashMap::new)
        .insert(run_id.to_owned(), refused);
}

/// The session of `run_id` whose attempt was refused for certain, if one is noted.
pub(super) fn refused_attempt(run_id: &str) -> Option<Refused> {
    refused_attempts()
        .as_ref()
        .and_then(|noted| noted.get(run_id).cloned())
}

pub(super) fn clear_refused_attempt(run_id: &str) {
    if let Some(noted) = refused_attempts().as_mut() {
        noted.remove(run_id);
    }
}

fn ended() -> MutexGuard<'static, Option<HashMap<String, End>>> {
    ENDED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Installs the core's ledger, a scratch directory of its own under `base`
/// (`base/<pid>`, so a core that overlaps this one in a planned handoff keeps its
/// own), and the persistent directory of the runs' copies (`base/runs`, which no
/// core sweeps). Removes what dead processes left in scratch. Returns how many stale
/// directories were removed.
///
/// # Errors
/// A stale directory could not be removed. The services are installed regardless.
pub fn install_host_services(ledger: SpawnLedger, base: &Path) -> std::io::Result<usize> {
    let swept = sweep_stale_sessions(base);
    // A core that is installed is not stopping: matters for a second core in one process (tests).
    let released = {
        let _slots = table();
        RESTART_STOP.store(false, std::sync::atomic::Ordering::SeqCst);
        // A new core holds no refusal of the one before it (its records stay on disk).
        super::stop::hold::clear_all();
        kept_records().take();
        handed().take()
    };
    drop(released);
    *HOST.write().unwrap_or_else(PoisonError::into_inner) = Some(HostServices {
        ledger,
        work_root: base.join(std::process::id().to_string()),
        runs_root: base.join("runs"),
    });
    swept
}

/// Where `run_id`'s SDK transcript copy and binding live, once the core has installed its
/// services. Nothing is created there until the run's first session starts. A deletion leaves it
/// empty; a terminal end leaves it empty too, unless a summary boundary of the run is not
/// finished, and then only `binding.json`, `intent.json` and the launch record `launch.json` (a
/// regular file) stay (see [`release_run`]).
pub fn run_copy_dir(run_id: &str) -> Option<PathBuf> {
    host_services().map(|host| host.run_dir(run_id).0)
}

pub(super) fn host_services() -> Option<HostServices> {
    HOST.read().unwrap_or_else(PoisonError::into_inner).clone()
}

/// A session's scratch directory (the relay socket). Removing it is cheap and loses
/// nothing: the transcript copy is in the run's own directory.
pub(super) struct WorkDir(pub PathBuf);

impl Drop for WorkDir {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.0.display(), %error, "could not remove a Claude Agent SDK session directory");
        }
    }
}

/// Whether nothing under a transcript copy's `config` directory looks like a credential. The
/// SDK's copy holds what the model and the tools said before the host saved its own history with
/// credentials redacted, so a copy that is kept for a later request must hold none. Nothing is
/// rewritten: a copy that shows one, or that cannot be read whole (a link, an unreadable or
/// oversized file), is not kept.
async fn copy_holds_no_secret(config: PathBuf) -> bool {
    /// The most that is read in all: a copy this large is not inspected, and so not kept.
    const INSPECTION_LIMIT: u64 = 256 * 1024 * 1024;
    fn inspect(dir: &Path, read: &mut u64, redactor: &secret_guard::SecretRedactor) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                return false;
            };
            if meta.is_dir() {
                if !inspect(&path, read, redactor) {
                    return false;
                }
            } else if meta.is_file() {
                *read += meta.len();
                if *read > INSPECTION_LIMIT {
                    return false;
                }
                let Ok(bytes) = std::fs::read(&path) else {
                    return false;
                };
                if redactor.detect(&String::from_utf8_lossy(&bytes)).is_some() {
                    return false;
                }
            } else {
                return false;
            }
        }
        true
    }
    tokio::task::spawn_blocking(move || {
        let redactor = secret_guard::SecretRedactor::from_env();
        inspect(&config, &mut 0, &redactor)
    })
    .await
    .unwrap_or(false)
}

/// Removes the transcript copies of the run that its binding no longer names, before the run's
/// copy is kept: after a summary boundary the run's own `config/` and the stages of earlier
/// sessions still hold what the first sessions said, and only the copy the binding names is
/// inspected for credentials. A copy that is absent is gone; one that cannot be removed (or a
/// `stage/` that is not a plain directory, which is not followed) means the run is not kept.
async fn remove_earlier_copies(record_dir: &RunDir, expected: &super::store::Binding) -> bool {
    let record_dir = record_dir.clone();
    let home = expected.home.clone();
    tokio::task::spawn_blocking(move || {
        if home.is_some() {
            match std::fs::remove_dir_all(record_dir.config_dir()) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return false,
            }
        }
        match std::fs::symlink_metadata(record_dir.stage_root()) {
            Ok(meta) if !meta.is_dir() => return false,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) => return false,
        }
        super::client::clear_stage_root(&record_dir, home.as_deref()).is_ok()
    })
    .await
    .unwrap_or(false)
}

/// Ends a run's directory like [`RunDir::reclaim`], except that a terminal end removes nothing
/// while the run holds a refusal of an unconfirmed stop (see [`super::stop::hold`]): the records a
/// retry needs stay until the run's session is started, its thread is deleted or the core ends.
/// Nor does it remove anything of a run whose host could not save its terminal history (see
/// [`keep_record`]). The one place that decides this, for every end of a run's directory.
fn end_dir(dir: &RunDir, run_id: &str, end: End) -> std::io::Result<()> {
    let kept = || {
        kept_records()
            .as_ref()
            .is_some_and(|kept| kept.contains(run_id))
    };
    if end == End::Terminal && (super::stop::hold::retains(run_id) || kept()) {
        return Ok(());
    }
    dir.reclaim(end)
}

/// Ends a run's directory like [`end_dir`], trying again a few times for the same
/// reason as [`remove_with_retries`]. A directory that cannot be read ends nothing.
async fn reclaim_with_retries(dir: &RunDir, run_id: &str, end: End) {
    let mut last = None;
    for _ in 0..10 {
        match end_dir(dir, run_id, end) {
            Ok(()) => return,
            Err(error) => last = Some(error),
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    if let Some(error) = last {
        tracing::warn!(path = %dir.0.display(), %error, "could not end a Claude Agent SDK run directory");
    }
}

/// Removes `path`, trying again a few times: a socket or file that a just-stopped
/// session's helpers were still tearing down can make one attempt fail with
/// "directory not empty". Only the last failure is reported.
async fn remove_with_retries(path: &Path) {
    let mut last = None;
    for _ in 0..10 {
        match std::fs::remove_dir_all(path) {
            Ok(()) => return,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => last = Some(error),
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    if let Some(error) = last {
        tracing::warn!(path = %path.display(), %error, "could not remove a Claude Agent SDK session directory");
    }
}

/// Everything about a live session that its binding records.
pub(super) struct Identity {
    pub run_id: String,
    pub profile: String,
    pub account: String,
    pub session_id: String,
    pub versions: Versions,
    pub model: String,
    pub system_digest: String,
    pub catalog_digest: String,
    pub generation: super::client::Generation,
}

/// The agreement between one run and its session. Dropping it, however that comes
/// about (the run ended, the request was abandoned, a step failed), kills the process
/// group and only then removes the scratch directory, on a task that
/// [`wait_retired`] can wait for. The run's own directory stays unless the run ended.
pub(super) struct RunSession {
    bridge: Option<BridgeSession>,
    work: Option<WorkDir>,
    pub run_dir: RunDir,
    /// `Some` for a candidate staged at a summary boundary: the run's own directory, which
    /// the end of the run removes. `run_dir` is then the candidate's private directory,
    /// removed when the candidate is dropped (it was never adopted).
    staged_for: Option<RunDir>,
    /// The candidate took the run over at a summary boundary: its directory is now the run's
    /// copy, named by the binding in the run's own directory, and no longer disposable.
    adopted: bool,
    pub identity: Identity,
    /// Shapes of the host messages the session already holds, in order.
    pub history: Vec<String>,
    /// Content digests of the same messages: what the binding's fingerprint covers.
    pub contents: Vec<String>,
    /// Call IDs of the last assistant batch, until the host answers them.
    pub pending: Vec<String>,
    pub turns: u64,
    /// The SDK's own position, confirmed at the end of the last turn (see `Binding::sdk`).
    pub sdk: Option<SdkPosition>,
    /// The turn whose tool batch is open, in memory only (the record holds no position while
    /// calls are open): the position it began at and the assistant messages the host received in it,
    /// which is all a refused request of the turn is checked against. `None` when the turn began
    /// without a confirmed position.
    pub turn: Option<super::store::OpenTurn>,
    /// The session was launched by this process from nothing (`Launch::Fresh`): its copy held
    /// nothing before the first request of the run, which no record or restore can say of a
    /// session that was resumed.
    pub started_empty: bool,
    /// The response ending the last step, until its position is confirmed.
    pub confirmed: Option<(String, Vec<String>)>,
    /// Where the confirmed bytes of the copy end, set with `sdk`: what a fork copies.
    pub copy: Option<CopyExtent>,
    /// The latest boundary the session was continued through; every save of the binding keeps it.
    pub transition: Option<Transition>,
    /// Set for a session that took the run over at a summary boundary and has not been sent
    /// its first request (B): the boundary's identity, which is all that a reclaim needs to
    /// keep the same boundary on another session. Cleared when B begins to be written.
    pub unsent: Option<intent::Awaiting>,
    /// The same record once B's send was started (durably recorded, see
    /// [`Self::begin_first_request`]), until its answer is confirmed in the host snapshot.
    pub started: Option<intent::Awaiting>,
    /// A normal turn was written durably as about to be sent (see [`Self::begin_turn`]) and its
    /// answer has not been saved since. Only a successful save clears it.
    pub in_flight: Option<super::store::InFlight>,
    /// The runtime's evidence of the tool catalog this live session was last sent. It starts
    /// empty for every session, however it was opened (never read from the record it resumed),
    /// and is set only by [`attach_catalog_evidence`] after one of this session's own requests
    /// was answered. Every save of the record writes exactly this.
    pub evidence: Option<super::store::CatalogEvidence>,
    /// A credential was found in the evidence of this session: it records none for as long as
    /// the session lives.
    pub evidence_blocked: bool,
    /// The session took the run over by completing a boundary that stopped the run's earlier
    /// session (see [`intent::stopped`]). In memory only: its first request goes to this session
    /// as it is, and a request for another target is refused instead of moving the session.
    pub restaged: bool,
    /// A tool batch the CLI rejected, held by the bridge until the one request that releases it
    /// (see `rejection.rs`). In memory only, created and consumed inside a step of the run (its
    /// slot is busy then) and gone with the session.
    pub held: Option<super::rejection::HeldRejection>,
    /// Set by [`finish_run`] on the session taken from the slot of a run that finished
    /// naturally and can be asked again: its drop task keeps the transcript copy and a binding
    /// that releases it, when the session's own stop is confirmed and the record on disk is
    /// the one this session wrote last (see the `Drop` impl).
    keep_copy: bool,
}

impl RunSession {
    /// The position the copy holds when a new turn begins: the one the last completed turn
    /// confirmed, or the empty one for a session this process started from nothing that has not
    /// taken a request yet. A session without either (a restored one with no position) has none.
    pub(super) fn turn_base(&self) -> Option<SdkPosition> {
        self.sdk.clone().or_else(|| {
            (self.started_empty && self.history.is_empty() && self.turns == 0)
                .then(super::store::empty_position)
        })
    }

    pub(super) fn new(
        bridge: BridgeSession,
        work: WorkDir,
        run_dir: RunDir,
        identity: Identity,
    ) -> Self {
        Self {
            bridge: Some(bridge),
            work: Some(work),
            run_dir,
            staged_for: None,
            adopted: false,
            identity,
            history: Vec::new(),
            contents: Vec::new(),
            pending: Vec::new(),
            turns: 0,
            sdk: None,
            turn: None,
            started_empty: false,
            confirmed: None,
            copy: None,
            transition: None,
            unsent: None,
            started: None,
            in_flight: None,
            evidence: None,
            evidence_blocked: false,
            restaged: false,
            held: None,
            keep_copy: false,
        }
    }

    /// Marks the session as a candidate whose own directory is `run_dir`, staged for the
    /// run whose directory is `run`.
    pub(super) fn staged_for(mut self, run: RunDir) -> Self {
        self.staged_for = Some(run);
        self
    }

    /// Marks a staged session as the one that holds the run: its directory is no longer
    /// disposable.
    pub(super) fn adopted(mut self) -> Self {
        self.adopted = true;
        self
    }

    /// Where the run's binding is kept: the run's own directory, also for a session whose copy
    /// lives in a directory of its own.
    pub(super) fn record_dir(&self) -> &RunDir {
        self.staged_for.as_ref().unwrap_or(&self.run_dir)
    }

    /// The name of the directory under the run's `stage/` this session's copy lives in, for a
    /// session that took the run over at a summary boundary.
    pub(super) fn home_name(&self) -> Option<String> {
        if !self.adopted {
            return None;
        }
        self.run_dir
            .0
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
    }

    /// The session's scratch directory (its relay socket).
    pub(super) fn scratch_path(&self) -> Option<&Path> {
        self.work.as_ref().map(|work| work.0.as_path())
    }

    /// The count of the session's tree, once the tree is confirmed gone, for the session that
    /// replaces it at a summary boundary.
    pub(super) fn take_permit(&mut self) -> Option<super::resident::ResidentPermit> {
        self.bridge.as_mut().and_then(BridgeSession::take_permit)
    }

    pub(super) fn bridge(&mut self) -> &mut BridgeSession {
        self.bridge.as_mut().expect("a live session has its bridge")
    }

    /// The binding of the position both sides have just confirmed.
    pub(super) fn binding(&self, holder: u32) -> super::store::Binding {
        use super::store::{BINDING_FORMAT, Binding, HostPosition, fingerprint};
        let identity = &self.identity;
        Binding {
            format: BINDING_FORMAT,
            run_id: identity.run_id.clone(),
            profile: identity.profile.clone(),
            account: identity.account.clone(),
            session_id: identity.session_id.clone(),
            versions: identity.versions.clone(),
            model: identity.model.clone(),
            system_digest: identity.system_digest.clone(),
            catalog_digest: identity.catalog_digest.clone(),
            max_output_tokens: identity.generation.max_output_tokens,
            effort: identity.generation.effort.clone(),
            host: HostPosition {
                messages: self.contents.len(),
                fingerprint: fingerprint(&self.contents),
            },
            sdk: self.sdk.clone(),
            pending: self.pending.clone(),
            turns: self.turns,
            holder,
            transition: self.transition.clone(),
            home: self.adopted.then(|| identity.session_id.clone()),
            awaiting: self.unsent.clone().or_else(|| self.started.clone()),
            in_flight: self.in_flight.clone(),
            catalog_evidence: self.evidence.clone(),
        }
    }

    /// Whether evidence of the catalog `catalog_digest`, made under `key`, is wanted of this
    /// session: it was sent that catalog, no credential was found in what it recorded before,
    /// and it records no evidence made under that key yet.
    fn wants_evidence(&self, catalog_digest: &str, key: &str) -> bool {
        self.identity.catalog_digest == catalog_digest
            && !self.evidence_blocked
            && self
                .evidence
                .as_ref()
                .is_none_or(|evidence| evidence.key != key)
    }

    /// The start of a normal turn of a session with a confirmed SDK position: the record is made
    /// to say durably that the turn is about to be written, before anything is written to the
    /// session. Only a successful save of the turn's answer clears it.
    ///
    /// # Errors
    /// The record could not be made: nothing was written, and the session is as it was.
    pub(super) fn begin_turn(&mut self) -> std::io::Result<()> {
        self.in_flight = Some(super::store::InFlight {
            turn: self.turns + 1,
        });
        let binding = self.binding(std::process::id());
        self.record_dir().write_durable(&binding).inspect_err(|_| {
            self.in_flight = None;
        })
    }

    /// The start of B's send, for a session that has not been sent the boundary's first request:
    /// the session record is made to say so durably (see [`intent::begin_first_request`]) before
    /// anything is written to the session. Returns the boundary's key, or `None` for a session
    /// that awaits nothing (an ordinary request).
    ///
    /// # Errors
    /// The record could not be made: nothing was written, and the session still awaits the
    /// request.
    pub(super) fn begin_first_request(
        &mut self,
    ) -> Result<Option<IntentKey>, intent::IntentRefusal> {
        let Some(awaiting) = self.unsent.as_ref() else {
            return Ok(None);
        };
        intent::begin_first_request(self.record_dir(), &self.identity.session_id, awaiting)?;
        let mut started = self.unsent.take().expect("checked above");
        started.sent = true;
        let key = started.key.clone();
        self.started = Some(started);
        Ok(Some(key))
    }

    /// Kill-first retirement of the old session at a summary boundary: its input is closed,
    /// its tree is taken, killed and observed again until nothing of it runs (see
    /// [`BridgeSession::retire`]). A pending MCP call is neither answered nor failed. Only
    /// `Ok` lets a new session start; any error leaves the old one possibly alive, and the
    /// session is still reaped when it is dropped.
    ///
    /// # Errors
    /// The session has no bridge left, or see [`RetireError`].
    pub(super) async fn retire_for_boundary(&mut self) -> Result<Retired, RetireError> {
        let Some(bridge) = self.bridge.as_mut() else {
            return Err(RetireError::Unobservable(
                "the session's bridge was already taken".to_owned(),
            ));
        };
        bridge.retire().await
    }

    /// Takes the old tree before anything is signalled, for the boundary record to hold across
    /// a kill (and a restart). A record without the bridge's own process and the namespace init
    /// would prove nothing afterwards, so a tree that cannot be taken whole is refused here, while
    /// the session still runs; a failed look is not remembered, and the next preparation looks
    /// again.
    pub(super) fn take_tree(
        &mut self,
        source: &dyn super::session::ProcSource,
    ) -> Result<super::intent::TreeRecord, super::intent::IntentRefusal> {
        let Some(bridge) = self.bridge.as_mut() else {
            return Err(super::intent::IntentRefusal::TreeUnobservable(
                "the session's bridge was already taken".to_owned(),
            ));
        };
        let (root, init, members) = bridge
            .observe_tree(source)
            .map_err(super::intent::IntentRefusal::TreeUnobservable)?;
        Ok(super::intent::TreeRecord::of(Some((root, init, members))))
    }

    /// What of the session's tree has been seen so far.
    pub(super) fn tree_record(&self) -> super::intent::TreeRecord {
        super::intent::TreeRecord::of(self.bridge.as_ref().and_then(BridgeSession::tree_taken))
    }

    /// Retires the session so that the run's own copy can resume as another role-chain member
    /// (b2 plan P1). Kill-first like [`Self::retire_for_boundary`]; then everything the session
    /// held on disk goes before the next session reuses the run's names: the bridge is dropped
    /// (its relay unlinks its socket) and the scratch directory removed. Doing that here, and not
    /// on the drop task, is what keeps the old relay from unlinking the new session's socket. The
    /// run's copy and binding stay. Returns the count of the confirmed-gone tree, for the run to
    /// keep (see [`hand_over`]).
    ///
    /// # Errors
    /// See [`RetireError`]; the session is then dropped and reaped by its own drop.
    pub(super) async fn retire_for_member_switch(
        mut self: Box<Self>,
    ) -> Result<Option<super::resident::ResidentPermit>, RetireError> {
        self.retire_for_boundary().await?;
        let permit = self.take_permit();
        self.finish_retirement().await;
        Ok(permit)
    }

    /// What follows a confirmed retirement: the bridge is dropped (its relay unlinks its socket)
    /// and the scratch directory removed, here and not on the drop task, so that the old relay
    /// cannot unlink the socket of a session that reuses the names. The run's copy and binding
    /// stay.
    async fn finish_retirement(mut self: Box<Self>) {
        drop(self.bridge.take());
        if let Some(work) = self.work.take() {
            remove_with_retries(&work.0).await;
        }
    }

    /// Reclaims a session that took the run over at a summary boundary and holds no history: it
    /// was not sent its first request (B), or was refused it for certain. The boundary stays
    /// the same: a record of it (`unsent`, with the old tree) is written before anything is
    /// signalled, the tree is killed and observed gone, and the record stays until a new session
    /// of the same boundary takes the run over (see [`intent::settle`]). The binding is not
    /// touched: it names the reclaimed session until then, and nothing resumes from it.
    ///
    /// # Errors
    /// The session is not a boundary's, the record cannot be read or written, the tree cannot be
    /// taken whole, or the tree is not confirmed gone. Nothing is then removed; the session is
    /// dropped and reaped by its own drop, and the record (if written) names what was seen.
    /// Returns the count of the confirmed-gone tree, for the run to keep (see [`hand_over`]).
    pub(super) async fn reclaim_unsent(
        mut self: Box<Self>,
        key: IntentKey,
        source: &dyn ProcSource,
    ) -> Result<Option<super::resident::ResidentPermit>, ReclaimError> {
        let Some(transition) = self
            .transition
            .clone()
            .filter(|transition| transition.method == super::store::Method::HostSummary)
        else {
            return Err(ReclaimError::NotUnsent);
        };
        let run_dir = self.record_dir().clone();
        run_dir.read_intent()?;
        let tree = self.take_tree(source)?;
        let intent = intent::Intent::new(
            &self.identity.run_id,
            &transition.boundary_id,
            key,
            Some((&self.identity.session_id, &[], false)),
            tree,
            true,
        );
        run_dir.write_intent(&intent)?;
        let mut guard = intent::IntentGuard::new(run_dir, intent, false);
        match self.retire_for_boundary().await {
            Ok(_) => guard.old_tree_gone(),
            Err(error) => {
                guard.refresh_tree(self.tree_record());
                return Err(error.into());
            }
        }
        let permit = self.take_permit();
        self.finish_retirement().await;
        Ok(permit)
    }

    /// Stops the session's processes for good but keeps the run's copy, recording that
    /// no core owns it any more: a planned stop of the whole core.
    async fn suspend(mut self) {
        let binding = self.binding(0);
        if let Some(bridge) = self.bridge.take()
            && let Err(error) = bridge.shutdown().await
        {
            tracing::warn!(%error, "the Claude Agent SDK bridge could not be confirmed stopped");
        }
        if let Err(error) = self.record_dir().write(&binding) {
            tracing::warn!(%error, run = %binding.run_id, "the Claude Agent SDK session record could not be released");
        }
    }
}

impl Drop for RunSession {
    fn drop(&mut self) {
        let (Some(bridge), work) = (self.bridge.take(), self.work.take()) else {
            return;
        };
        let run_id = self.identity.run_id.clone();
        let (run_ended, purging) = match take_pending_end(&run_id) {
            Some((end, mark)) => (Some(end), Some(mark)),
            None => (None, None),
        };
        // A candidate that was never adopted takes its own directory with it; the run's
        // directory goes only when the run itself ended.
        let discard = (self.staged_for.is_some() && !self.adopted).then(|| self.run_dir.clone());
        let purge = run_ended.map(|end| {
            (
                self.staged_for
                    .clone()
                    .unwrap_or_else(|| self.run_dir.clone()),
                end,
            )
        });
        // A purge is an end of the run: a request of the run waits for it (see `take`), so that
        // it cannot overtake the purge and have what it writes removed. Its mark was begun with the
        // end taken above.
        // A run that finished naturally keeps its copy when this session is the one that
        // wrote the record, idle and with nothing open: the record on disk is then compared
        // with what this session would write, and released, once its stop is confirmed.
        let keep = (self.keep_copy
            && run_ended == Some(End::Terminal)
            && (self.staged_for.is_none() || self.adopted)
            && self.sdk.is_some()
            && self.pending.is_empty()
            && self.unsent.is_none()
            && self.started.is_none()
            && self.confirmed.is_none())
        .then(|| {
            (
                self.record_dir().clone(),
                self.binding(std::process::id()),
                self.binding(0),
            )
        });
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                // Held from before the task exists, so that an end of the run that looks for
                // stopping sessions (see `end_run_dir`) cannot miss this one.
                let mut retiring = RETIRING.lock().unwrap_or_else(PoisonError::into_inner);
                // Counted for the recovery gate from before the task exists until it has let go
                // of everything the session held (and is removed when the task is aborted).
                let retire_mark = RetireMark::begin(&run_id);
                let retired_run = run_id.clone();
                let task = handle.spawn(async move {
                    let mut bridge = bridge;
                    // The same retirement as at a boundary, so that a session whose earlier
                    // retirement failed is killed again and its tree looked at again. Its
                    // outcome is kept by run for whoever ended the run and asks (see
                    // [`release_runs_confirmed`]).
                    let outcome = match retire_source_override(&retired_run) {
                        Some(source) => bridge.retire_with(&*source, DROP_RETIRE_DEADLINE).await,
                        None => bridge.retire_with(&HostProc, DROP_RETIRE_DEADLINE).await,
                    };
                    if let Err(error) = &outcome {
                        tracing::warn!(%error, "the Claude Agent SDK bridge could not be confirmed stopped");
                    }
                    retirements()
                        .get_or_insert_with(HashMap::new)
                        .entry(retired_run.clone())
                        .or_default()
                        .push(outcome.as_ref().map(|_| ()).map_err(ToString::to_string));
                    // Everything this session held is let go before the run's end is marked
                    // done (`purging`), so that a request that waited for it finds the
                    // resident slot, the relay socket and the scratch directory free.
                    drop(bridge);
                    if let Some(work) = work {
                        remove_with_retries(&work.0).await;
                        drop(work);
                    }
                    if let Some(discard) = discard {
                        remove_with_retries(&discard.0).await;
                    }
                    if let Some((run_dir, mut end)) = purge {
                        let kept = match keep {
                            // The thread was deleted while this task ran: nothing stays.
                            Some(_) if is_deleted(&retired_run) => {
                                end = End::Deleted;
                                false
                            }
                            Some((record_dir, expected, released)) => {
                                outcome.is_ok()
                                    && matches!(record_dir.read_intent(), Ok(None))
                                    && matches!(
                                        record_dir.read(),
                                        Ok(Some(on_disk)) if on_disk == expected
                                    )
                                    && remove_earlier_copies(&record_dir, &expected).await
                                    && copy_holds_no_secret(record_dir.home_of(&expected).config_dir())
                                        .await
                                    && record_dir.write(&released).is_ok()
                            }
                            None => false,
                        };
                        if !kept {
                            reclaim_with_retries(&run_dir, &retired_run, end).await;
                        }
                    }
                    // Before the end is marked done, so that whoever wakes on it finds the run
                    // no longer retiring.
                    drop(retire_mark);
                    drop(purging);
                });
                retiring.retain(|(_, task)| !task.is_finished());
                retiring.push((run_id, task));
            }
            Err(_) => {
                drop(bridge);
                drop(work);
                if let Some(dir) = discard
                    && let Err(error) = dir.remove()
                {
                    tracing::warn!(%error, "could not remove a Claude Agent SDK run directory");
                }
                if let Some((dir, end)) = purge
                    && let Err(error) = end_dir(&dir, &run_id, end)
                {
                    tracing::warn!(%error, "could not end a Claude Agent SDK run directory");
                }
                drop(purging);
            }
        }
    }
}

enum Slot {
    Idle(Box<RunSession>),
    Busy,
    /// The core is stopping for a restart and an owner still holds the run's session (or the
    /// request that had it): the marker can be neither lent nor given back, and only that owner's
    /// [`Reservation`] removes it once the session is handed to its drop.
    Stopping,
}

/// Set (under the table's lock) once a clean stop of the core began: nothing is taken from the
/// table any more. A new core in the same process (tests) resets it in [`install_host_services`].
static RESTART_STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn table() -> MutexGuard<'static, Option<HashMap<String, Slot>>> {
    SESSIONS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Proof that this request owns the run's slot. Dropping it without handing the
/// session back (cancellation, failure) frees the slot.
pub(super) struct Reservation {
    run_id: String,
    armed: bool,
    /// The reservation is a staged candidate's (counted for the recovery gate, see
    /// [`recovery_gate`]).
    candidate: bool,
}

pub(super) enum Taken {
    Session(Box<RunSession>),
    Absent,
}

/// Why a run's slot could not be taken just now.
enum Refusal {
    /// Another request of the same run is still working on its session.
    Busy(String),
    /// The end of the run is being carried out after its stopping sessions (see
    /// [`end_run_dir`]); whatever a request wrote now would be removed by it.
    Ending,
    /// The run's thread was deleted: nothing is started for it again.
    Deleted(String),
    /// The core is stopping for a restart: nothing is taken any more.
    Stopping(String),
}

/// The longest a request waits for the end of its run to be carried out. A safety valve for a
/// stop that never completes: the wait itself is woken by [`ENDING_DONE`], not by this limit.
const END_WAIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Takes the run's slot for a request. A run whose end is still being carried out (the slot was
/// empty and a session of the run was still stopping) is not touched until that is done, so that
/// the end cannot remove what the request writes.
///
/// # Errors
/// Another request of the same run is still working on its session, or the end of the run did not
/// finish within [`END_WAIT_LIMIT`].
pub(super) async fn take(run_id: &str) -> Result<(Reservation, Taken), String> {
    take_as(run_id, None).await
}

/// [`take`] for the request that [`prepare_launch`] marked: the only take the marker lets by, and
/// the one that removes it. A run that has no session slot gives [`Taken::Absent`].
///
/// # Errors
/// As [`take`], and the marker is not the guard's.
pub(super) async fn take_prepared(guard: &PrepareGuard) -> Result<(Reservation, Taken), String> {
    take_as(&guard.run, Some(guard)).await
}

async fn take_as(
    run_id: &str,
    owner: Option<&PrepareGuard>,
) -> Result<(Reservation, Taken), String> {
    remember_runtime();
    let attempt = async {
        loop {
            // Registered before the check, so that an end finishing in between wakes this wait.
            let done = ENDING_DONE.notified();
            tokio::pin!(done);
            done.as_mut().enable();
            match try_take(run_id, owner) {
                Ok(taken) => return Ok(taken),
                Err(
                    Refusal::Busy(message) | Refusal::Deleted(message) | Refusal::Stopping(message),
                ) => return Err(message),
                Err(Refusal::Ending) => done.await,
            }
        }
    };
    tokio::time::timeout(END_WAIT_LIMIT, attempt)
        .await
        .unwrap_or_else(|_| Err(format!("{run_id} is still being ended")))
}

fn try_take(run_id: &str, owner: Option<&PrepareGuard>) -> Result<(Reservation, Taken), Refusal> {
    let mut guard = table();
    if RESTART_STOP.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(Refusal::Stopping(stopping_error(run_id)));
    }
    if is_deleted(run_id) {
        return Err(Refusal::Deleted(deleted_error(run_id)));
    }
    if ending()
        .as_ref()
        .is_some_and(|runs| runs.contains_key(run_id))
    {
        // The marker stays: the owner takes again when the end is done.
        return Err(Refusal::Ending);
    }
    {
        let mut marks = prepared();
        let marked = marks.as_ref().and_then(|marks| marks.get(run_id)).copied();
        match (marked, owner) {
            (Some(id), Some(owner)) if owner.run == run_id && owner.id == id => {
                if let Some(marks) = marks.as_mut() {
                    marks.remove(run_id);
                }
            }
            (None, None) => {}
            _ => {
                return Err(Refusal::Busy(format!(
                    "{run_id} already has a request in flight"
                )));
            }
        }
    }
    let slots = guard.get_or_insert_with(HashMap::new);
    let taken = match slots.remove(run_id) {
        Some(Slot::Busy) => {
            slots.insert(run_id.to_owned(), Slot::Busy);
            return Err(Refusal::Busy(format!(
                "{run_id} already has a request in flight"
            )));
        }
        Some(Slot::Stopping) => {
            slots.insert(run_id.to_owned(), Slot::Stopping);
            return Err(Refusal::Stopping(stopping_error(run_id)));
        }
        Some(Slot::Idle(session)) => Taken::Session(session),
        None => Taken::Absent,
    };
    IN_FLIGHT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    slots.insert(run_id.to_owned(), Slot::Busy);
    Ok((Reservation::armed(run_id.to_owned()), taken))
}

/// The runs that a request is preparing a launch for (see [`prepare_launch`]), with the owner's
/// ID. Not a [`Slot`]: no other code of the hub (the record of a session, a stop, an end) sees it.
/// Locked only while [`table`] is held (table, then this).
static PREPARED: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);
static NEXT_PREPARED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn prepared() -> MutexGuard<'static, Option<HashMap<String, u64>>> {
    PREPARED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The proof that its request owns the run's preparation marker. Dropping it removes the marker
/// if it is still this guard's, so a refused, failed, cancelled or abandoned launch never leaves
/// one, and a stale guard never removes the marker of a later one.
pub(super) struct PrepareGuard {
    run: String,
    id: u64,
}

impl PrepareGuard {
    pub(super) fn run_id(&self) -> &str {
        &self.run
    }
}

impl Drop for PrepareGuard {
    fn drop(&mut self) {
        let _slots = table();
        if let Some(marks) = prepared().as_mut()
            && marks.get(&self.run) == Some(&self.id)
        {
            marks.remove(&self.run);
        }
    }
}

/// Marks `run_id` as being prepared for a launch, in the same locked step that checks it: only a
/// run with no slot (no session, no request, no stop in progress; an end that is being carried
/// out included), that is not deleted, not stopping with the core, not already marked and holding
/// no handed-over place. Every other take of the run is refused ("already has a request in
/// flight") until the guard takes or drops. `None` for any other run: its request takes today's
/// path, a single try.
pub(super) fn prepare_launch(run_id: &str) -> Option<PrepareGuard> {
    let slots = table();
    if RESTART_STOP.load(std::sync::atomic::Ordering::SeqCst) || is_deleted(run_id) {
        return None;
    }
    if slots
        .as_ref()
        .is_some_and(|slots| slots.contains_key(run_id))
        || handed()
            .as_ref()
            .is_some_and(|handed| handed.contains_key(run_id))
    {
        return None;
    }
    let mut marks = prepared();
    let marks = marks.get_or_insert_with(HashMap::new);
    if marks.contains_key(run_id) {
        return None;
    }
    let id = NEXT_PREPARED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    marks.insert(run_id.to_owned(), id);
    Some(PrepareGuard {
        run: run_id.to_owned(),
        id,
    })
}

/// The places that a run keeps for its next launch after its session was stopped with its tree
/// confirmed gone (a member switch, a reclaim of a summary boundary's unsent session), by run.
/// A leaf lock: nothing else is locked while it is held, and a place is never dropped under it
/// (a drop dispatches the resident queue); the order is table, [`PREPARED`], this.
static HANDED: Mutex<Option<HashMap<String, super::resident::ResidentPermit>>> = Mutex::new(None);

fn handed() -> MutexGuard<'static, Option<HashMap<String, super::resident::ResidentPermit>>> {
    HANDED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keeps `permit` for the run's next launch, so that a waiter never takes the place of a run that
/// is only changing its session. Registered under the table's lock and only while the run still
/// holds its slot (`Busy`) and its end has not begun, the checks [`take`] makes and the pending
/// end besides: the step that hands over runs on a task that a cancel only aborts, so it can
/// arrive after the end of the run, and then nothing may outlive the run. A refused permit, and
/// one that this replaces, are dropped after the lock is released.
pub(super) fn hand_over(run_id: &str, permit: super::resident::ResidentPermit) {
    let discarded = {
        let slots = table();
        let holds_slot = slots
            .as_ref()
            .is_some_and(|slots| matches!(slots.get(run_id), Some(Slot::Busy)));
        if holds_slot
            && !RESTART_STOP.load(std::sync::atomic::Ordering::SeqCst)
            && !is_deleted(run_id)
            && !run_end_pending(run_id)
        {
            handed()
                .get_or_insert_with(HashMap::new)
                .insert(run_id.to_owned(), permit)
        } else {
            Some(permit)
        }
    };
    drop(discarded);
}

/// The place handed over for `run_id`, if any.
pub(super) fn take_handed(run_id: &str) -> Option<super::resident::ResidentPermit> {
    handed().as_mut().and_then(|handed| handed.remove(run_id))
}

/// Returns the place handed over for `run_id`, if any.
fn drop_handed(run_id: &str) {
    drop(take_handed(run_id));
}

impl Reservation {
    /// A reservation of the slot `run_id` holds, counted for the recovery gate until it is
    /// dropped. Made only under the table's lock, by whoever puts the slot in the table.
    pub(super) fn armed(run_id: String) -> Self {
        recovery_gate::reserve(&run_id);
        Self {
            run_id,
            armed: true,
            candidate: false,
        }
    }

    /// The reservation now belongs to a staged candidate (once).
    fn mark_candidate(&mut self) {
        if !self.candidate {
            self.candidate = true;
            recovery_gate::mark_candidate(&self.run_id);
        }
    }

    /// Gives the session back. If the run ended while the request ran, the slot is
    /// gone and the session is retired instead of being kept for nobody.
    pub(super) fn put(self, session: Box<RunSession>) {
        self.put_confirmed(session, None);
    }

    /// [`Self::put`], publishing `fork` as the run's fork point if the run is still there. The
    /// slot and the fork point are decided under one lock, as the end of the run takes them.
    pub(super) fn put_confirmed(mut self, session: Box<RunSession>, fork: Option<ForkPoint>) {
        self.armed = false;
        let kept = {
            let mut guard = table();
            let slots = guard.get_or_insert_with(HashMap::new);
            match slots.get(&self.run_id) {
                Some(Slot::Busy) => {
                    slots.insert(self.run_id.clone(), Slot::Idle(session));
                    if let Some(fork) = fork {
                        fork_points()
                            .get_or_insert_with(HashMap::new)
                            .insert(self.run_id.clone(), fork);
                    }
                    None
                }
                Some(Slot::Stopping) => {
                    // The core is stopping: the marker is not turned back into a session. This
                    // reservation keeps owning it until the session is dropped below, and its
                    // own drop then removes the marker and carries out an end that was published.
                    self.armed = true;
                    Some(session)
                }
                _ => Some(session),
            }
        };
        drop(kept);
    }
}

/// A session staged for a summary boundary: started (handshaken, its catalog connected) on
/// its own new SDK session ID and its own private directory, and holding the run's slot, so
/// that no request of the run reaches the old session or a second candidate while it
/// exists. Nothing has been sent to it, and nothing here can send: being staged is not a
/// permission to infer.
///
/// A candidate is disposable. Dropping it (the stage was not carried on, the run ended, the
/// thread was deleted) retires its process tree, then removes its directories; the run's
/// own copy and binding are never touched.
pub struct StagedCandidate {
    // Dropped in this order: the session is already retiring and the record of the boundary is
    // settled before the slot is freed, so that no later request of the run can take the slot
    // while the old record is still being removed.
    session: Box<RunSession>,
    /// The record of the boundary this candidate completes, if it has one.
    intent: Option<super::intent::IntentGuard>,
    /// The boundary's identity for a reclaim, kept on the session once it is adopted.
    key: Option<IntentKey>,
    replaced: Replaced,
    /// Where the boundary came from, which the record and the notice name.
    provenance: Provenance,
    slot: Reservation,
    /// The boundary completes one that stopped the run's earlier session (see
    /// [`RunSession::restaged`]).
    restaged: bool,
    /// The mark of the recovery that staged this candidate, if one did (see [`recovery_gate`]).
    /// The last field on purpose: it is let go of after the session and the slot, so the run is
    /// not recovered again while this candidate's session is still being let go. [`Self::adopt`]
    /// keeps the same order.
    recovery: Option<RecoveryGuard>,
}

/// Where a boundary came from, as the record and the notice name it: the kinds of its facts and,
/// for a restart, the build that stopped the run and the build that restored it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Provenance {
    pub reasons: Vec<String>,
    pub old_build: Option<String>,
    pub new_build: Option<String>,
    /// What a restart found that only a host summary could carry (see `Transition::finding`).
    pub finding: Option<String>,
    /// The fingerprints of the tool catalogs the same restart proved different, when it did
    /// (the digests of both sessions are in the record either way).
    pub old_catalog: Option<String>,
    pub new_catalog: Option<String>,
}

/// What the staging stopped: the session whose place the candidate takes, as far as it is known.
pub(super) struct Replaced {
    pub session_id: Option<String>,
    pub catalog_digest: Option<String>,
    pub event_bus: Option<std::sync::Arc<event_bus::EventBus>>,
    /// The role-chain member the boundary moves the run to, with what it replaced, when the
    /// boundary is a member switch as well as a compaction.
    pub member: Option<MemberMove>,
}

/// What a role-chain member switch replaced at a summary boundary.
pub(super) struct MemberMove {
    /// The member the boundary was staged for; none when the boundary was sent again to the
    /// request's own target after a refusal of B (the target is not named then).
    pub member: Option<String>,
    pub old_model: String,
    pub old_system_digest: String,
}

/// Why a staged candidate could not take the run over.
#[derive(Debug, thiserror::Error)]
#[error("the staged session could not take run {run_id} over: {detail}")]
pub struct AdoptError {
    pub run_id: String,
    pub detail: String,
}

/// Why an unsent candidate could not be reclaimed.
#[derive(Debug, thiserror::Error)]
pub(super) enum ReclaimError {
    #[error("the session is not one that took the run over at a summary boundary")]
    NotUnsent,
    #[error("the boundary record: {0}")]
    Record(#[from] intent::IntentRefusal),
    #[error("the session could not be confirmed stopped: {0}")]
    Stop(#[from] RetireError),
}

/// The boundary a session takes the run over at, and whether another session of it was
/// reclaimed unsent (the ID of that one).
pub(super) struct Takeover<'a> {
    pub boundary_id: &'a str,
    pub checkpoint: &'a str,
    /// Where the boundary came from, as the record and the notice name it.
    pub provenance: &'a Provenance,
    pub key: Option<IntentKey>,
    pub reclaimed: Option<&'a str>,
}

/// Makes `session` the one that holds the run: its binding is written (naming its own
/// directory as the copy), the directories of sessions it retired are removed, and the record of
/// the boundary, if there is one, is settled. The session holds no history, so the first request
/// it is given carries the whole host conversation.
///
/// # Errors
/// The binding could not be saved. The session is then disposable again.
pub(super) fn take_over(
    session: &mut RunSession,
    replaced: &Replaced,
    takeover: Takeover<'_>,
    intent: Option<intent::IntentGuard>,
) -> Result<(), AdoptError> {
    let Takeover {
        boundary_id,
        checkpoint,
        provenance,
        key,
        reclaimed,
    } = takeover;
    let run_id = session.identity.run_id.clone();
    let session_id = session.identity.session_id.clone();
    let moved = replaced.member.as_ref();
    session.transition = Some(super::store::Transition {
        boundary_id: boundary_id.to_owned(),
        method: super::store::Method::HostSummary,
        reasons: {
            let mut reasons = provenance.reasons.clone();
            if moved.is_some() && !reasons.iter().any(|reason| reason == "member") {
                reasons.push("member".to_owned());
            }
            reasons
        },
        old_build: provenance.old_build.clone(),
        new_build: provenance.new_build.clone(),
        old_catalog: provenance.old_catalog.clone(),
        new_catalog: provenance.new_catalog.clone(),
        old_catalog_digest: replaced.catalog_digest.clone().unwrap_or_default(),
        new_catalog_digest: session.identity.catalog_digest.clone(),
        session_id: session_id.clone(),
        host_messages: 0,
        sdk_entries: None,
        member: moved.and_then(|moved| moved.member.clone()),
        old_model: moved.map(|moved| moved.old_model.clone()),
        new_model: moved.map(|_| session.identity.model.clone()),
        old_system_digest: moved.map(|moved| moved.old_system_digest.clone()),
        new_system_digest: moved.map(|_| session.identity.system_digest.clone()),
        replaced: replaced.session_id.clone(),
        checkpoint: Some(checkpoint.to_owned()),
        finding: provenance.finding.clone(),
    });
    // The checkpoint is committed, so a failure from here on leaves the record of the boundary as
    // it is (see `IntentGuard::keep_committed`): the run goes on by completing it.
    let awaiting = match key {
        Some(key) => match session.take_tree(&HostProc) {
            Ok(tree) => Some(intent::Awaiting {
                key,
                tree,
                sent: false,
            }),
            Err(refusal) => {
                if let Some(guard) = intent {
                    guard.keep_committed();
                }
                return Err(AdoptError {
                    run_id,
                    detail: format!(
                        "the new session's processes cannot be recorded, so it is not made the run's: {refusal}"
                    ),
                });
            }
        },
        None => None,
    };
    session.adopted = true;
    session.unsent = awaiting;
    forget_fork_point(&run_id);
    let binding = session.binding(std::process::id());
    if let Err(error) = session.record_dir().write_durable(&binding) {
        // Disposable again: it never held the run.
        session.adopted = false;
        session.unsent = None;
        if let Some(guard) = intent {
            guard.keep_committed();
        }
        return Err(AdoptError {
            run_id,
            detail: format!("the session record could not be saved: {error}"),
        });
    }
    if let Some(own) = session.staged_for.as_ref()
        && let Err(error) = super::client::clear_stage_root(own, Some(&session_id))
    {
        tracing::warn!(%error, run = %run_id, "a retired session's directory could not be removed");
    }
    // The binding names the session: the boundary is complete, and its record is not needed to
    // keep the run from a launch on the old session.
    if let Some(intent) = intent {
        intent.settle_adopted();
    }
    clear_refused_attempt(&run_id);
    if let Some(bus) = replaced.event_bus.as_ref() {
        let carried = match moved {
            None => carried_clause(
                provenance,
                replaced.catalog_digest.as_deref(),
                &session.identity.catalog_digest,
            ),
            Some(moved) => format!(
                "the run moved to {} (model {} -> {}, instructions {} -> {}); the tool catalog is unchanged",
                moved.member.as_ref().map_or_else(
                    || "the next member".to_owned(),
                    |member| format!("member {member}")
                ),
                moved.old_model,
                session.identity.model,
                moved.old_system_digest,
                session.identity.system_digest
            ),
        };
        let how = match reclaimed {
            None => format!(
                "session {} replaced by {session_id}; the history was replaced once by host checkpoint {checkpoint}",
                replaced.session_id.as_deref().unwrap_or("none"),
            ),
            Some(reclaimed) => format!(
                "session {reclaimed} was reclaimed before it received its first request, and session {session_id} took the run over from the same host checkpoint {checkpoint} (nothing was summarized again; it replaced {})",
                replaced.session_id.as_deref().unwrap_or("none"),
            ),
        };
        bus.emit(event_bus::Event::new(event_bus::DiagnosticEvent {
            source: "providers.claude_agent_sdk".into(),
            severity: event_bus::DiagnosticSeverity::Info,
            code: event_bus::event::diagnostic_codes::PROVIDER_SESSION_BOUNDARY.into(),
            detail: format!(
                "boundary {boundary_id} of {run_id} ({}{}): {how}; {carried}; the new session's copy is {}",
                provenance.reasons.join("+"),
                provenance
                    .finding
                    .as_ref()
                    .map_or_else(String::new, |finding| format!(", {finding}")),
                session.run_dir.0.display(),
            ),
            run_id: Some(run_id.clone()),
            thread_id: None,
            call_id: None,
        }));
    }
    Ok(())
}

impl StagedCandidate {
    pub(super) fn new(
        session: Box<RunSession>,
        mut slot: Reservation,
        replaced: Replaced,
        mut intent: Option<super::intent::IntentGuard>,
        key: Option<IntentKey>,
        provenance: Provenance,
        restaged: bool,
    ) -> Self {
        slot.mark_candidate();
        // The candidate is handed on from here: whatever becomes of it, a staged mark of a
        // finished run's continuation stays (see `IntentGuard::arm`).
        if let Some(guard) = intent.as_mut() {
            guard.arm();
        }
        Self {
            session,
            slot,
            replaced,
            intent,
            key,
            provenance,
            restaged,
            recovery: None,
        }
    }

    /// The candidate holds the mark of the recovery that staged it until it is adopted or dropped.
    pub(super) fn with_recovery(mut self, recovery: RecoveryGuard) -> Self {
        self.recovery = Some(recovery);
        self
    }

    /// Makes the candidate the session of its run once the host has committed the checkpoint
    /// of `boundary_id`: the run's binding (in its own directory) names the candidate's
    /// directory as the copy it vouches for, with the transition that records which session it
    /// replaced and from which checkpoint. The candidate then waits in the run's slot for
    /// the first request the host allows (it holds no history, so that request carries the
    /// whole host conversation). Nothing is sent here.
    ///
    /// # Errors
    /// The binding could not be saved. The candidate is then dropped (its processes retired,
    /// its directory removed) and the run's earlier copy is left as it was.
    pub fn adopt(mut self, boundary_id: &str, checkpoint: &str) -> Result<(), AdoptError> {
        // Bound before anything else, so that it is let go of last: after the session and the
        // slot, however this returns (`take_over` can fail).
        let recovery = self.recovery.take();
        let Self {
            mut session,
            slot,
            replaced,
            intent,
            key,
            provenance,
            restaged,
            recovery: _,
        } = self;
        take_over(
            &mut session,
            &replaced,
            Takeover {
                boundary_id,
                checkpoint,
                provenance: &provenance,
                key,
                reclaimed: None,
            },
            intent,
        )?;
        session.restaged = restaged;
        slot.put(session);
        drop(recovery);
        Ok(())
    }

    /// The SDK session ID of the candidate; never the ID of the run's own session.
    pub fn session_id(&self) -> &str {
        &self.session.identity.session_id
    }

    /// The candidate's private directory (its own transcript copy lives under `config/`).
    pub fn dir(&self) -> &Path {
        &self.session.run_dir.0
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // Last, so a session dropped by the same request is already retiring.
        let _decrement = Decrement;
        if self.armed {
            let mut guard = table();
            if let Some(slots) = guard.as_mut()
                && matches!(slots.get(&self.run_id), Some(Slot::Busy | Slot::Stopping))
            {
                slots.remove(&self.run_id);
            }
            // The end is marked while the table is still held, so that no request of the run
            // takes the slot between its release and the end being carried out.
            let pending = take_pending_end(&self.run_id);
            drop(guard);
            // The run ended while this request had no session left to carry that out.
            if let Some((end, mark)) = pending {
                end_run_dir(&self.run_id, end, mark);
            }
        }
        recovery_gate::unreserve(&self.run_id, self.candidate);
    }
}

/// Ends the run's directory when no session of the run holds the slot. A session of the run
/// that was dropped a moment ago (a staged candidate whose adoption failed, a request that was
/// abandoned) may still be stopping its processes on its drop task; they can still write into
/// the directories being removed, so one removal then fails part way and leaves the transcript
/// copy and the scratch directories behind with nobody to retry. The directory is ended after
/// those tasks are done (and, as on the drop task, tried again for a helper that was only just
/// stopped); [`wait_retired`] waits for it. With none stopping, it is ended here and now.
fn end_run_dir(run_id: &str, end: End, mark: EndingMark) {
    let Some(host) = host_services() else {
        return;
    };
    let dir = host.run_dir(run_id);
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let mut retiring = RETIRING.lock().unwrap_or_else(PoisonError::into_inner);
        let (stopping, others): (Vec<_>, Vec<_>) = std::mem::take(&mut *retiring)
            .into_iter()
            .partition(|(run, task)| run == run_id && !task.is_finished());
        *retiring = others;
        if !stopping.is_empty() {
            // Registered while `retiring` is held, and the end is marked (`mark`) from before the
            // run's end was published: no request of the run can slip in before the end is done.
            let held_run = run_id.to_owned();
            let task = handle.spawn(async move {
                let _mark = mark;
                for (_, task) in stopping {
                    let _ = task.await;
                }
                reclaim_with_retries(&dir, &held_run, end).await;
            });
            retiring.push((run_id.to_owned(), task));
            return;
        }
    }
    if let Err(error) = end_dir(&dir, run_id, end) {
        tracing::warn!(%error, run = run_id, "could not end a Claude Agent SDK run directory");
    }
    drop(mark);
}

/// The run reached a terminal phase: end its session and Claude Code process group, and remove
/// its transcript copy and binding, except the records of a summary boundary that is not
/// finished (see [`RunDir::reclaim`]): the run can be continued under the same ID, and its
/// next request settles that boundary from them as a restart would: completes it, or, when a
/// first request had started and its outcome is unknown, is refused and sends nothing again.
/// Safe for a run that never used the SDK. For a run that only stopped for a restart, nothing
/// calls this: its copy stays so that it can be resumed.
pub fn release_run(run_id: &str) {
    end_run(run_id, End::Terminal, false);
}

/// The run reached a terminal phase that its parent may ask about again (a child that finished
/// naturally): as [`release_run`], except that the idle session's own transcript copy and a
/// binding that releases it stay, so that the next request of the run resumes the same SDK
/// session as after a restart. Its processes, resident slot and scratch directories always go.
/// The copy is kept only when the session's stop is confirmed and the record on disk is the one
/// the session wrote; otherwise, and for a run with no idle session, this is [`release_run`].
/// A later [`release_run`] or [`forget_run`] ends the copy as usual.
pub fn finish_run(run_id: &str) {
    end_run(run_id, End::Terminal, true);
}

/// Acknowledge B only after the host committed a snapshot that includes the SDK
/// answer. An interrupted snapshot can end before the answer, even when the SDK
/// has already saved its transcript position.
pub fn acknowledge_first_response(
    run_id: &str,
    saved_history: impl FnOnce() -> Vec<crate::Message>,
) {
    let mut slots = table();
    let Some(Slot::Idle(session)) = slots.as_mut().and_then(|slots| slots.get_mut(run_id)) else {
        return;
    };
    if session.started.is_none() {
        return;
    }
    let history = saved_history();
    let conversation: Vec<_> = history
        .iter()
        .filter(|m| m.role != crate::Role::System)
        .collect();
    let mut binding = session.binding(std::process::id());
    if !binding.has_first_response(&conversation) {
        return;
    }
    binding.awaiting = None;
    match session.record_dir().write(&binding) {
        Ok(()) => session.started = None,
        Err(error) => {
            tracing::warn!(%run_id, %error, "could not acknowledge the saved first Claude Agent SDK response")
        }
    }
}

/// The runtime's record of the tool catalog a request it sent was made with, for
/// [`attach_catalog_evidence`]. The runtime owns what `body` means; the provider only keeps it
/// next to the session's record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEvidenceInput {
    /// [`crate::provider::claude_agent_sdk::effective_catalog_digest`] of the catalog sent.
    pub catalog_digest: String,
    /// What the body was made under; the same key needs no new evidence.
    pub key: String,
    pub body: serde_json::Value,
}

/// What [`attach_catalog_evidence`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceAttached {
    /// The record now holds the evidence.
    Saved,
    /// The run has no idle session that was sent that catalog and wants this evidence: nothing
    /// was written.
    NotWanted,
    /// A credential was found in the evidence: none is kept, an earlier one is gone, and the
    /// session records none from now on.
    Credential,
    /// The record could not be written: the session's evidence is what it was.
    NotSaved,
}

/// What a stopped core's record of `run_id` holds as catalog evidence, for a runtime that
/// restores the run without an activation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedCatalogEvidence {
    /// A digest of the whole record the evidence was read from: handed back with the claim
    /// derived from it, so that the claim holds only for that record.
    pub token: String,
    /// The effective catalog digest of the session the record names (and of the evidence).
    pub catalog_digest: String,
    pub key: String,
    pub body: serde_json::Value,
}

/// Whether the idle session of `run_id` was sent the catalog `catalog_digest` and wants evidence
/// made under `key` for it. Looked at between requests of the run.
#[must_use]
pub fn catalog_evidence_wanted(run_id: &str, catalog_digest: &str, key: &str) -> bool {
    let mut slots = table();
    let Some(Slot::Idle(session)) = slots.as_mut().and_then(|slots| slots.get_mut(run_id)) else {
        return false;
    };
    session.wants_evidence(catalog_digest, key)
}

/// The runtime that sent a request of `run_id` and had it answered hands in its record of the
/// catalog the request carried. It is written into the run's record only for the live session
/// that was sent that catalog, so a session that was opened from an older record never holds
/// evidence it did not make. A credential in the evidence is never written.
#[must_use]
pub fn attach_catalog_evidence(run_id: &str, input: CatalogEvidenceInput) -> EvidenceAttached {
    let evidence = super::store::CatalogEvidence {
        catalog_digest: input.catalog_digest,
        key: input.key,
        body: input.body,
    };
    // The check runs before the table is locked, and what it found is acted on under the lock,
    // once the session is known to want this evidence.
    let credential = evidence_holds_credential(&evidence);
    let mut slots = table();
    let Some(Slot::Idle(session)) = slots.as_mut().and_then(|slots| slots.get_mut(run_id)) else {
        return EvidenceAttached::NotWanted;
    };
    if !session.wants_evidence(&evidence.catalog_digest, &evidence.key) {
        return EvidenceAttached::NotWanted;
    }
    if credential {
        session.evidence = None;
        session.evidence_blocked = true;
        let binding = session.binding(std::process::id());
        if let Err(error) = session.record_dir().write(&binding) {
            tracing::warn!(%run_id, %error, "could not drop the catalog evidence of a Claude Agent SDK session record");
        }
        tracing::warn!(%run_id, "the catalog evidence held a credential: none is recorded for this session");
        return EvidenceAttached::Credential;
    }
    #[cfg(feature = "live-test-endpoints")]
    if super::catalog_evidence_save_fails() {
        return EvidenceAttached::NotSaved;
    }
    let mut binding = session.binding(std::process::id());
    binding.catalog_evidence = Some(evidence.clone());
    match session.record_dir().write(&binding) {
        Ok(()) => {
            session.evidence = Some(evidence);
            EvidenceAttached::Saved
        }
        Err(error) => {
            tracing::warn!(%run_id, %error, "could not record the catalog evidence of a Claude Agent SDK session");
            EvidenceAttached::NotSaved
        }
    }
}

/// Whether anything of `evidence` is a credential, by the check a saved run's record is held to.
fn evidence_holds_credential(evidence: &super::store::CatalogEvidence) -> bool {
    let mut value = serde_json::to_value(evidence).unwrap_or(serde_json::Value::Null);
    secret_guard::SecretRedactor::from_env().redact_json(&mut value) != 0
}

/// The catalog evidence a stopped core left in the record of `run_id`, when the record is that
/// of a confirmed turn: a confirmed SDK position, no unanswered call, no boundary or turn
/// outstanding, and the evidence made for the very catalog the record names. `None` for
/// anything else, a record that cannot be read included (the request itself judges it). Nothing
/// is changed.
///
/// # Errors
/// The host services are not installed.
pub fn saved_catalog_evidence(run_id: &str) -> Result<Option<SavedCatalogEvidence>, String> {
    let host = host_services().ok_or_else(|| {
        "the core has not installed its process ledger and session directory".to_owned()
    })?;
    let Ok(Some(binding)) = host.run_dir(run_id).read() else {
        return Ok(None);
    };
    let confirmed = binding.sdk.is_some()
        && binding.pending.is_empty()
        && binding.awaiting.is_none()
        && binding.in_flight.is_none();
    let Some(evidence) = binding
        .catalog_evidence
        .clone()
        .filter(|evidence| confirmed && evidence.catalog_digest == binding.catalog_digest)
    else {
        return Ok(None);
    };
    Ok(Some(SavedCatalogEvidence {
        token: binding.token(),
        catalog_digest: evidence.catalog_digest,
        key: evidence.key,
        body: evidence.body,
    }))
}

/// The run's thread was deleted: as [`release_run`], and nothing of the run stays. Nothing is
/// started for the run again, and a caller that is on no runtime returns only when the run's
/// stopping sessions are gone and its directories removed.
pub fn forget_run(run_id: &str) {
    super::billing::forget(run_id);
    super::stop::hold::forget(run_id);
    keep_record(run_id, false);
    {
        // Under the auxiliary table, as a request registers in it: one that registered before
        // is withdrawn below, and one that comes after finds the run deleted.
        let registered = auxiliary_requests();
        deleted()
            .get_or_insert_with(std::collections::HashSet::new)
            .insert(run_id.to_owned());
        drop(registered);
    }
    end_run(run_id, End::Deleted, false);
}

fn end_run(run_id: &str, end: End, keep: bool) {
    // Outside any runtime (the thread retention worker deletes threads there), the run's own
    // runtime carries out the stops, and this call waits for them: the end is then done when it
    // returns, and not left for a task nobody on this thread can wait for.
    let outside = tokio::runtime::Handle::try_current().is_err();
    let handle = if outside { remembered_runtime() } else { None };
    let _entered = handle.as_ref().map(tokio::runtime::Handle::enter);
    // Held from before anything of the run is released, so that no request takes its slot in a
    // gap of the end.
    let mark = EndingMark::begin(run_id);
    withdraw_auxiliary(run_id);
    clear_refused_attempt(run_id);
    end_launch(run_id);
    // Marked before the slot is taken, so that a request that finishes in between and
    // finds no slot retires its session with the copy. A deletion is never weakened by a
    // terminal mark that came first.
    ended()
        .get_or_insert_with(HashMap::new)
        .entry(run_id.to_owned())
        .and_modify(|marked| {
            if end == End::Deleted {
                *marked = End::Deleted;
            }
        })
        .or_insert(end);
    let handed_place;
    let (slot, stopping) = {
        let mut guard = table();
        // Removed with the slot, under its lock: a session put back after this finds no slot
        // and publishes nothing, and a fork that began before this is withdrawn below.
        forget_fork_point(run_id);
        // The place the run kept for its next launch goes with it, in the same step, so that a
        // hand-over that comes after finds the end and is refused (see [`hand_over`]).
        handed_place = handed().as_mut().and_then(|handed| handed.remove(run_id));
        let slots = guard.as_mut();
        // A stop of the core still has an owner for this run: its marker stays (no end of the
        // directory runs before the owner is done) and the end waits in `ENDED` for the owner's
        // session or reservation, whichever is dropped last.
        if slots
            .as_ref()
            .is_some_and(|slots| matches!(slots.get(run_id), Some(Slot::Stopping)))
        {
            (None, true)
        } else {
            let mut slot = slots.and_then(|slots| slots.remove(run_id));
            // Only an idle session can keep its copy; a busy one is not here, and the
            // request that holds it ends the run as `release_run` does.
            if keep && let Some(Slot::Idle(session)) = slot.as_mut() {
                session.keep_copy = true;
            }
            (slot, false)
        }
    };
    withdraw_auxiliary(run_id);
    drop(handed_place);
    if slot.is_some() || stopping {
        // The session's own drop ends the copy once its processes are confirmed gone; it marks
        // the end itself, before `mark` is let go.
        drop(slot);
        drop(mark);
    } else {
        let marked = ended()
            .as_mut()
            .and_then(|ended| ended.remove(run_id))
            .unwrap_or(end);
        end_run_dir(run_id, marked, mark);
    }
    if handle.is_some() {
        wait_run_stopped(run_id);
    }
}

/// Waits on this thread for the stopping sessions and pending ends of `run_id` that run on
/// the runtime, for at most [`END_WAIT_LIMIT`]. What is not done by then stays registered, so
/// [`wait_retired`] and the requests of the run (see [`take`]) still wait for it.
fn wait_run_stopped(run_id: &str) {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = std::task::Waker::from(std::sync::Arc::new(Unpark(std::thread::current())));
    let mut cx = std::task::Context::from_waker(&waker);
    let deadline = std::time::Instant::now() + END_WAIT_LIMIT;
    // Taken and put back under one lock, so that another run's end never misses its own tasks.
    let mine = {
        let mut retiring = RETIRING.lock().unwrap_or_else(PoisonError::into_inner);
        let (mine, others): (Vec<_>, Vec<_>) = std::mem::take(&mut *retiring)
            .into_iter()
            .partition(|(run, _)| run == run_id);
        *retiring = others;
        mine
    };
    let mut unfinished = Vec::new();
    let mut cancelled = false;
    for (run, mut task) in mine {
        loop {
            match std::future::Future::poll(std::pin::Pin::new(&mut task), &mut cx) {
                std::task::Poll::Ready(outcome) => {
                    cancelled |= outcome.is_err_and(|error| error.is_cancelled());
                    break;
                }
                std::task::Poll::Pending => {}
            }
            #[cfg(test)]
            tests::DELETION_WAITING.notify_one();
            let now = std::time::Instant::now();
            if now >= deadline {
                tracing::warn!(run = run_id, "a Claude Agent SDK run is still being ended");
                unfinished.push((run, task));
                break;
            }
            std::thread::park_timeout(deadline - now);
        }
    }
    RETIRING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .extend(unfinished);
    // A task that was cancelled never ended the directory: its runtime stopped. A deleted run is
    // asked for nothing again, so its directory can be ended here without taking anything from a
    // request of the run.
    if cancelled
        && is_deleted(run_id)
        && !holds_stopping_marker(run_id)
        && let Some(host) = host_services()
        && let Err(error) = host.run_dir(run_id).reclaim(End::Deleted)
    {
        tracing::warn!(%error, run = run_id, "could not end a Claude Agent SDK run directory");
    }
}

/// Where a run's held rejection may be released: the profile and the model its session runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldTarget {
    pub profile: String,
    pub model: String,
}

/// The tool batch the run's session holds (see `rejection.rs`), as the runtime records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldView {
    pub target: HeldTarget,
    pub calls: Vec<super::rejection::HeldCall>,
}

impl HeldView {
    /// The messages the host records for the rejected calls: the only ones the release accepts.
    #[must_use]
    pub fn result_messages(&self) -> Vec<crate::Message> {
        super::rejection::result_messages(&self.calls)
    }
}

/// Runs `look` on the session of `run_id` while it is idle (no request of the run works on it).
fn with_idle_session<T>(run_id: &str, look: impl FnOnce(&mut RunSession) -> T) -> Option<T> {
    match table().as_mut()?.get_mut(run_id)? {
        Slot::Idle(session) => Some(look(session)),
        Slot::Busy | Slot::Stopping => None,
    }
}

/// The destination a release of the run's held rejection is for, when its session holds one.
#[must_use]
pub fn held_target(run_id: &str) -> Option<HeldTarget> {
    with_idle_session(run_id, |session| {
        session.held.as_ref().map(|_| HeldTarget {
            profile: session.identity.profile.clone(),
            model: session.identity.model.clone(),
        })
    })
    .flatten()
}

/// The tool batch the run's session holds, taken from nothing but the session itself.
#[must_use]
pub fn held_rejection(run_id: &str) -> Option<HeldView> {
    with_idle_session(run_id, |session| {
        let held = session.held.as_ref()?;
        Some(HeldView {
            target: HeldTarget {
                profile: session.identity.profile.clone(),
                model: session.identity.model.clone(),
            },
            calls: held.calls.clone(),
        })
    })
    .flatten()
}

/// Arms the release of the run's held rejection with the runtime's `fence`, once: `true` only
/// when the session is idle, holds a rejection and has no fence yet.
#[must_use]
pub fn arm_release(run_id: &str, fence: crate::sdk_boundary::ReleaseFence) -> bool {
    with_idle_session(run_id, |session| match session.held.as_mut() {
        Some(held) if held.fence.is_none() => {
            held.fence = Some(fence);
            true
        }
        _ => false,
    })
    .unwrap_or(false)
}

/// What [`close_unsent_boundary`] closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedBoundary {
    pub boundary_id: String,
    pub checkpoint: String,
    /// The session that was reclaimed unsent, when a live one was.
    pub reclaimed: Option<String>,
}

/// Why a run's unsent boundary could not be closed. Nothing is removed in either case.
#[derive(Debug, thiserror::Error)]
pub enum CloseError {
    #[error("{run_id} has a request in flight on its SDK session")]
    Busy { run_id: String },
    #[error(
        "the first request of the summary boundary (checkpoint {checkpoint}) of {run_id} had started, but its answer is not confirmed in host history: it is not sent again, and the run does not move on"
    )]
    FirstRequestUnknown { run_id: String, checkpoint: String },
    #[error("the SDK boundary of {run_id} could not be closed: {source}")]
    Failed {
        run_id: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

/// The next request of the run goes to a destination that is not the SDK backend (summary
/// boundaries of ADR 0048 b2): a session that took the run over at a boundary and has not been
/// sent its first request is reclaimed, and the boundary's record is closed with the run's SDK
/// session record, so nothing of the SDK stays that could later be mistaken for the run's own
/// copy. `None` when the run holds no such boundary. A session that holds history is not touched.
///
/// # Errors
/// See [`CloseError`].
pub async fn close_unsent_boundary(run_id: &str) -> Result<Option<ClosedBoundary>, CloseError> {
    let Some(host) = host_services() else {
        return Ok(None);
    };
    let failed = |source: Box<dyn std::error::Error + Send + Sync>| CloseError::Failed {
        run_id: run_id.to_owned(),
        source,
    };
    let (reservation, taken) = take(run_id).await.map_err(|_| CloseError::Busy {
        run_id: run_id.to_owned(),
    })?;
    // The request goes to a destination that is not the SDK: the place the run kept for its
    // next SDK launch is returned. Only after the take: a request that is in flight holds it.
    drop_handed(run_id);
    let mut reclaimed = None;
    if let Taken::Session(session) = taken {
        if let Some(started) = session.started.as_ref() {
            let checkpoint = started.key.checkpoint.clone();
            reservation.put(session);
            return Err(CloseError::FirstRequestUnknown {
                run_id: run_id.to_owned(),
                checkpoint,
            });
        }
        let Some(key) = session.unsent.as_ref().map(|awaiting| awaiting.key.clone()) else {
            reservation.put(session);
            return Ok(None);
        };
        reclaimed = Some(session.identity.session_id.clone());
        session
            .reclaim_unsent(key, &HostProc)
            .await
            .map_err(|error| failed(Box::new(error)))?;
    }
    let closed =
        intent::close_unsent(&host.run_dir(run_id), &HostProc).map_err(|error| match error {
            intent::IntentRefusal::FirstRequestUnknown { checkpoint, .. } => {
                CloseError::FirstRequestUnknown {
                    run_id: run_id.to_owned(),
                    checkpoint,
                }
            }
            other => failed(Box::new(other)),
        })?;
    drop(reservation);
    Ok(closed.map(|intent| ClosedBoundary {
        boundary_id: intent.boundary_id,
        checkpoint: intent.key.checkpoint,
        reclaimed,
    }))
}

/// A planned stop of the whole core: every idle session's processes end gracefully,
/// every run's copy and binding stay, and the bindings record that this core no
/// longer owns them. A session in the middle of a step is left to its request.
pub async fn suspend_all() {
    let idle: Vec<RunSession> = {
        let mut guard = table();
        let Some(slots) = guard.as_mut() else {
            return;
        };
        let ids: Vec<String> = slots
            .iter()
            .filter(|(_, slot)| matches!(slot, Slot::Idle(_)))
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| match slots.remove(&id) {
                Some(Slot::Idle(session)) => Some(*session),
                _ => None,
            })
            .collect()
    };
    for session in idle {
        session.suspend().await;
    }
}

/// [`suspend_all`], and then returns only when the tree each suspended session recorded is
/// confirmed gone from the process table: a restart summary is judged against that table at its
/// stage, and a tree whose last processes are still being reaped would be seen running. Tests
/// only.
///
/// The wait polls the process table, which is what the judgement itself reads: a process that
/// has exited has no way to tell this code so, and the reap of a tree's last members is not an
/// event this crate can subscribe to.
#[cfg(feature = "live-test-endpoints")]
pub async fn suspend_all_confirmed_for_tests() {
    let runs: Vec<String> = table()
        .as_ref()
        .map(|slots| {
            slots
                .iter()
                .filter(|(_, slot)| matches!(slot, Slot::Idle(_)))
                .map(|(id, _)| id.clone())
                .collect()
        })
        .unwrap_or_default();
    suspend_all().await;
    let Some(host) = host_services() else {
        return;
    };
    for run in runs {
        let dir = host.run_dir(&run);
        while matches!(
            super::stop::judge(&dir, &run, &HostProc),
            Err(refusal) if refusal.cause() == super::stop::StopCause::StillRunning
        ) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }
}

/// Waits until every session ended by [`release_run`] is confirmed stopped and its
/// directory is removed. For a graceful core stop and for tests: a terminal run
/// returns before its process group is confirmed gone.
pub async fn wait_retired() {
    // A request abandoned by the end of its run (up to 30 s) is dropped on its own
    // task; its session starts retiring only then.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while IN_FLIGHT.load(std::sync::atomic::Ordering::SeqCst) > 0
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let tasks = std::mem::take(&mut *RETIRING.lock().unwrap_or_else(PoisonError::into_inner));
    for (_, task) in tasks {
        let _ = task.await;
    }
}

struct Decrement;

impl Drop for Decrement {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Number of runs that currently hold a session (or a request on one).
pub fn live_sessions() -> usize {
    table().as_ref().map_or(0, HashMap::len)
}

/// Removes the session directories of processes that are gone (a crash or a kill).
/// Sessions cannot be resumed in this build, so each such copy is garbage. A
/// directory whose process is still alive is another core and is left alone.
fn sweep_stale_sessions(base: &Path) -> std::io::Result<usize> {
    let entries = match std::fs::read_dir(base) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let own = std::process::id().to_string();
    let mut removed = 0;
    let mut first_error = None;
    for entry in entries {
        let path = entry?.path();
        let name = path.file_name().and_then(|name| name.to_str());
        // Only per-process scratch directories are named by a pid; `runs` holds the
        // persistent copies of runs that may still be resumed.
        if !name.is_some_and(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit())) {
            continue;
        }
        let alive = name.is_some_and(|name| {
            name != own && name.parse().is_ok_and(super::alive::process_exists)
        });
        if alive {
            continue;
        }
        let result = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match result {
            Ok(()) => removed += 1,
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    first_error.map_or(Ok(removed), Err)
}

/// For the tests of other modules that read or replace the process-wide host services: they take
/// turns with this module's own, which replace them.
#[cfg(test)]
pub(super) async fn host_turn() -> tokio::sync::MutexGuard<'static, ()> {
    tests::ONE_AT_A_TIME.lock().await
}

/// Installs the host services over a temporary directory, once for the test process.
#[cfg(test)]
pub(super) fn install_test_base() {
    tests::install_base();
}

/// The retirement outcomes noted for `run_id`, and a way to note one (a hold must never touch
/// them).
#[cfg(test)]
pub(super) fn retirement_outcomes_for_tests(run_id: &str) -> Vec<Result<(), String>> {
    retirements()
        .as_ref()
        .and_then(|noted| noted.get(run_id).cloned())
        .unwrap_or_default()
}

#[cfg(test)]
pub(super) fn note_retirement_for_tests(run_id: &str, outcome: Result<(), String>) {
    retirements()
        .get_or_insert_with(HashMap::new)
        .entry(run_id.to_owned())
        .or_default()
        .push(outcome);
}

#[cfg(test)]
mod tests {
    use super::super::resident::{self, ResidentPermit};
    use super::*;

    // Given: a summary boundary's provenance with and without fingerprints, and an old catalog
    //        digest that is well-formed, malformed, or the new one
    // When: the notice clause for the carried catalog is made
    // Then: only a differing well-formed digest with no fingerprints is named by the digests;
    //       fingerprints and an unchanged or unidentifiable catalog read as before
    #[test]
    fn a_notice_names_the_digests_of_a_catalog_nothing_proved_different() {
        let old = super::super::convert::digest(&["old"]);
        let new = super::super::convert::digest(&["new"]);
        let plain = Provenance::default();
        let proven = Provenance {
            old_catalog: Some("fp-old".into()),
            new_catalog: Some("fp-new".into()),
            ..Provenance::default()
        };
        assert_eq!(
            carried_clause(&plain, Some(&old), &new),
            format!(
                "instructions and settings are unchanged; the tool catalog is the current one (catalog digest {old} -> {new})"
            )
        );
        assert_eq!(
            carried_clause(&proven, Some(&old), &new),
            "instructions and settings are unchanged; the tool catalog is the current one (fingerprint fp-old -> fp-new)"
        );
        let unchanged = "instructions, tool catalog and settings are unchanged";
        for (provenance, saved) in [
            (&plain, Some(old.as_str())),
            (&plain, Some("not-a-digest")),
            (&plain, Some("")),
            (&plain, None),
        ] {
            let new = if saved == Some(old.as_str()) {
                &old
            } else {
                &new
            };
            assert_eq!(carried_clause(provenance, saved, new), unchanged);
        }
    }

    // Given: a run whose refused attempt was noted, and another run
    // When: the note is read, replaced by a later one, and cleared
    // Then: it is per run, the later session wins and a clear removes only that run's
    #[test]
    fn a_refused_attempt_is_noted_per_run_and_cleared() {
        let refused = |session: &str, batch: &[&str]| Refused {
            session_id: session.to_owned(),
            profile: "profile".to_owned(),
            account: "account".to_owned(),
            base: SdkPosition::default(),
            received: Vec::new(),
            open_batch: batch.iter().map(|call| (*call).to_owned()).collect(),
        };
        let (a, b) = ("refused-run-a", "refused-run-b");
        assert_eq!(refused_attempt(a), None);
        note_refused_attempt(a, refused("s1", &[]));
        note_refused_attempt(b, refused("t1", &["c1"]));
        assert_eq!(refused_attempt(a), Some(refused("s1", &[])));
        note_refused_attempt(a, refused("s2", &["c2"]));
        assert_eq!(refused_attempt(a), Some(refused("s2", &["c2"])));
        clear_refused_attempt(a);
        assert_eq!(refused_attempt(a), None);
        assert_eq!(refused_attempt(b), Some(refused("t1", &["c1"])));
        clear_refused_attempt(b);
    }

    // Given: a noted refused attempt
    // When: the run ends
    // Then: the note is gone with it
    #[test]
    fn the_end_of_a_run_removes_its_refused_attempt() {
        let run = "refused-run-ended";
        note_refused_attempt(
            run,
            Refused {
                session_id: "s1".to_owned(),
                profile: "profile".to_owned(),
                account: "account".to_owned(),
                base: SdkPosition::default(),
                received: Vec::new(),
                open_batch: Vec::new(),
            },
        );
        end_run(run, End::Terminal, false);
        assert_eq!(refused_attempt(run), None);
    }

    #[test]
    fn a_dead_cores_session_copies_are_removed_and_a_live_one_is_left() {
        let base = tempfile::tempdir().unwrap();
        // pid 0 is never a process; the parent of this test process is alive.
        let dead = base.path().join("4294967295");
        let alive = base
            .path()
            .join(std::os::unix::process::parent_id().to_string());
        let own = base.path().join(std::process::id().to_string());
        for dir in [&dead, &alive, &own] {
            std::fs::create_dir_all(dir.join("session")).unwrap();
        }
        let runs = base.path().join("runs").join("a-run");
        std::fs::create_dir_all(&runs).unwrap();
        assert_eq!(sweep_stale_sessions(base.path()).unwrap(), 2);
        assert!(runs.exists(), "the persistent copies of runs are not swept");
        assert!(!dead.exists(), "a dead process's copy is garbage");
        assert!(
            !own.exists(),
            "this pid's directory is from an earlier incarnation"
        );
        assert!(
            alive.exists(),
            "a live core's copies are not ours to remove"
        );
        assert_eq!(
            sweep_stale_sessions(&base.path().join("absent")).unwrap(),
            0
        );
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    // Given: a run that holds a boundary record (`intent.json`), a transcript copy and a staged
    //        candidate whose session was just dropped and is still stopping: its helper writes
    //        into the candidate's directory once more after the run has ended
    // When: the run ends as a terminal run while the candidate is still stopping, then the
    //       candidate's stop completes
    // Then: nothing but the boundary record is left once the retirements are waited for: the end
    //       of the run came after the candidate was done, not before
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_that_ends_while_its_candidate_is_still_stopping_is_ended_after_it() {
        let _turn = ONE_AT_A_TIME.lock().await;
        let run_id = "run-ends-while-a-candidate-stops";
        let (run, finish) = run_with_a_stopping_candidate(run_id);

        release_run(run_id);
        finish.send(()).unwrap();
        wait_retired().await;

        assert_eq!(names_in(&run.0), ["intent.json"]);
    }

    // Given: the same run, ended while its candidate is still stopping, so that its directory is
    //        not yet ended
    // When: a request of the run wants its slot, before and after the candidate's stop completes
    // Then: the slot is refused while the end is pending and is given only after the directory
    //       is ended; what the request then writes is not removed by that end
    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_of_a_run_whose_end_is_pending_gets_its_slot_only_after_the_end() {
        let _turn = ONE_AT_A_TIME.lock().await;
        let run_id = "run-continued-while-its-end-is-pending";
        let (run, finish) = run_with_a_stopping_candidate(run_id);

        release_run(run_id);
        assert!(
            matches!(try_take(run_id, None), Err(Refusal::Ending)),
            "the slot is not given while the end is pending"
        );
        let request = tokio::spawn(async move { take(run_id).await.map(|(slot, _)| slot) });
        finish.send(()).unwrap();
        let slot = request.await.unwrap().unwrap();

        assert_eq!(
            names_in(&run.0),
            ["intent.json"],
            "the request came after the end"
        );
        let record = run.0.join("binding.json");
        std::fs::write(&record, b"{}").unwrap();
        drop(slot);
        wait_retired().await;
        assert!(record.exists(), "the end did not remove the new record");
    }

    // Given: runs that hold a refusal of an unconfirmed stop, each with a transcript copy, a
    //        binding and a launch record: one with no session stopping, one with a staged candidate
    //        still stopping (the two places a terminal end is carried out), and one without a hold
    // When: they end as terminal runs, and the run with a stopping candidate is then deleted
    // Then: a terminal end removes nothing of a held run, however it is carried out, while a run
    //       without a hold is ended as before (its copy goes); the deletion removes everything
    //       and lets the hold go
    #[tokio::test(flavor = "multi_thread")]
    async fn terminal_end_keeps_a_held_run_dir_and_deleted_end_removes_it() {
        let _turn = ONE_AT_A_TIME.lock().await;
        install_base();
        let dir_of = |run_id: &str| {
            let run = host_services().unwrap().run_dir(run_id);
            std::fs::create_dir_all(run.config_dir()).unwrap();
            std::fs::write(run.config_dir().join("t.jsonl"), b"{}").unwrap();
            std::fs::write(run.0.join("binding.json"), b"{}").unwrap();
            std::fs::write(run.0.join(super::super::stop::LAUNCH_FILE), b"{}").unwrap();
            run
        };
        let kept = ["binding.json", "config", "launch.json"];

        let idle = "run-held-and-idle";
        let run = dir_of(idle);
        super::super::stop::refuse_stop_for_tests(idle);
        release_run(idle);
        wait_retired().await;
        assert_eq!(names_in(&run.0), kept, "no session was stopping");
        assert!(super::super::stop::current_refusal(idle).is_some());

        let stopping = "run-held-with-a-candidate-stopping";
        let (run, finish) = run_with_a_stopping_candidate(stopping);
        std::fs::write(run.0.join("binding.json"), b"{}").unwrap();
        std::fs::write(run.0.join(super::super::stop::LAUNCH_FILE), b"{}").unwrap();
        super::super::stop::refuse_stop_for_tests(stopping);
        release_run(stopping);
        finish.send(()).unwrap();
        wait_retired().await;
        assert_eq!(
            names_in(&run.0),
            [
                "binding.json",
                "config",
                "intent.json",
                "launch.json",
                "stage"
            ],
            "a candidate was stopping"
        );

        let plain = "run-not-held";
        let run = dir_of(plain);
        std::fs::remove_file(run.0.join("binding.json")).unwrap();
        std::fs::write(run.0.join(super::super::intent::INTENT_FILE), b"{}").unwrap();
        release_run(plain);
        wait_retired().await;
        assert_eq!(
            names_in(&run.0),
            ["intent.json", "launch.json"],
            "without a hold the end is what it was: the copy goes"
        );

        forget_run(stopping);
        wait_retired().await;
        assert!(
            !host_services().unwrap().run_dir(stopping).0.exists(),
            "a deletion removes all"
        );
        assert_eq!(super::super::stop::current_refusal(stopping), None);
    }

    /// Woken by the deletion on a thread with no runtime once it is really waiting for a task.
    pub(super) static DELETION_WAITING: tokio::sync::Notify = tokio::sync::Notify::const_new();

    /// The tests that deal with the runtime a deletion on no runtime uses take turns, as that
    /// runtime is one per process.
    pub(super) static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    // Given: a run whose staged candidate is still stopping, a runtime that has served a request
    //        of the run (through `take`), and a thread on no runtime that deletes the run's thread
    //        (as the thread retention worker does)
    // When: the deletion is waiting for the candidate, and the candidate's stop then completes
    // Then: the deletion did not return before the candidate was released, and it returned only
    //       after the candidate was done, with nothing of the run left; if the deletion returned
    //       first, this fails whatever the scheduling
    #[tokio::test(flavor = "multi_thread")]
    async fn a_deletion_from_a_thread_on_no_runtime_waits_for_the_stopping_candidate() {
        let _turn = ONE_AT_A_TIME.lock().await;
        let run_id = "run-deleted-from-no-runtime";
        let (run, finish) = run_with_a_stopping_candidate(run_id);
        // The product's own way of making the runtime known: a request of the run.
        let (reservation, _) = take(run_id).await.unwrap();
        drop(reservation);

        let (done, mut deleted) = tokio::sync::oneshot::channel::<()>();
        let deleting = std::thread::spawn(move || {
            forget_run(run_id);
            let _ = done.send(());
        });
        tokio::select! {
            () = DELETION_WAITING.notified() => {}
            _ = &mut deleted => panic!("the deletion returned without waiting for the candidate"),
        }
        assert!(end_pending_for_tests(run_id));
        finish.send(()).unwrap();
        deleted.await.unwrap();
        deleting.join().unwrap();

        assert!(
            !run.0.exists(),
            "a deleted run keeps nothing: {:?}",
            names_in(&run.0)
        );
        assert!(!end_pending_for_tests(run_id));
    }

    // Given: a deletion on a thread with no runtime that is waiting for a candidate stopping on
    //        the remembered runtime
    // When: that runtime stops, so that the end task is cancelled and never ends the directory
    // Then: the deletion ends the directory itself, and returns with nothing of the run left
    #[test]
    fn a_deletion_whose_runtime_stopped_ends_the_directory_itself() {
        let _turn = ONE_AT_A_TIME.blocking_lock();
        let run_id = "run-deleted-as-its-runtime-stops";
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let (run, _finish) = {
            let _in_runtime = runtime.enter();
            run_with_a_stopping_candidate(run_id)
        };
        *RUNTIME.lock().unwrap_or_else(PoisonError::into_inner) = Some(runtime.handle().clone());

        let (done, mut deleted) = tokio::sync::oneshot::channel::<()>();
        let deleting = std::thread::spawn(move || {
            forget_run(run_id);
            let _ = done.send(());
        });
        let waiter = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        waiter.block_on(async {
            tokio::select! {
                () = DELETION_WAITING.notified() => {}
                _ = &mut deleted => panic!("the deletion returned without waiting for the candidate"),
            }
        });
        drop(runtime);
        waiter.block_on(deleted).unwrap();
        deleting.join().unwrap();

        assert!(
            !run.0.exists(),
            "a deleted run keeps nothing: {:?}",
            names_in(&run.0)
        );
        assert!(!end_pending_for_tests(run_id));
    }

    // Given: a run whose thread was deleted
    // When: a request of the run wants its slot, and an auxiliary request of the run is made
    // Then: both are refused, so that nothing is started for the run again
    #[tokio::test]
    async fn nothing_is_started_for_a_run_whose_thread_was_deleted() {
        let _turn = ONE_AT_A_TIME.lock().await;
        let run_id = "run-asked-after-its-deletion";
        forget_run(run_id);

        assert!(matches!(try_take(run_id, None), Err(Refusal::Deleted(_))));
        assert!(take(run_id).await.is_err());
        let (withdraw, _) = tokio::sync::watch::channel(false);
        assert!(register_auxiliary(run_id, std::sync::Arc::new(withdraw)).is_err());
    }

    /// Installs the host services over a temporary directory, once for the test process.
    pub(super) fn install_base() {
        static BASE: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        BASE.get_or_init(|| {
            let base = tempfile::tempdir().unwrap();
            install_host_services(SpawnLedger::new(), base.path()).unwrap();
            base
        });
    }

    /// Lowers the stop latch when a test that raised it ends, however it ends.
    pub(super) struct LatchReset;

    impl Drop for LatchReset {
        fn drop(&mut self) {
            let _slots = table();
            RESTART_STOP.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn far() -> tokio::time::Instant {
        tokio::time::Instant::now() + std::time::Duration::from_secs(3600)
    }

    fn is_stopping_refusal<T>(taken: Result<T, Refusal>) -> bool {
        matches!(taken, Err(Refusal::Stopping(_)))
    }

    // Given: runs that hold a slot (one in flight) when the stop begins
    // When: a new run and the run in flight ask for their slot after that, and again once the
    //       slots are marked
    // Then: every one is refused as stopping, whatever the run
    #[tokio::test]
    async fn nothing_is_taken_once_the_stop_began() {
        let _turn = ONE_AT_A_TIME.lock().await;
        install_base();
        let _reset = LatchReset;
        let held = "stop-u1-held";
        let (reservation, _) = take(held).await.unwrap();

        let stopping = begin_restart_stop();
        assert!(is_stopping_refusal(try_take("stop-u1-new", None)));
        assert!(is_stopping_refusal(try_take(held, None)));
        assert!(take("stop-u1-new").await.is_err());
        let stop = stopping.finish(far()).await;
        assert!(holds_stopping_marker(held));
        assert!(
            is_stopping_refusal(try_take(held, None)),
            "a marker is not lent either"
        );
        assert_eq!(stop.unconfirmed().keys().collect::<Vec<_>>(), [held]);
        drop(stop);
        drop(reservation);
    }

    // Given: one run in flight and one that released its slot after the stop began
    // When: the stop finishes, then the run in flight is released
    // Then: both are unconfirmed, each for its own reason; the run in flight keeps a marker
    //       nobody can take until its owner is done, and the table is empty after that
    #[tokio::test]
    async fn a_run_in_flight_or_gone_is_not_confirmed_and_its_owner_keeps_the_marker() {
        let _turn = ONE_AT_A_TIME.lock().await;
        install_base();
        let _reset = LatchReset;
        let (held, gone) = ("stop-u2-held", "stop-u2-gone");
        let (held_slot, _) = take(held).await.unwrap();
        let (gone_slot, _) = take(gone).await.unwrap();

        let stopping = begin_restart_stop();
        drop(gone_slot);
        let stop = stopping.finish(far()).await;

        let unconfirmed = stop.unconfirmed();
        assert_eq!(unconfirmed.len(), 2);
        assert!(unconfirmed[held].contains("still held its session"));
        assert!(unconfirmed[gone].contains("was gone"));
        assert!(stop.confirmed_runs().is_empty());
        assert!(holds_stopping_marker(held));
        assert!(!holds_stopping_marker(gone));
        drop(held_slot);
        assert!(!holds_stopping_marker(held), "the owner released it");
        assert!(
            !table()
                .as_ref()
                .is_some_and(|slots| slots.contains_key(held))
        );
    }

    // Given: a run whose owner holds its marker during a stop, with a copy on disk
    // When: the run is ended as terminal and then deleted (the notices overlap) while the owner
    //       still holds the marker
    // Then: the marker and the copy stay through both, and the owner's release ends the run as
    //       deleted: the copy goes only after the owner
    #[tokio::test(flavor = "multi_thread")]
    async fn overlapping_ends_leave_the_marker_and_the_copy_to_the_owner() {
        let _turn = ONE_AT_A_TIME.lock().await;
        install_base();
        let _reset = LatchReset;
        let run_id = "stop-u3-run";
        let run = host_services().unwrap().run_dir(run_id);
        std::fs::create_dir_all(&run.0).unwrap();
        let record = run.0.join("binding.json");
        std::fs::write(&record, b"{}").unwrap();
        let (owner, _) = take(run_id).await.unwrap();
        let stop = begin_restart_stop().finish(far()).await;
        assert!(holds_stopping_marker(run_id));
        assert!(
            !run_end_pending(run_id),
            "a restart-only stop publishes no end"
        );

        release_run(run_id);
        assert!(holds_stopping_marker(run_id), "a terminal end keeps it");
        assert!(run_end_pending(run_id), "the end waits for its owner");
        assert!(record.exists());
        forget_run(run_id);
        assert!(holds_stopping_marker(run_id), "a deletion keeps it too");
        assert!(run_end_pending(run_id));
        assert!(record.exists(), "nothing ended the copy before its owner");

        drop(owner);
        wait_retired().await;
        assert!(!holds_stopping_marker(run_id));
        assert!(!run_end_pending(run_id), "the end is done");
        assert!(!record.exists(), "the owner's release ended the run");
        drop(stop);
    }

    fn marked(run_id: &str) -> bool {
        prepared()
            .as_ref()
            .is_some_and(|marks| marks.contains_key(run_id))
    }

    // Given: a run with no slot that a request prepared a launch for
    // When: a plain take of the run asks, and then the owner takes
    // Then: the plain take is refused as a request in flight and leaves the marker; the owner's
    //       take finds no session, removes the marker and holds the slot
    #[tokio::test]
    async fn h1_a_prepared_run_refuses_every_take_but_its_owners() {
        let _turn = ONE_AT_A_TIME.lock().await;
        let run = "h1-run";
        let guard = prepare_launch(run).expect("a run with no slot is prepared");
        let refused = take(run).await.err().expect("a plain take is refused");
        assert!(
            refused.contains("already has a request in flight"),
            "{refused}"
        );
        assert!(marked(run), "a refusal leaves the owner's marker");
        let (reservation, taken) = take_prepared(&guard).await.unwrap();
        assert!(matches!(taken, Taken::Absent));
        assert!(!marked(run), "the owner's take removes the marker");
        assert!(take(run).await.is_err(), "and the slot is held now");
        drop((reservation, guard));
        assert!(take(run).await.is_ok(), "the slot is free again");
    }

    // Given: one run with no slot
    // When: two requests prepare it at the same time
    // Then: exactly one gets the guard
    #[test]
    fn h2_two_concurrent_preparations_give_one_guard() {
        let run = "h2-run";
        let barrier = std::sync::Barrier::new(2);
        let guards: Vec<Option<PrepareGuard>> = std::thread::scope(|scope| {
            let two: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        prepare_launch(run)
                    })
                })
                .collect();
            two.into_iter()
                .map(|joined| joined.join().unwrap())
                .collect()
        });
        assert_eq!(guards.iter().flatten().count(), 1);
    }

    // Given: runs that are in flight, handed a place, deleted, or stopping with the core
    // When: a request prepares each
    // Then: none is prepared (each takes today's path), and no marker is left
    #[tokio::test]
    async fn h3_a_run_that_is_busy_handed_deleted_or_stopping_is_not_prepared() {
        let _turn = ONE_AT_A_TIME.lock().await;
        install_base();
        let _reset = LatchReset;
        let busy = "h3-busy";
        let (slot, _) = take(busy).await.unwrap();
        assert!(prepare_launch(busy).is_none());

        let handed_run = "h3-handed";
        let (held, _) = take(handed_run).await.unwrap();
        hand_over(handed_run, ResidentPermit::counted());
        drop(held);
        assert!(
            prepare_launch(handed_run).is_none(),
            "a handed place is the run's own"
        );
        drop_handed(handed_run);
        assert!(prepare_launch(handed_run).is_some());

        let deleted_run = "h3-deleted";
        forget_run(deleted_run);
        assert!(prepare_launch(deleted_run).is_none());

        let stopping = begin_restart_stop();
        assert!(prepare_launch("h3-new").is_none(), "the core is stopping");
        let stop = stopping.finish(far()).await;
        assert!(
            prepare_launch(busy).is_none(),
            "a marker of a stop is not a slot to prepare"
        );
        assert!(!marked(busy) && !marked("h3-new") && !marked(deleted_run));
        drop((stop, slot));
    }

    // Given: a guard that was dropped and a later guard of the same run
    // When: the stale guard is used and dropped again (forged with the old ID)
    // Then: it removes nothing of the later marker, and it cannot take the run's slot
    #[tokio::test]
    async fn h4_and_h5_a_stale_or_foreign_guard_neither_takes_nor_removes_a_marker() {
        let _turn = ONE_AT_A_TIME.lock().await;
        let run = "h4-run";
        let first = prepare_launch(run).unwrap();
        let (run_of_first, id_of_first) = (first.run.clone(), first.id);
        drop(first);
        assert!(!marked(run));
        let second = prepare_launch(run).unwrap();
        let stale = PrepareGuard {
            run: run_of_first,
            id: id_of_first,
        };
        let refused = take_prepared(&stale)
            .await
            .err()
            .expect("the ID is not the marker's");
        assert!(refused.contains("already has a request in flight"));
        drop(stale);
        assert!(marked(run), "a stale guard removes nothing");
        assert!(take_prepared(&second).await.is_ok());
        let other = prepare_launch("h4-other").unwrap();
        let foreign = PrepareGuard {
            run: "h4-other".to_owned(),
            id: other.id + 1000,
        };
        assert!(take("h4-other").await.is_err());
        assert!(take_prepared(&foreign).await.is_err());
        std::mem::forget(foreign);
        assert!(
            marked("h4-other"),
            "the owner's marker stays until its guard drops"
        );
        drop(other);
        assert!(!marked("h4-other"));
    }

    // Given: a run whose end is being carried out, and a request prepared for it
    // When: the owner takes (paused time) before the end is done, and again after the end, and
    //       once more with an end that never completes
    // Then: the marker survives the wait; the take succeeds after the end; the wait limit
    //       refuses it, and the marker is removed when the guard drops
    #[tokio::test(start_paused = true)]
    async fn h6_the_marker_survives_an_end_in_progress_and_the_wait_limit() {
        let _turn = ONE_AT_A_TIME.lock().await;
        let run = "h6-run";
        let ending = EndingMark::begin(run);
        let guard = prepare_launch(run).expect("an end in progress is not a slot");
        let reservation = {
            let mut waiting = std::pin::pin!(take_prepared(&guard));
            assert!(futures_util::poll!(waiting.as_mut()).is_pending());
            assert!(marked(run), "the marker survives the wait for the end");
            drop(ending);
            let (reservation, taken) = waiting.await.unwrap();
            assert!(matches!(taken, Taken::Absent));
            reservation
        };
        drop((reservation, guard));

        let stuck = "h6-stuck";
        let _never_done = EndingMark::begin(stuck);
        let guard = prepare_launch(stuck).unwrap();
        let refused = take_prepared(&guard).await.err().unwrap();
        assert!(refused.contains("still being ended"), "{refused}");
        assert!(marked(stuck));
        drop(guard);
        assert!(!marked(stuck));
    }

    // Given: a prepared launch with a place, refused because the run was deleted meanwhile
    // When: the launch is dropped
    // Then: the marker is removed and the place is returned exactly once
    #[tokio::test]
    async fn h7_a_refused_launch_returns_its_marker_and_its_place_once() {
        let _turn = ONE_AT_A_TIME.lock().await;
        let run = "h7-run";
        let before = resident::resident_trees();
        let guard = prepare_launch(run).unwrap();
        let place = ResidentPermit::counted();
        forget_run(run);
        assert!(matches!(
            take_prepared(&guard).await.err().as_deref(),
            Some(text) if text.contains("was deleted")
        ));
        assert_eq!(resident::resident_trees(), before + 1);
        drop((guard, place));
        assert!(!marked(run));
        assert_eq!(resident::resident_trees(), before);
    }

    /// A run that holds its slot, a place handed over for it and a waiter behind a full table.
    async fn handed_run(run: &str) -> (Reservation, resident::Ticket) {
        install_base();
        resident::set_max_resident_sessions(1);
        let (reservation, _) = take(run).await.unwrap();
        hand_over(run, ResidentPermit::admit().unwrap());
        let resident::Admission::Queued(waiter) = resident::admit_or_queue("h8-waiter") else {
            panic!("the table is full");
        };
        (reservation, waiter)
    }

    // Given: a place handed over for a run that is still Busy
    // When: it is taken back, and the run is prepared
    // Then: the place comes once, and a run holding one is not prepared
    #[tokio::test]
    async fn h8_1_a_handed_place_is_taken_once() {
        let _turn = ONE_AT_A_TIME.lock().await;
        let run = "h8-1";
        let (reservation, mut waiter) = handed_run(run).await;
        drop(reservation);
        assert!(
            prepare_launch(run).is_none(),
            "the run holds a handed place"
        );
        let place = take_handed(run).expect("handed over");
        assert!(take_handed(run).is_none(), "once");
        assert!(prepare_launch(run).is_some());
        assert!(
            resident::resident_waiting("h8-waiter"),
            "the place was not freed"
        );
        drop(place);
        assert!(
            !resident::resident_waiting("h8-waiter"),
            "it went to the waiter"
        );
        drop(waiter.wait().await.unwrap());
    }

    // Given: a place handed over for a run, and a waiter behind it
    // When: the run ends (release, finish, deletion), each on its own run
    // Then: the end takes the entry in its slot section, the place is returned once (outside the
    //       lock) and the waiter is granted exactly once
    #[tokio::test]
    async fn h8_2_each_end_of_a_run_returns_its_handed_place() {
        let _turn = ONE_AT_A_TIME.lock().await;
        for (name, end) in [
            ("release", release_run as fn(&str)),
            ("finish", finish_run as fn(&str)),
            ("forget", forget_run as fn(&str)),
        ] {
            let run = format!("h8-2-{name}");
            let (reservation, mut waiter) = handed_run(&run).await;
            assert_eq!(resident::resident_trees(), 1);
            end(&run);
            assert!(
                take_handed(&run).is_none(),
                "{name}: no entry outlives the run"
            );
            let place = waiter.wait().await.unwrap();
            assert_eq!(
                resident::resident_trees(),
                1,
                "{name}: granted exactly once"
            );
            drop(place);
            assert_eq!(resident::resident_trees(), 0, "{name}");
            drop(reservation);
            wait_retired().await;
        }
    }

    // Given: a run whose end came first, a deleted run, a core that is stopping, and a run with
    //        no slot
    // When: a step that was still running hands a place over to each
    // Then: every hand-over is refused: no entry is left, and the place is returned once
    #[tokio::test]
    async fn h8_3_a_late_hand_over_after_the_end_is_refused() {
        let _turn = ONE_AT_A_TIME.lock().await;
        install_base();
        let _reset = LatchReset;
        let count = |extra: usize| resident::resident_trees() == extra;

        let ended = "h8-3-ended";
        let (reservation, _) = take(ended).await.unwrap();
        release_run(ended);
        hand_over(ended, ResidentPermit::counted());
        assert!(
            take_handed(ended).is_none() && count(0),
            "the end came first"
        );
        drop(reservation);
        wait_retired().await;

        let deleted_run = "h8-3-deleted";
        forget_run(deleted_run);
        hand_over(deleted_run, ResidentPermit::counted());
        assert!(take_handed(deleted_run).is_none() && count(0));

        hand_over("h8-3-no-slot", ResidentPermit::counted());
        assert!(take_handed("h8-3-no-slot").is_none() && count(0));

        let (held, _) = take("h8-3-stopping").await.unwrap();
        let stop = begin_restart_stop().finish(far()).await;
        hand_over("h8-3-stopping", ResidentPermit::counted());
        assert!(take_handed("h8-3-stopping").is_none() && count(0));
        drop((stop, held));
    }

    // Given: a run that is in flight and holds a handed place
    // When: a request to a destination that is not the SDK closes the boundary (it is refused as
    //       Busy), and then the run's request ends and the close is made again
    // Then: the place is kept while the request is in flight, and returned once after the close
    //       took the slot
    #[tokio::test]
    async fn h8_4_closing_a_boundary_returns_the_handed_place_only_after_its_take() {
        let _turn = ONE_AT_A_TIME.lock().await;
        let run = "h8-4";
        let (reservation, mut waiter) = handed_run(run).await;
        assert!(matches!(
            close_unsent_boundary(run).await,
            Err(CloseError::Busy { .. })
        ));
        assert!(
            resident::resident_waiting("h8-waiter"),
            "the place is kept while the request is in flight"
        );
        drop(reservation);
        assert!(close_unsent_boundary(run).await.unwrap().is_none());
        assert!(take_handed(run).is_none());
        let place = waiter.wait().await.unwrap();
        assert_eq!(resident::resident_trees(), 1, "granted exactly once");
        drop(place);
        assert_eq!(resident::resident_trees(), 0);
    }

    // Given: a handed place, and then a second one for the same run
    // When: the second replaces the first, and a new core installs its services
    // Then: the replaced place is returned once, and the installation returns the other once
    #[tokio::test]
    async fn h8_5_a_replaced_place_and_a_new_core_return_their_places_once() {
        let _turn = ONE_AT_A_TIME.lock().await;
        install_base();
        resident::set_max_resident_sessions(4);
        let run = "h8-5";
        let before = resident::resident_trees();
        let (reservation, _) = take(run).await.unwrap();
        hand_over(run, ResidentPermit::counted());
        hand_over(run, ResidentPermit::counted());
        assert_eq!(
            resident::resident_trees(),
            before + 1,
            "the replaced place was returned"
        );
        let base = tempfile::tempdir().unwrap();
        install_host_services(SpawnLedger::new(), base.path()).unwrap();
        assert!(take_handed(run).is_none());
        assert_eq!(resident::resident_trees(), before, "returned once");
        drop(reservation);
    }

    /// A run holding a boundary record, a transcript copy and a staged candidate that is still
    /// stopping: its stop is held until `finish` is sent, and ends with one last write into the
    /// candidate's directory and the removal of that directory.
    fn run_with_a_stopping_candidate(run_id: &str) -> (RunDir, tokio::sync::oneshot::Sender<()>) {
        install_base();
        let run = host_services().unwrap().run_dir(run_id);
        let candidate = run.candidate("candidate-session");
        std::fs::create_dir_all(run.config_dir()).unwrap();
        std::fs::create_dir_all(candidate.config_dir()).unwrap();
        std::fs::write(run.0.join(super::super::intent::INTENT_FILE), b"{}").unwrap();
        let (finish, stopping) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _ = stopping.await;
            std::fs::create_dir_all(candidate.config_dir()).unwrap();
            std::fs::write(candidate.config_dir().join("late.log"), b"x").unwrap();
            remove_with_retries(&candidate.0).await;
        });
        RETIRING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((run_id.to_owned(), task));
        (run, finish)
    }
}

/// The summary boundary a run holds whose session was not sent its first request (B), or was
/// refused it for certain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsentBoundary {
    pub boundary_id: String,
    pub checkpoint: String,
}

/// Why a run's boundary state could not be read.
#[derive(Debug, thiserror::Error)]
pub enum UnsentError {
    #[error("{run_id} has a request in flight on its SDK session")]
    Busy { run_id: String },
    #[error(
        "the first request of the summary boundary (checkpoint {checkpoint}) of {run_id} had started when the core stopped, and nothing proves whether the model received it: it is not sent again, and the run does not move on"
    )]
    FirstRequestUnknown { run_id: String, checkpoint: String },
    #[error("the SDK boundary record of {run_id} could not be read: {source}")]
    Unreadable {
        run_id: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// The record is readable: it is the mark of a finished run's continuation, and `source`
    /// says what can be done about it.
    #[error("{source}")]
    FinishedUnsettled {
        run_id: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

/// Whether the run's Claude Agent SDK session record could not be looked for.
#[derive(Debug, thiserror::Error)]
#[error("the Claude Agent SDK session record of {run_id} could not be looked for: {source}")]
pub struct RecordProbeError {
    run_id: String,
    #[source]
    source: std::io::Error,
}

impl RecordProbeError {
    #[must_use]
    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    #[must_use]
    pub fn kind(&self) -> std::io::ErrorKind {
        self.source.kind()
    }
}

/// Whether `run_id` holds a Claude Agent SDK session: a live one, or the record a stopped core
/// left with the run's copy. A run that never used the SDK, or whose record ended with it,
/// holds none. Nothing is read beyond the record's presence and nothing is changed.
///
/// # Errors
/// The record's directory could not be inspected. That is never "none".
pub fn holds_session_record(run_id: &str) -> Result<bool, RecordProbeError> {
    if table()
        .as_ref()
        .is_some_and(|slots| slots.contains_key(run_id))
    {
        return Ok(true);
    }
    let Some(host) = host_services() else {
        return Ok(false);
    };
    host.run_dir(run_id)
        .has_record()
        .map_err(|source| RecordProbeError {
            run_id: run_id.to_owned(),
            source,
        })
}

/// What [`session_record_of`] found for a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionRecord {
    /// No live session and no record: the run holds nothing.
    Absent,
    /// A live session whose record is not on disk yet; the profile is not known.
    Live,
    /// The record a stopped core left, bound to this profile.
    Profile(String),
}

/// Which profile's Claude Agent SDK session `run_id` holds. Unlike [`holds_session_record`] this
/// reads the record, so a record another profile left is told apart from one of the profile
/// asked about.
///
/// # Errors
/// The record could not be inspected, read or parsed. That is never "none".
pub fn session_record_of(run_id: &str) -> Result<SessionRecord, RecordProbeError> {
    let live = table()
        .as_ref()
        .is_some_and(|slots| slots.contains_key(run_id));
    let record = match host_services() {
        None => None,
        Some(host) => host
            .run_dir(run_id)
            .read()
            .map_err(|refusal| RecordProbeError {
                run_id: run_id.to_owned(),
                source: std::io::Error::new(std::io::ErrorKind::InvalidData, refusal.reason),
            })?,
    };
    if let Some(binding) = &record {
        // The record must be this build's format and this run's own before its profile counts.
        binding
            .check_ownership(run_id, std::process::id(), &|_| false)
            .map_err(|refusal| RecordProbeError {
                run_id: run_id.to_owned(),
                source: std::io::Error::new(std::io::ErrorKind::InvalidData, refusal.reason),
            })?;
    }
    Ok(match record {
        Some(binding) => SessionRecord::Profile(binding.profile),
        None if live => SessionRecord::Live,
        None => SessionRecord::Absent,
    })
}

/// Two errors are equal when they name the same run and the same cause, which is all a comparison
/// of the errors a compaction may end in needs.
impl PartialEq for UnsentError {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Busy { run_id: left }, Self::Busy { run_id: right }) => left == right,
            (
                Self::FirstRequestUnknown {
                    run_id: left,
                    checkpoint: left_checkpoint,
                },
                Self::FirstRequestUnknown {
                    run_id: right,
                    checkpoint: right_checkpoint,
                },
            ) => left == right && left_checkpoint == right_checkpoint,
            (
                Self::Unreadable {
                    run_id: left,
                    source: left_source,
                },
                Self::Unreadable {
                    run_id: right,
                    source: right_source,
                },
            ) => left == right && left_source.to_string() == right_source.to_string(),
            _ => false,
        }
    }
}

/// The boundary of `run_id` that has not been sent its first request: held by an idle session
/// that took the run over, or recorded after such a session was reclaimed. `None` when the run
/// holds none. Nothing is changed; what cannot be read is an error, never "none".
///
/// # Errors
/// See [`UnsentError`].
pub fn unsent_boundary(run_id: &str) -> Result<Option<UnsentBoundary>, UnsentError> {
    {
        let guard = table();
        match guard.as_ref().and_then(|slots| slots.get(run_id)) {
            Some(Slot::Busy | Slot::Stopping) => {
                return Err(UnsentError::Busy {
                    run_id: run_id.to_owned(),
                });
            }
            Some(Slot::Idle(session)) => {
                return Ok(session.unsent.as_ref().map(|awaiting| UnsentBoundary {
                    boundary_id: session
                        .transition
                        .as_ref()
                        .map(|transition| transition.boundary_id.clone())
                        .unwrap_or_default(),
                    checkpoint: awaiting.key.checkpoint.clone(),
                }));
            }
            None => {}
        }
    }
    let Some(host) = host_services() else {
        return Ok(None);
    };
    let run_dir = host.run_dir(run_id);
    if !run_dir.0.exists() {
        return Ok(None);
    }
    let record =
        intent::pending_unsent(&run_dir, run_id).map_err(|error| UnsentError::Unreadable {
            run_id: run_id.to_owned(),
            source: Box::new(error),
        })?;
    if let Some(intent) = record {
        return Ok(Some(UnsentBoundary {
            boundary_id: intent.boundary_id,
            checkpoint: intent.key.checkpoint,
        }));
    }
    let unreadable = |error: intent::IntentRefusal| UnsentError::Unreadable {
        run_id: run_id.to_owned(),
        source: Box::new(error),
    };
    let Some((boundary_id, awaiting)) = intent::awaiting_of(&run_dir).map_err(unreadable)? else {
        return Ok(None);
    };
    if awaiting.sent {
        return Err(UnsentError::FirstRequestUnknown {
            run_id: run_id.to_owned(),
            checkpoint: awaiting.key.checkpoint,
        });
    }
    Ok(Some(UnsentBoundary {
        boundary_id,
        checkpoint: awaiting.key.checkpoint,
    }))
}

/// The summary boundary a run holds that stopped its SDK session and was not completed: no new
/// session took the run over (see [`stopped_boundary`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoppedBoundary {
    pub boundary_id: String,
    pub checkpoint: String,
    /// The number of host messages (System excluded) before the checkpoint the boundary stopped
    /// on: where input saved after it begins.
    pub cut: usize,
    /// Why the boundary can no longer be completed, when the run's session record is not the one
    /// it stopped. Such a record is reported and never completed.
    pub refusal: Option<String>,
}

/// The boundary of `run_id` that stopped its session and was not completed, as the run's records
/// say it. Nothing is changed and no process is looked at; whether the host committed the
/// boundary's checkpoint is for the host to say. `None` when the run holds no such record; what
/// cannot be read is an error, never "none".
///
/// # Errors
/// See [`UnsentError`].
pub fn stopped_boundary(run_id: &str) -> Result<Option<StoppedBoundary>, UnsentError> {
    let Some(host) = host_services() else {
        return Ok(None);
    };
    let run_dir = host.run_dir(run_id);
    if !run_dir.0.exists() {
        return Ok(None);
    }
    let stopped = intent::stopped(&run_dir, run_id).map_err(|error| match error {
        intent::IntentRefusal::FinishedUnsettled { .. } => UnsentError::FinishedUnsettled {
            run_id: run_id.to_owned(),
            source: Box::new(error),
        },
        error => UnsentError::Unreadable {
            run_id: run_id.to_owned(),
            source: Box::new(error),
        },
    })?;
    Ok(stopped.map(|stopped| StoppedBoundary {
        boundary_id: stopped.intent.boundary_id,
        checkpoint: stopped.intent.key.checkpoint,
        cut: stopped.intent.key.cut,
        refusal: stopped.refusal.map(str::to_owned),
    }))
}

/// What a summary boundary's notice says the new session carries: [`unchanged_clause`], except
/// that a tool catalog that differs with no fingerprints from the restart (nothing proved it) is
/// named by the digests of the two sessions' catalogs, when the old one is a well-formed digest.
fn carried_clause(provenance: &Provenance, old_digest: Option<&str>, new_digest: &str) -> String {
    let unnamed =
        |value: &Option<String>| value.as_deref().is_none_or(|text| text.trim().is_empty());
    match old_digest {
        Some(old)
            if unnamed(&provenance.old_catalog)
                && unnamed(&provenance.new_catalog)
                && super::convert::is_catalog_digest(old)
                && old != new_digest =>
        {
            format!(
                "instructions and settings are unchanged; the tool catalog is the current one (catalog digest {old} -> {new_digest})"
            )
        }
        _ => unchanged_clause(
            provenance.old_catalog.as_deref(),
            provenance.new_catalog.as_deref(),
        ),
    }
}

/// What a boundary's notice says stays as it was: the instructions and settings always, and the
/// tool catalog unless the same restart proved another one and the new session carries it.
pub(super) fn unchanged_clause(old_catalog: Option<&str>, new_catalog: Option<&str>) -> String {
    fn named(value: Option<&str>) -> Option<&str> {
        value.filter(|text| !text.trim().is_empty())
    }
    match (named(old_catalog), named(new_catalog)) {
        (Some(old), Some(new)) => format!(
            "instructions and settings are unchanged; the tool catalog is the current one (fingerprint {old} -> {new})"
        ),
        _ => "instructions, tool catalog and settings are unchanged".to_owned(),
    }
}
