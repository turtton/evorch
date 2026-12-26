//! Public restart adapter. Capability/production installation belongs to 5a-V.
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
use super::{RestartCoordinator, RestartId, RestartPhase, State};
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
#[path = "public/implementation.rs"]
mod implementation;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub use implementation::*;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
#[path = "public/recipes.rs"]
mod recipes;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub use recipes::*;
#[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
#[path = "public/unsupported.rs"]
mod unsupported;
#[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
pub use unsupported::*;
