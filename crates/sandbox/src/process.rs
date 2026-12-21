//! Private non-Linux process backend. Linux ownership lives only in `owned`.

mod child;
pub(crate) use child::GroupChild;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::*;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::*;

/// What a started command still needs before it may run: on macOS the
/// launcher's handshake (ADR 0052, step 5), elsewhere nothing.
#[cfg(target_os = "macos")]
pub(crate) type Launch = crate::owned::launcher::Pending;
#[cfg(not(target_os = "macos"))]
pub(crate) type Launch = ();
