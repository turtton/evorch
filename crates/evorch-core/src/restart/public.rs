//! Public restart adapter. Capability/production installation belongs to 5a-V.
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
#[path = "public/settings.rs"]
mod settings;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub use settings::RestartSettings;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
#[path = "public/resolver.rs"]
mod resolver;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
#[path = "public/update.rs"]
mod update;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub use update::{LedgerSource, UpdateCatalog, UpdateService};
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
#[path = "public/recipes.rs"]
mod recipes;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
use super::RestartCoordinator;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub use recipes::*;
/// The restart leaf the product installs on Linux and aarch64-darwin: it answers the management
/// status and offers no planned restart.
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
#[path = "public/status_only.rs"]
pub mod status_only;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use status_only::*;
#[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
#[path = "public/unsupported.rs"]
mod unsupported;
#[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
pub use unsupported::*;
