//! Directory listings that stop as soon as a bound is crossed.

use std::ffi::OsString;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStringExt;
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::Dir;

use crate::sync::{EnumerateError, LimitKind, Limits};

pub(super) enum ListError {
    Refused(EnumerateError),
    Io(io::ErrorKind),
}

/// The names read so far and the names still held, for all directories of one walk.
#[derive(Default)]
pub(super) struct NameBudget {
    visited: u64,
    pending: u64,
}

impl NameBudget {
    /// The names of `dir` without `.` and `..`, in byte order. The caller hands the count back
    /// with [`NameBudget::release`] once it has dropped them.
    pub(super) fn list(
        &mut self,
        dir: &impl AsFd,
        limits: &Limits,
        cancel: &AtomicBool,
    ) -> Result<Vec<OsString>, ListError> {
        let io = |error: rustix::io::Errno| ListError::Io(io::Error::from(error).kind());
        let over = |limit, max| ListError::Refused(EnumerateError::LimitExceeded { limit, max });
        let mut listing = Dir::read_from(dir).map_err(io)?;
        let mut names = Vec::new();
        while let Some(entry) = listing.read() {
            let entry = entry.map_err(io)?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            if cancel.load(Ordering::Relaxed) {
                return Err(ListError::Refused(EnumerateError::Cancelled));
            }
            self.visited += 1;
            if self.visited > limits.max_visited_names {
                return Err(over(LimitKind::VisitedNames, limits.max_visited_names));
            }
            self.pending += 1;
            if self.pending > limits.max_pending_names {
                return Err(over(LimitKind::PendingNames, limits.max_pending_names));
            }
            names.push(OsString::from_vec(name.to_vec()));
        }
        names.sort_unstable();
        Ok(names)
    }

    pub(super) fn release(&mut self, count: u64) {
        self.pending = self.pending.saturating_sub(count);
    }
}
