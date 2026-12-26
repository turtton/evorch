//! Claude Agent SDK backend of `anthropic-subscription` (ADR 0048): the resident
//! bridge (launch, frame pipe, cancellation, the host-answers-the-call wait) and
//! the provider client that serves a run's inference from it. Only an explicit
//! configuration reaches it: either the offline loopback mock, or a dedicated profile's
//! credential store with the official destinations (and no way to name another).

mod alive;
mod auth;
mod auth_store;
mod auxiliary;
mod billing;
mod bundle;
#[cfg(any(target_os = "macos", test))]
mod child_area;
mod client;
mod convert;
mod efforts;
mod finished;
mod fork;
mod hub;
mod input_report;
mod intent;
mod limits;
mod managed;
pub mod measure;
mod protocol;
mod rejection;
mod relay_area;
mod resident;
mod session;
mod sign_in;
mod signals;
mod stop;
mod store;
mod unknown_outcome;
mod web_search;

/// Stable filter key for the non-secret plan-login refusal diagnostic.
pub const AUTH_REFUSAL_LOG_TARGET: &str = "providers::claude_agent_sdk::auth_refusal";

/// Whether this build offers the backend on its platform: the one switch of ADR 0053. Linux and
/// macOS on Apple silicon offer it; macOS was turned on after the real-account check of ADR 0053
/// step 6. On any other platform (x86_64 macOS included) the routing factory, the host services
/// and the sign-in area refuse or skip it.
pub const PLATFORM_ENABLED: bool = cfg!(any(
    target_os = "linux",
    all(target_os = "macos", target_arch = "aarch64")
));

pub use auth::{AccountId, AuthKind, AuthRefusal, LiveProfile, ProfileProblem};
#[cfg(feature = "live-test-endpoints")]
pub use auxiliary::set_auxiliary_deadline_for_tests;
#[cfg(feature = "live-test-endpoints")]
pub use bundle::set_managed_bundle_for_tests;
pub use bundle::{BridgeBundle, BundleError, bundled_bundle, bundled_bundle_line, managed_bundle};
pub use client::{
    ClaudeAgentSdkClient, LocalProblem, OFFLINE_ACCOUNT_ID, SdkLaunch, SdkSettings,
    local_preflight, open_pinned_bundle,
};
#[cfg(feature = "live-test-endpoints")]
pub use efforts::{EffortOverrideTarget, override_ready_efforts_for_tests};
pub use efforts::{EffortReport, EffortRow, RowEffort, Unusable, Verdict};
#[cfg(feature = "live-test-endpoints")]
pub use finished::write_finished_mark_for_tests;
pub use finished::{
    AcceptedInput, LastRequest, PendingView, StagedView, accept_input, last_request_evidence,
    pending_of, staged_of, verify_staged_redo,
};
pub use hub::{
    AdoptError, CatalogEvidenceInput, CloseError, ClosedBoundary, EvidenceAttached, LaunchFailure,
    LaunchFailureNote, RecordProbeError, RunEnd, SavedCatalogEvidence, SessionRecord,
    StagedCandidate, StoppedBoundary, UnsentBoundary, UnsentError, acknowledge_first_response,
    attach_catalog_evidence, begin_restart_stop, catalog_evidence_wanted, close_unsent_boundary,
    finish_run, forget_run, holds_session_record, install_host_services, keep_record,
    live_sessions, release_run, release_runs_confirmed, run_copy_dir, run_end_pending,
    saved_catalog_evidence, session_record_of, stopped_boundary, suspend_all, take_launch_failure,
    unconfirmed_children, unsent_boundary, wait_retired,
};
pub use hub::{HeldTarget, HeldView, arm_release, held_rejection, held_target};
pub use hub::{RestartStop, RestartStopping};
#[cfg(feature = "live-test-endpoints")]
pub use hub::{
    end_pending_for_tests, hold_run_end_for_tests, observe_stages_with_proc_source_for_tests,
    retire_with_proc_source_for_tests, suspend_all_confirmed_for_tests,
};
pub use limits::{
    ASSUMED_OUTPUT_UPPER, OUTPUT_UPPER_ROWS, PINNED_CLAUDE_CODE, REPORTED_NOT_CARRIED,
    ReportedNotCarried, SDK_EFFORTS, output_upper,
};
pub use managed::{
    CommitError, ManagedProfile, Readiness, ReadinessRefusal, clean_leftovers, managed_root,
};
#[cfg(feature = "live-test-endpoints")]
pub use managed::{Step as CommitStep, fail_commit_at_for_tests};
pub use protocol::{
    AccountProof, AccountReport, BridgeFrame, CatalogTool, FrameReader, HostFrame, Isolation,
    MAX_FRAME_BYTES, McpServerStatus, ModelUsageSeen, PROTOCOL_VERSION, ProtocolError,
    RejectedCall, ToolContent,
};
pub use rejection::{HeldCall, result_messages};
pub use resident::{
    AUXILIARY_SLOTS, Admission, RESIDENT_STALL_LIMIT, ResidentFull, ResidentPermit, ResidentStall,
    SignInSlotRefused, Ticket, admit_or_queue, auxiliary_trees, auxiliary_waiting,
    credential_check_peak, max_resident_sessions, resident_trees, resident_waiting,
    set_max_resident_sessions, sign_in_trees,
};
#[cfg(feature = "live-test-endpoints")]
pub use resident::{expire_resident_waits_for_tests, set_resident_stall_observer_for_tests};
#[cfg(feature = "live-test-endpoints")]
pub use sign_in::fail_next_stop_for_tests;
pub use sign_in::{
    CHECK_DEADLINE, Checked, EXCHANGE_DEADLINE, InputCheck, InputRejection, MAX_MODELS,
    ProvenSignIn, SignInAttempt, SignInConfig, SignInError, URL_DEADLINE,
};

/// Holds every launch of this process just before its child is spawned, until released. Tests
/// only: it makes a cancel or a deadline in the middle of a launch something a test can set up.
#[cfg(feature = "live-test-endpoints")]
pub struct SpawnHold {
    reached: tokio::sync::Notify,
    go: tokio::sync::watch::Sender<bool>,
}

#[cfg(feature = "live-test-endpoints")]
impl SpawnHold {
    /// Resolves once a launch is held.
    pub async fn reached(&self) {
        self.reached.notified().await;
    }

    /// Lets every held launch (and every later one) go on.
    pub fn release(&self) {
        self.go.send_replace(true);
    }
}

#[cfg(feature = "live-test-endpoints")]
static SPAWN_HOLD: std::sync::Mutex<Option<std::sync::Arc<SpawnHold>>> =
    std::sync::Mutex::new(None);

/// Installs the hold ([`SpawnHold`]), or removes it with `false`. Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn hold_spawns_for_tests(hold: bool) -> Option<std::sync::Arc<SpawnHold>> {
    let installed = hold.then(|| {
        std::sync::Arc::new(SpawnHold {
            reached: tokio::sync::Notify::new(),
            go: tokio::sync::watch::channel(false).0,
        })
    });
    *SPAWN_HOLD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = installed.clone();
    installed
}

#[cfg(feature = "live-test-endpoints")]
async fn wait_at_spawn_for_tests() {
    let hold = SPAWN_HOLD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(hold) = hold {
        let mut go = hold.go.subscribe();
        hold.reached.notify_one();
        let _ = go.wait_for(|go| *go).await;
    }
}

#[cfg(feature = "live-test-endpoints")]
static CREDENTIAL_CHECK_HOLD: std::sync::Mutex<Option<std::sync::Arc<SpawnHold>>> =
    std::sync::Mutex::new(None);

/// Holds every check of a changed credential just after its launch record is marked and before
/// its tree is started, until released. Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn hold_credential_checks_for_tests(hold: bool) -> Option<std::sync::Arc<SpawnHold>> {
    let installed = hold.then(|| {
        std::sync::Arc::new(SpawnHold {
            reached: tokio::sync::Notify::new(),
            go: tokio::sync::watch::channel(false).0,
        })
    });
    *CREDENTIAL_CHECK_HOLD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = installed.clone();
    installed
}

#[cfg(feature = "live-test-endpoints")]
async fn wait_at_credential_check_for_tests() {
    let hold = CREDENTIAL_CHECK_HOLD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(hold) = hold {
        let mut go = hold.go.subscribe();
        hold.reached.notify_one();
        let _ = go.wait_for(|go| *go).await;
    }
}

#[cfg(feature = "live-test-endpoints")]
static FORK_REACTION_HOLD: std::sync::Mutex<Option<std::sync::Arc<SpawnHold>>> =
    std::sync::Mutex::new(None);

/// Holds the host just where a fork has asked for a tool, until released: whatever stops the
/// fork from going on (a second inference) from here is the bridge's own doing, not the host's
/// kill. Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn hold_fork_tool_requests_for_tests(hold: bool) -> Option<std::sync::Arc<SpawnHold>> {
    let installed = hold.then(|| {
        std::sync::Arc::new(SpawnHold {
            reached: tokio::sync::Notify::new(),
            go: tokio::sync::watch::channel(false).0,
        })
    });
    *FORK_REACTION_HOLD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = installed.clone();
    installed
}

#[cfg(feature = "live-test-endpoints")]
async fn wait_at_fork_tool_request_for_tests() {
    let hold = FORK_REACTION_HOLD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(hold) = hold {
        let mut go = hold.go.subscribe();
        hold.reached.notify_one();
        let _ = go.wait_for(|go| *go).await;
    }
}

#[cfg(feature = "live-test-endpoints")]
static REQUEST_RECORD_FAILS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Makes the durable record a normal turn writes before it is sent fail (nothing is then sent),
/// or stops failing it. Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn fail_request_record_for_tests(fail: bool) {
    REQUEST_RECORD_FAILS.store(fail, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(feature = "live-test-endpoints")]
fn request_record_fails() -> bool {
    REQUEST_RECORD_FAILS.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(feature = "live-test-endpoints")]
static CATALOG_EVIDENCE_SAVE_FAILS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Makes the write of a session's catalog evidence ([`attach_catalog_evidence`]) fail, or stops
/// failing it. Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn fail_catalog_evidence_save_for_tests(fail: bool) {
    CATALOG_EVIDENCE_SAVE_FAILS.store(fail, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(feature = "live-test-endpoints")]
fn catalog_evidence_save_fails() -> bool {
    CATALOG_EVIDENCE_SAVE_FAILS.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(feature = "live-test-endpoints")]
static SESSION_OPEN_SAVE_FAILS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Makes the save a session makes right after it was opened fail (it is ignored by the product),
/// or stops failing it. Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn fail_session_open_save_for_tests(fail: bool) {
    SESSION_OPEN_SAVE_FAILS.store(fail, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(feature = "live-test-endpoints")]
fn session_open_save_fails() -> bool {
    SESSION_OPEN_SAVE_FAILS.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(feature = "live-test-endpoints")]
static TURN_WRITE_HOLD: std::sync::Mutex<Option<std::sync::Arc<SpawnHold>>> =
    std::sync::Mutex::new(None);

/// Holds every normal turn just after its durable record is written and before anything is
/// written to its session, until released. Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn hold_turn_writes_for_tests(hold: bool) -> Option<std::sync::Arc<SpawnHold>> {
    let installed = hold.then(|| {
        std::sync::Arc::new(SpawnHold {
            reached: tokio::sync::Notify::new(),
            go: tokio::sync::watch::channel(false).0,
        })
    });
    *TURN_WRITE_HOLD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = installed.clone();
    installed
}

#[cfg(feature = "live-test-endpoints")]
async fn wait_at_turn_write_for_tests() {
    let hold = TURN_WRITE_HOLD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(hold) = hold {
        let mut go = hold.go.subscribe();
        hold.reached.notify_one();
        let _ = go.wait_for(|go| *go).await;
    }
}

/// One write of a run's session, held between its two halves. Tests only: a failure of the pipe
/// after part of a request was written is something a test can set up with the tree's death
/// between the halves, and read back from here.
#[cfg(feature = "live-test-endpoints")]
pub struct WriteSplit {
    reached: tokio::sync::Notify,
    go: tokio::sync::watch::Sender<bool>,
    wrote_result: std::sync::Mutex<Option<bool>>,
    rest_failed: std::sync::Mutex<Option<bool>>,
}

#[cfg(feature = "live-test-endpoints")]
impl WriteSplit {
    /// Resolves once the first half of the write is out and the second is held.
    pub async fn reached(&self) {
        self.reached.notified().await;
    }

    /// Lets the second half be written.
    pub fn release(&self) {
        self.go.send_replace(true);
    }

    /// Whether the second half failed (`None` until it was written or failed).
    pub fn rest_failed(&self) -> Option<bool> {
        *self
            .rest_failed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the write carried the result of a tool call (`None` until it was reached).
    pub fn wrote_result(&self) -> Option<bool> {
        *self
            .wrote_result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn first_half_out(&self, result: bool) {
        *self
            .wrote_result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
        self.reached.notify_one();
    }

    async fn wait_for_release(&self) {
        let mut go = self.go.subscribe();
        let _ = go.wait_for(|go| *go).await;
    }

    fn rest_done(&self, failed: bool) {
        *self
            .rest_failed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(failed);
    }
}

#[cfg(feature = "live-test-endpoints")]
static WRITE_SPLITS: std::sync::Mutex<
    std::collections::BTreeMap<String, std::sync::Arc<WriteSplit>>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Splits the next write of `run_id`'s session (a turn, an input queued with results, a result or
/// a release) once: its first half is written, then the write waits for [`WriteSplit::release`].
/// Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn split_next_write_for_tests(run_id: &str) -> std::sync::Arc<WriteSplit> {
    let split = std::sync::Arc::new(WriteSplit {
        reached: tokio::sync::Notify::new(),
        go: tokio::sync::watch::channel(false).0,
        wrote_result: std::sync::Mutex::new(None),
        rest_failed: std::sync::Mutex::new(None),
    });
    WRITE_SPLITS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(run_id.to_owned(), split.clone());
    split
}

#[cfg(feature = "live-test-endpoints")]
fn take_write_split(run_id: &str) -> Option<std::sync::Arc<WriteSplit>> {
    WRITE_SPLITS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(run_id)
}

/// Whether this pinned SDK gives an escalation review its answer as a validated structured
/// output on a disposable session. The product answers `true`; a test can turn it off to see
/// where a review goes when the SDK cannot (never to a prompt-only request).
#[cfg(feature = "live-test-endpoints")]
static STRUCTURED_OUTPUT_OFF: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Tests only, like the other `_for_tests` switches of this module.
#[cfg(feature = "live-test-endpoints")]
pub fn turn_off_structured_output_for_tests(off: bool) {
    STRUCTURED_OUTPUT_OFF.store(off, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(feature = "live-test-endpoints")]
fn structured_output_supported() -> bool {
    !STRUCTURED_OUTPUT_OFF.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(not(feature = "live-test-endpoints"))]
const fn structured_output_supported() -> bool {
    true
}

/// Whether this pinned SDK can search the web on a disposable session (the CLI's own `WebSearch`).
/// The product answers `true`; a test can turn it off to see where a search goes when the SDK
/// cannot (only to the profile the configuration names).
#[cfg(feature = "live-test-endpoints")]
static WEB_SEARCH_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Tests only, like the other `_for_tests` switches of this module.
#[cfg(feature = "live-test-endpoints")]
pub fn turn_off_web_search_for_tests(off: bool) {
    WEB_SEARCH_OFF.store(off, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(feature = "live-test-endpoints")]
fn web_search_supported() -> bool {
    !WEB_SEARCH_OFF.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(not(feature = "live-test-endpoints"))]
const fn web_search_supported() -> bool {
    true
}

#[cfg(test)]
pub(crate) use hub::is_deleted as run_is_deleted;
pub use session::{
    AuthLaunch, BridgeConfig, BridgeError, BridgeIdentity, BridgeSession, DEFAULT_MCP_TIMEOUT_MS,
    DarwinProc, HostProc, LinuxProc, LoopbackUpstream, ProcId, ProcSource, ProcStat,
    RETIRE_DEADLINE, ReadyInfo, RetireError, Retired, StartupTimings, TreeWatch,
};
pub use session::{BoundaryProbes, ProbeFinding};
pub use signals::{SdkSignal, SdkSignalEvent, subscribe_signals};
#[cfg(feature = "live-test-endpoints")]
pub use stop::{
    IdentityRecord, RecordFault, RecordHold, StopHoldView, fail_next_identity_read_for_tests,
    fail_next_record_read_for_tests, fail_tree_capture_for_tests, hold_launch_records_for_tests,
    refuse_stop_for_tests, script_launch_record_faults_for_tests, stop_hold_for_tests,
};
pub use stop::{
    STOP_UNCONFIRMED_TAG, STOP_UNREADABLE_TAG, StopCause, StopEvidence, StopRefusal,
    confirm_stopped, current_refusal, grant_continue, held_restart,
};

/// The loopback stand-in of the official hosts that every live launch of this process goes to
/// while a test has set one. Exists only under the `live-test-endpoints` feature, which no
/// product build carries (`scripts/check-live-endpoints-absent.sh`); no configuration reaches
/// it.
#[cfg(feature = "live-test-endpoints")]
static LIVE_REDIRECT: std::sync::Mutex<Option<LoopbackUpstream>> = std::sync::Mutex::new(None);

/// Sends every live launch of this process to `upstream` (`None` restores the official hosts).
/// Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn redirect_live_launches_to(upstream: Option<LoopbackUpstream>) {
    *LIVE_REDIRECT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = upstream;
}

/// Lets the product client open a stand-in bundle that is not inside the Nix store (a test
/// puts an identifying value on a real stderr with one). Tests only, like the redirect above.
#[cfg(feature = "live-test-endpoints")]
pub fn open_bundles_outside_the_store_for_tests(allowed: bool) {
    OUTSIDE_STORE.store(allowed, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(feature = "live-test-endpoints")]
static OUTSIDE_STORE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(feature = "live-test-endpoints")]
fn bundles_outside_the_store_allowed() -> bool {
    OUTSIDE_STORE.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(not(feature = "live-test-endpoints"))]
const fn bundles_outside_the_store_allowed() -> bool {
    false
}

/// Makes every launch of this process fail at the spawn of its child, once the spawn was noted
/// as tried: a stand-in for a spawn whose error does not prove that no process exists (the exec
/// confirmed and the monitoring of the child then failing). Tests only, like the redirect above.
#[cfg(feature = "live-test-endpoints")]
pub fn fail_the_spawn_for_tests(fail: bool) {
    SPAWN_FAILS.store(fail, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(feature = "live-test-endpoints")]
static SPAWN_FAILS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(feature = "live-test-endpoints")]
fn spawn_fails_for_tests() -> bool {
    SPAWN_FAILS.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(not(feature = "live-test-endpoints"))]
const fn spawn_fails_for_tests() -> bool {
    false
}

#[cfg(feature = "live-test-endpoints")]
fn redirect_for_tests(profile: LiveProfile) -> LiveProfile {
    let redirect = LIVE_REDIRECT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    match redirect {
        Some(upstream) => profile.redirected_to(upstream),
        None => profile,
    }
}

#[cfg(not(feature = "live-test-endpoints"))]
const fn redirect_for_tests(profile: LiveProfile) -> LiveProfile {
    profile
}

/// The digest of the effective tool catalog a session is started with (the tools, in order, as
/// the bridge is given them). A run's binding records it, and a restart's consumed tool
/// evidence names the old and the new one, so the SDK client can tie the evidence to the
/// catalogs it actually resumes from and sends.
#[must_use]
pub fn effective_catalog_digest(tools: &[crate::ToolSpec]) -> String {
    convert::catalog_digest(tools)
}
