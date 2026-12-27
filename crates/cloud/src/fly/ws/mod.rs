//! Exec over the Sprites WebSocket API (ADR 0056).
//!
//! Sources (API version 2026-12-01, read 2026-12-26):
//! <https://docs.fly.io/sprites/api/2026-12-01>, "Open an exec session".
//!
//! One exec is one socket and one task that owns it. Nothing is re-sent or reattached: a
//! command that may have started and whose end was not proven is reported as such.

mod connect;
mod control;
mod guard;
mod session;
mod writer;

use tokio::sync::mpsc::UnboundedSender;

use crate::ExecOutcome;

#[cfg(feature = "test-support")]
pub(super) use connect::tls_config;
pub(super) use connect::{Dialer, Endpoint};
#[cfg(feature = "test-support")]
pub use connect::{WsConnect, WsStream};

/// Which of the two sessions of one exec an event belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    /// The directory check before the command.
    Prepare,
    /// The command itself.
    Main,
}

/// A step of an exec session that a test can wait for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeEvent {
    Opened,
    /// The next frame is being waited for.
    AwaitingSocket,
    EofSent,
    /// Bytes handed to the caller's stdout so far.
    StdoutWritten(u64),
    ExitAccepted(u8),
    WriterFailed,
    Decided(ExecOutcome),
    TaskEnded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecProbe {
    pub session: SessionKind,
    pub event: ProbeEvent,
}

/// Where the events of one session go; nowhere outside tests.
#[derive(Clone)]
pub(super) struct Probe {
    pub(super) session: SessionKind,
    pub(super) sender: Option<UnboundedSender<ExecProbe>>,
}

impl Probe {
    fn emit(&self, event: ProbeEvent) {
        if let Some(sender) = &self.sender {
            // A test that stopped listening changes nothing.
            let _ = sender.send(ExecProbe {
                session: self.session,
                event,
            });
        }
    }
}
