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
