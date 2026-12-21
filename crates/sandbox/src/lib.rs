//! コマンドを隔離された環境で実行し、承認方針と資格情報を安全に扱う層です。

pub mod approval;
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
#[cfg(unix)]
pub mod inference;
#[cfg(feature = "keychain")]
pub mod keychain;
pub mod ledger;
#[cfg(unix)]
pub mod minimal;
pub mod network;
pub mod owned;
pub mod pinned;
pub mod planned;
pub mod platform;
pub mod policy;
#[cfg(not(target_os = "linux"))]
mod process;
pub mod scratch;
#[cfg(unix)]
pub mod seatbelt;
pub mod session;
pub mod upload;
#[cfg(windows)]
pub mod windows;

pub use approval::{ApprovalGate, ApprovalOutcome};

pub use boundary::{
    AllowedRegions, BoundaryRegion, BoundarySnapshot, LivePaths, PathAccess, RegionIdentity,
    SandboxBoundary, SnapshotRegion, ThreadReadDirectory,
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
#[cfg(feature = "keychain")]
pub use keychain::KeyringCredentialStore;
pub use ledger::{Admission, ChildId, ChildKind, SpawnError, SpawnLedger};
#[cfg(unix)]
pub use minimal::MinimalSandbox;
pub use network::NetworkPolicy;
pub use planned::PlannedSandbox;
pub use policy::{Action, ApprovalMode, ApprovalPolicy, Capabilities, PolicyDecision, resolve};
pub use scratch::{BoundedError, BoundedRemoval, ScratchRoot};
pub use session::SessionError;

/// Stage sensitive content under the caller's private directory. Even for
/// elevated tokens the file owner must be the current user.
fn private_temp_file(dir: &std::path::Path) -> std::io::Result<tempfile::NamedTempFile> {
    #[cfg(unix)]
    {
        tempfile::NamedTempFile::new_in(dir)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::*;
        tempfile::Builder::new().make_in(dir, |path| {
            windows_security::create_file(
                path,
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_DELETE,
                CREATE_NEW,
            )
        })
    }
}
