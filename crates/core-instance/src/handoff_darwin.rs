//! The shutdown-signal entry policy and the Update probe's inheritance preflight on
//! aarch64-darwin; todo 43 BI-3 removed the exec, inspection and adoption.
use crate::platform::darwin::{process, signals, ticket};
use std::io;

/// The shutdown-signal policy established before the first thread: `SIGINT`, `SIGTERM` and the
/// signal reader's stop signal blocked on the only thread (every later thread inherits the mask)
/// and their default dispositions. There is deliberately no Drop that unblocks them.
pub struct BlockedShutdownSignals {
    _private: (),
}

impl BlockedShutdownSignals {
    /// # Errors
    /// The process already has another thread, or the mask or a disposition could not be set.
    pub fn at_entry() -> io::Result<Self> {
        signals::block_at_entry()?;
        Ok(Self { _private: () })
    }
}

/// Preflight the inheritance resources without changing flags: the descriptor listing and a pipe
/// for the ticket.
pub fn preflight_exec() -> io::Result<()> {
    let check = || -> io::Result<()> {
        process::descriptors()?;
        drop(ticket::write(&[])?);
        Ok(())
    };
    check().map_err(|e| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!("cannot guarantee handoff FD inheritance: {e}"),
        )
    })
}
