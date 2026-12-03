//! Claude Agent SDK backend of `anthropic-subscription` (ADR 0048): the resident
//! bridge (launch, frame pipe, cancellation, the host-answers-the-call wait) and
//! the provider client that serves a run's inference from it. Only an explicit
//! offline configuration reaches it: the upstream is a loopback mock.

mod bundle;
mod client;
mod convert;
mod hub;
mod protocol;
mod session;

pub use bundle::{BridgeBundle, BundleError};
pub use client::{ClaudeAgentSdkClient, SdkSettings};
pub use hub::{install_host_services, live_sessions, release_run, wait_retired};
pub use protocol::{
    BridgeFrame, CatalogTool, FrameReader, HostFrame, Isolation, MAX_FRAME_BYTES, McpServerStatus,
    PROTOCOL_VERSION, ProtocolError, ToolContent,
};
pub use session::{
    BridgeConfig, BridgeError, BridgeIdentity, BridgeSession, DEFAULT_MCP_TIMEOUT_MS,
    LoopbackUpstream, ReadyInfo, StartupTimings,
};
