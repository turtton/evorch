//! The clock of cloud control. The actor reads the time only from here.

use std::future::{self, Future};
use std::pin::Pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::time::Instant;

/// A future owned by whoever awaits it.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait Clock: Send + Sync + 'static {
    /// The wall clock, in nanoseconds since the Unix epoch. Only for the times the ledger
    /// records.
    fn now_ns(&self) -> i64;

    /// The monotonic time since the origin of this clock. Every elapsed time is measured
    /// with it.
    fn instant(&self) -> Duration;

    /// Completes once [`instant`](Self::instant) has reached `at`. It is polled by the actor
    /// and by its probe tasks.
    fn wait_until(&self, at: Duration) -> BoxFuture<'static, ()>;
}

/// The clock of the machine. Waiting needs a Tokio runtime with its timer enabled.
#[derive(Debug, Clone, Copy)]
pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    #[must_use]
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now_ns(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| i64::try_from(elapsed.as_nanos()).ok())
            .unwrap_or_default()
    }

    fn instant(&self) -> Duration {
        self.origin.elapsed()
    }

    fn wait_until(&self, at: Duration) -> BoxFuture<'static, ()> {
        // A time too far to be represented is never reached.
        match self.origin.checked_add(at) {
            Some(deadline) => Box::pin(tokio::time::sleep_until(deadline)),
            None => Box::pin(future::pending()),
        }
    }
}
