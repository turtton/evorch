//! Claude Agent SDK backend of `anthropic-subscription` (ADR 0048): the resident
//! bridge (launch, frame pipe, cancellation, the host-answers-the-call wait) and
//! the provider client that serves a run's inference from it. Only an explicit
//! offline configuration reaches it: the upstream is a loopback mock.

mod bundle;
mod client;
mod convert;
mod hub;
mod input_report;
mod limits;
mod protocol;
mod session;
mod store;

pub use bundle::{BridgeBundle, BundleError};
pub use client::{ClaudeAgentSdkClient, OFFLINE_ACCOUNT_ID, SdkSettings};
pub use hub::{
    StagedCandidate, install_host_services, live_sessions, release_run, run_copy_dir, suspend_all,
    wait_retired,
};
pub use limits::{
    ASSUMED_OUTPUT_UPPER, EFFORT_MODELS, OUTPUT_UPPER_ROWS, PINNED_CLAUDE_CODE, SDK_EFFORTS,
    effort_levels, output_upper,
};
pub use protocol::{
    BridgeFrame, CatalogTool, FrameReader, HostFrame, Isolation, MAX_FRAME_BYTES, McpServerStatus,
    PROTOCOL_VERSION, ProtocolError, ToolContent,
};
pub use session::{
    BridgeConfig, BridgeError, BridgeIdentity, BridgeSession, DEFAULT_MCP_TIMEOUT_MS, LinuxProc,
    LoopbackUpstream, ProcId, ProcSource, ProcStat, RETIRE_DEADLINE, ReadyInfo, RetireError,
    Retired, StartupTimings, TreeWatch,
};
