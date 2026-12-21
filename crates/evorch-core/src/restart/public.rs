//! Public restart adapter. Capability/production installation belongs to 5a-V.
#[cfg(any(target_os = "linux", windows))]
mod recipes;
#[cfg(any(target_os = "linux", windows))]
use super::{RestartCoordinator, RestartId, RestartPhase, State};
#[cfg(any(target_os = "linux", windows))]
pub use recipes::*;
#[cfg(any(target_os = "linux", windows))]
#[path = "public/implementation.rs"]
mod implementation;
#[cfg(any(target_os = "linux", windows))]
pub use implementation::*;
#[cfg(not(any(target_os = "linux", windows)))]
#[path = "public/unsupported.rs"]
mod unsupported;
#[cfg(not(any(target_os = "linux", windows)))]
pub use unsupported::*;
