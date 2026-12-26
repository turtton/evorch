//! The provider boundary of cloud lanes (ADR 0056 §9).
//!
//! [`CloudProvider`] is the contract every provider implements, [`token`] handles the
//! provider token in the core's credential store, and `local` (feature `test-support`) is
//! the provider the contract tests run against. Nothing here talks to a real provider.

mod error;
mod exec;
#[cfg(all(unix, feature = "test-support"))]
pub mod local;
mod provider;
pub mod token;
mod upload;

pub use config::CloudProviderKind as ProviderKind;
pub use error::{Capability, CloudError, CloudErrorKind, Op, UploadReject};
pub use exec::{ExecControl, ExecOutcome, ExecSpec, ExecStream, RelPath};
pub use provider::{
    Capabilities, CheckpointId, CheckpointRef, CloudProvider, CreateSpec, EnvState, EnvironmentId,
    EnvironmentInfo, EnvironmentName, MachineCheck, SpendLimit, UsageEntry, UsageQuery,
    UsageReport,
};
