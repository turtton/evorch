//! Resident Claude Agent SDK bridge (ADR 0048): launch, frame pipe, cancellation
//! and the host-answers-the-call approval wait. It is not reachable from routing
//! or the default provider path; backend selection is a separate change.

mod bundle;
mod protocol;
mod session;

pub use bundle::{BridgeBundle, BundleError};
pub use protocol::{
    BridgeFrame, CatalogTool, FrameReader, HostFrame, Isolation, MAX_FRAME_BYTES, McpServerStatus,
    PROTOCOL_VERSION, ProtocolError, ToolContent,
};
pub use session::{
    BridgeConfig, BridgeError, BridgeIdentity, BridgeSession, DEFAULT_MCP_TIMEOUT_MS,
    LoopbackUpstream, ReadyInfo, StartupTimings,
};
