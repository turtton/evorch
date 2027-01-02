//! コマンドを隔離された環境で実行し、承認方針と資格情報を安全に扱う層です。

pub mod approval;
#[cfg(unix)]
pub mod attachments;
pub mod boundary;
#[cfg(unix)]
pub mod bwrap;
pub mod composition;
pub mod config;
mod cpu_budget;
pub mod credential;
#[cfg(unix)]
pub mod egress;
pub mod error;
pub mod exec;
#[cfg(all(test, unix))]
mod fake_bwrap;
pub mod group;
#[cfg(unix)]
pub mod inference;
#[cfg(all(feature = "keychain", unix))]
pub mod keychain;
pub mod ledger;
#[cfg(unix)]
pub mod minimal;
pub mod network;
pub mod owned;
#[cfg(unix)]
pub mod pinned;
pub mod planned;
pub mod platform;
pub mod policy;
#[cfg(all(unix, not(target_os = "linux")))]
mod process;
#[cfg(unix)]
pub mod scratch;
#[cfg(unix)]
pub mod seatbelt;
pub mod session;
#[cfg(unix)]
pub mod upload;

pub use approval::{ApprovalGate, ApprovalOutcome};

pub use boundary::{
    AllowedRegions, BoundaryRegion, BoundarySnapshot, FlagObservation, LiveFlag, LivePaths,
    PathAccess, RegionIdentity, SandboxBoundary, SnapshotRegion, ThreadReadDirectory,
    set_homebrew_regions,
};
#[cfg(unix)]
pub use bwrap::BwrapSandbox;
pub use composition::production_sandbox;
pub use config::SandboxConfig;
pub use cpu_budget::{ShellCpuBudget, ShellCpuPlacement};
pub use credential::{
    CredentialStore, FileCredentialStore, KeyringGate, Secret, open_default, open_keychain_only,
    open_keychain_only_gated,
};
pub use error::{CredentialError, SandboxError};
pub use exec::{CommandSpec, DirectSandbox, InheritedFds, Sandbox, WrappedCommand};
#[cfg(all(feature = "keychain", unix))]
pub use keychain::KeyringCredentialStore;
pub use ledger::{Admission, ChildId, ChildKind, SpawnError, SpawnLedger};
#[cfg(unix)]
pub use minimal::MinimalSandbox;
pub use network::NetworkPolicy;
pub use planned::PlannedSandbox;
pub use policy::{Action, ApprovalMode, ApprovalPolicy, Capabilities, PolicyDecision, resolve};
#[cfg(unix)]
pub use scratch::{BoundedError, BoundedRemoval, ScratchRoot};
pub use session::SessionError;
