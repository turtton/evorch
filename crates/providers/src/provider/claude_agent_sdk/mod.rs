//! Claude Agent SDK backend of `anthropic-subscription` (ADR 0048): the resident
//! bridge (launch, frame pipe, cancellation, the host-answers-the-call wait) and
//! the provider client that serves a run's inference from it. Only an explicit
//! configuration reaches it: either the offline loopback mock, or a dedicated profile's
//! credential store with the official destinations (and no way to name another).

mod auth;
mod auth_store;
mod billing;
mod bundle;
mod client;
mod convert;
mod hub;
mod input_report;
mod intent;
mod limits;
pub mod measure;
mod protocol;
mod resident;
mod session;
mod signals;
mod store;

pub use auth::{AccountId, AuthKind, AuthRefusal, LiveProfile, ProfileProblem};
pub use bundle::{BridgeBundle, BundleError};
pub use client::{
    ClaudeAgentSdkClient, LocalProblem, OFFLINE_ACCOUNT_ID, SdkLaunch, SdkSettings, local_preflight,
};
#[cfg(feature = "live-test-endpoints")]
pub use hub::retire_with_proc_source_for_tests;
pub use hub::{
    AdoptError, CloseError, ClosedBoundary, LaunchFailure, LaunchFailureNote, RecordProbeError,
    RunEnd, SessionRecord, StagedCandidate, UnsentBoundary, UnsentError,
    acknowledge_first_response, close_unsent_boundary, forget_run, holds_session_record,
    install_host_services, live_sessions, release_run, release_runs_confirmed, run_copy_dir,
    session_record_of, suspend_all, take_launch_failure, unconfirmed_children, unsent_boundary,
    wait_retired,
};
pub use limits::{
    ASSUMED_OUTPUT_UPPER, EFFORT_MODELS, OUTPUT_UPPER_ROWS, PINNED_CLAUDE_CODE, SDK_EFFORTS,
    effort_levels, output_upper,
};
pub use protocol::{
    AccountProof, AccountReport, BridgeFrame, CatalogTool, FrameReader, HostFrame, Isolation,
    MAX_FRAME_BYTES, McpServerStatus, ModelUsageSeen, PROTOCOL_VERSION, ProtocolError, ToolContent,
};
pub use resident::{
    ResidentFull, ResidentPermit, credential_check_peak, max_resident_sessions, resident_trees,
    set_max_resident_sessions,
};

pub use session::{
    AuthLaunch, BridgeConfig, BridgeError, BridgeIdentity, BridgeSession, DEFAULT_MCP_TIMEOUT_MS,
    LinuxProc, LoopbackUpstream, ProcId, ProcSource, ProcStat, RETIRE_DEADLINE, ReadyInfo,
    RetireError, Retired, StartupTimings, TreeWatch,
};
pub use signals::{SdkSignal, SdkSignalEvent, subscribe_signals};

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
