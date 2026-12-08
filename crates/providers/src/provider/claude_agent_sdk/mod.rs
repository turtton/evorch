//! Claude Agent SDK backend of `anthropic-subscription` (ADR 0048): the resident
//! bridge (launch, frame pipe, cancellation, the host-answers-the-call wait) and
//! the provider client that serves a run's inference from it. Only an explicit
//! offline configuration reaches it: the upstream is a loopback mock.

mod auth;
mod auth_store;
mod bundle;
mod client;
mod convert;
mod hub;
mod input_report;
mod intent;
mod limits;
mod protocol;
mod session;
mod store;

pub use auth::{AccountId, AuthKind, AuthRefusal, LiveProfile, ProfileProblem};
pub use bundle::{BridgeBundle, BundleError};
pub use client::{ClaudeAgentSdkClient, OFFLINE_ACCOUNT_ID, SdkSettings};
pub use hub::{
    AdoptError, CloseError, ClosedBoundary, RecordProbeError, StagedCandidate, UnsentBoundary,
    UnsentError, close_unsent_boundary, forget_run, holds_session_record, install_host_services,
    live_sessions, release_run, run_copy_dir, suspend_all, unsent_boundary, wait_retired,
};
pub use limits::{
    ASSUMED_OUTPUT_UPPER, EFFORT_MODELS, OUTPUT_UPPER_ROWS, PINNED_CLAUDE_CODE, SDK_EFFORTS,
    effort_levels, output_upper,
};
pub use protocol::{
    AccountProof, AccountReport, BridgeFrame, CatalogTool, FrameReader, HostFrame, Isolation,
    MAX_FRAME_BYTES, McpServerStatus, PROTOCOL_VERSION, ProtocolError, ToolContent,
};
pub use session::{
    AuthLaunch, BridgeConfig, BridgeError, BridgeIdentity, BridgeSession, DEFAULT_MCP_TIMEOUT_MS,
    LinuxProc, LoopbackUpstream, ProcId, ProcSource, ProcStat, RETIRE_DEADLINE, ReadyInfo,
    RetireError, Retired, StartupTimings, TreeWatch,
};

/// The digest of the effective tool catalog a session is started with (the tools, in order, as
/// the bridge is given them). A run's binding records it, and a restart's consumed tool
/// evidence names the old and the new one, so the SDK client can tie the evidence to the
/// catalogs it actually resumes from and sends.
#[must_use]
pub fn effective_catalog_digest(tools: &[crate::ToolSpec]) -> String {
    convert::catalog_digest(tools)
}
