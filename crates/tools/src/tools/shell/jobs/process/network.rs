//! The normal shell supervisor owns this future. There is no system
//! shell, external HTTP client, inherited environment, or worker to reap.
use crate::network_guard::public::{Failure, PreparedRead};
use sandbox::{SpawnLedger, ledger::FenceState};
use tokio::{sync::watch, time::Instant};

#[derive(Debug, PartialEq, Eq)]
enum End {
    Response(Result<Vec<u8>, Failure>),
    Cancelled,
    TimedOut,
}

async fn supervise(
    ledger: &SpawnLedger,
    mut cancel: watch::Receiver<bool>,
    deadline: Instant,
    prepare: impl Future<Output = Result<PreparedRead, Failure>>,
) -> End {
    let mut fence = ledger.watch_fence();
    let control = cancel.clone();
    let closing = fence.clone();
    let check = || {
        let _admission = ledger.admit().map_err(|_| End::Cancelled)?;
        if *control.borrow() || *closing.borrow() != FenceState::Open {
            return Err(End::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(End::TimedOut);
        }
        Ok(())
    };
    let dispatch = async {
        if let Err(stopped) = check() {
            return stopped;
        }
        let read = match prepare.await {
            Ok(prepared) => prepared,
            Err(error) => return End::Response(Err(error)),
        };
        // Resolution can take arbitrarily long. Recheck the gate before
        // sending, without holding a spawn admission across network I/O.
        if let Err(stopped) = check() {
            return stopped;
        }
        End::Response(read.send().await)
    };
    tokio::select! {
        biased;
        _ = cancel.wait_for(|stop| *stop) => End::Cancelled,
        _ = fence.wait_for(|state| *state != FenceState::Open) => End::Cancelled,
        _ = tokio::time::sleep_until(deadline) => End::TimedOut,
        result = dispatch => result,
    }
}

#[cfg(windows)]
pub(super) async fn run(
    job: &super::Job,
    request: sandbox::network::PublicRead,
    cancel: watch::Receiver<bool>,
    timeout: Option<std::time::Duration>,
) -> super::Completion {
    use super::Completion;
    use crate::network_guard::NetworkGuard;
    // The supervisor's deadline includes DNS and response collection.
    let deadline = Instant::now() + timeout.expect("a public read has a finite job timeout");
    let ledger = job
        .ledger
        .as_ref()
        .expect("network job requires its run ledger");
    let result = supervise(ledger, cancel, deadline, async {
        let guard = NetworkGuard::for_public_read()?;
        guard.prepare_public(request).await
    })
    .await;
    job.mark_exited();
    let (status, exit_code, error) = match result {
        End::Cancelled => ("cancelled", None, None),
        End::TimedOut => ("timed_out", None, Some("HTTPS read timed out".to_owned())),
        End::Response(Ok(bytes)) => {
            for chunk in bytes.chunks(8192) {
                job.push(0, chunk);
            }
            ("completed", Some(0), None)
        }
        End::Response(Err(failure)) => {
            let diagnostic = failure.diagnostic();
            job.push(1, diagnostic.as_bytes());
            ("failed", Some(1), Some(diagnostic))
        }
    };
    Completion {
        status,
        exit_code,
        error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn closed_admission_and_cancellation_prevent_resolution() {
        for end in [End::Cancelled, End::TimedOut] {
            let ledger = SpawnLedger::new();
            let (_sender, cancel) = watch::channel(false);
            let mut deadline = Instant::now();
            if end == End::Cancelled {
                deadline += Duration::from_secs(10);
                ledger.close_fence();
            }
            assert_eq!(
                supervise(&ledger, cancel, deadline, async {
                    panic!("unexpected I/O")
                })
                .await,
                end
            );
        }
    }

    #[tokio::test]
    async fn cancellation_and_a_closing_fence_drop_resolution_before_send() {
        for close in [true, false] {
            let ledger = SpawnLedger::new();
            let (sender, cancel) = watch::channel(false);
            let end = Instant::now() + Duration::from_secs(5);
            let result = supervise(&ledger, cancel, end, async {
                if close {
                    ledger.close_fence();
                } else {
                    sender.send_replace(true);
                }
                std::future::pending().await
            })
            .await;
            assert_eq!(result, End::Cancelled);
        }
    }
}
