//! The provider boundary of cloud lanes (ADR 0056 §9).
//!
//! [`CloudProvider`] is the contract every provider implements, [`token`] handles the
//! provider token in the core's credential store, [`FlyProvider`] is Fly Sprites and
//! `local` (feature `test-support`) is the local provider of the contract tests. [`sync`] decides
//! which files of a project a sync may send.

mod error;
mod exec;
mod fly;
#[cfg(all(unix, feature = "test-support"))]
pub mod local;
mod provider;
pub mod sync;
pub mod token;
mod upload;

pub use config::CloudProviderKind as ProviderKind;
pub use error::{Capability, CloudError, CloudErrorKind, Op, UploadReject};
pub use exec::{ExecControl, ExecOutcome, ExecSpec, ExecStream, RelPath};
#[cfg(feature = "test-support")]
pub use fly::{ExecProbe, FlyTestEndpoints, ProbeEvent, SessionKind, WsConnect, WsStream};
pub use fly::{FlyOptions, FlyProvider};
pub use provider::{
    Capabilities, CheckpointId, CheckpointRef, CloudProvider, CreateSpec, EnvState, EnvironmentId,
    EnvironmentInfo, EnvironmentName, MachineCheck, SpendLimit, UsageEntry, UsageQuery,
    UsageReport,
};
