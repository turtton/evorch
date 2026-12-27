//! Directory listings that stop as soon as a bound is crossed.

use std::ffi::OsString;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStringExt;
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::{Dir, FileType};

use crate::sync::{EnumerateError, LimitKind, Limits};

pub(super) enum ListError {
    Refused(EnumerateError),
    Io(io::ErrorKind),
}

/// The names read so far and the names still held, for all directory listings of one
/// enumeration.
#[derive(Default)]
pub(in crate::sync) struct NameBudget {
    visited: u64,
    pending: u64,
}

impl NameBudget {
    /// Counts one name read from a listing, unless the enumeration is cancelled.
    pub(super) fn read(
        &mut self,
        limits: &Limits,
        cancel: &AtomicBool,
    ) -> Result<(), EnumerateError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(EnumerateError::Cancelled);
        }
        self.visited += 1;
        if self.visited > limits.max_visited_names {
            return Err(EnumerateError::LimitExceeded {
                limit: LimitKind::VisitedNames,
                max: limits.max_visited_names,
            });
        }
        Ok(())
    }

    /// The names of `dir` without `.` and `..`, in byte order, each with the type the listing
    /// gives, which may be unknown. The caller hands the count back with
    /// [`NameBudget::release`] once it has dropped them.
    pub(super) fn list(
        &mut self,
        dir: &impl AsFd,
        limits: &Limits,
        cancel: &AtomicBool,
    ) -> Result<Vec<(OsString, FileType)>, ListError> {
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
            self.read(limits, cancel).map_err(ListError::Refused)?;
            self.pending += 1;
            if self.pending > limits.max_pending_names {
                return Err(over(LimitKind::PendingNames, limits.max_pending_names));
            }
            names.push((OsString::from_vec(name.to_vec()), entry.file_type()));
        }
        names.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        Ok(names)
    }

    pub(super) fn release(&mut self, count: u64) {
        self.pending = self.pending.saturating_sub(count);
    }
}
