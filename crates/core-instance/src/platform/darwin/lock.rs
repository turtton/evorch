//! The proof that this process holds the exclusive lifetime lock (ADR 0054 D1, gap 3).
use std::{fs::File, io};

/// Proves that the open file description behind `file` holds the exclusive `flock` by taking it
/// again without blocking. A description that already holds it keeps it; one that does not
/// cannot take it while another description holds it. If nobody held it, this takes it: either
/// way the process holds the exclusive lock when this returns `Ok`, which is what the single-core
/// guarantee needs. macOS has no `/proc/self/fdinfo` to read the lock table instead.
///
/// # Errors
/// Another description holds the lock (`WouldBlock`), or the call failed.
pub fn hold_exclusive(file: &File) -> io::Result<()> {
    rustix::fs::flock(file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .map_err(io::Error::from)
}
