//! Ordered, bounded FIFO shared by RunSSE and Run.
use super::{
    Proto, protocol_error,
    selection::{H2Failure, H2Target},
};
use crate::{ProviderError, observe::CursorTelemetry};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    task::{JoinError, JoinSet},
};

const QUEUE_CAPACITY: usize = 4;
pub(super) const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) enum Pending {
    Reply(Proto, Option<oneshot::Sender<()>>),
    // Holding a permit through the ACK keeps at most one heartbeat queued or in flight.
    Heartbeat(OwnedSemaphorePermit),
}

/// Owns the only writer from before the response's header wait until drain or cancellation.
/// JoinSet aborts on drop (including if the start future never produces a stream).
pub(super) struct Outbound {
    writer: JoinSet<Result<(), WriteError>>,
    queue: Option<mpsc::Sender<Pending>>,
    heartbeat: Arc<Semaphore>,
    telemetry: CursorTelemetry,
    h2: Option<H2Target>,
}

impl Outbound {
    pub(super) fn spawn<F>(
        telemetry: CursorTelemetry,
        run: impl FnOnce(mpsc::Receiver<Pending>) -> F,
    ) -> Self
    where
        F: Future<Output = Result<(), ProviderError>> + Send + 'static,
    {
        Self::spawn_inner(telemetry, None, |queue| {
            let future = run(queue);
            async move { future.await.map_err(WriteError::Provider) }
        })
    }

    pub(super) fn spawn_h2<F>(
        telemetry: CursorTelemetry,
        target: H2Target,
        run: impl FnOnce(mpsc::Receiver<Pending>) -> F,
    ) -> Self
    where
        F: Future<Output = Result<(), H2Failure>> + Send + 'static,
    {
        Self::spawn_inner(telemetry, Some(target), |queue| {
            let future = run(queue);
            async move { future.await.map_err(WriteError::H2) }
        })
    }

    fn spawn_inner<F>(
        telemetry: CursorTelemetry,
        h2: Option<H2Target>,
        run: impl FnOnce(mpsc::Receiver<Pending>) -> F,
    ) -> Self
    where
        F: Future<Output = Result<(), WriteError>> + Send + 'static,
    {
        let (send, receive) = mpsc::channel(QUEUE_CAPACITY);
        let mut writer = JoinSet::new();
        writer.spawn(run(receive));
        Self {
            writer,
            queue: Some(send),
            heartbeat: Arc::new(Semaphore::new(1)),
            telemetry,
            h2,
        }
    }

    pub(super) async fn enqueue(&mut self, message: Proto) -> Result<(), ProviderError> {
        self.enqueue_reply(Pending::Reply(message, None)).await
    }

    /// A diagnostic can check that its reply was acknowledged without blocking the reader.
    pub(super) async fn enqueue_with_receipt(
        &mut self,
        message: Proto,
    ) -> Result<oneshot::Receiver<()>, ProviderError> {
        let (ack, receipt) = oneshot::channel();
        self.enqueue_reply(Pending::Reply(message, Some(ack)))
            .await?;
        Ok(receipt)
    }

    async fn enqueue_reply(&mut self, reply: Pending) -> Result<(), ProviderError> {
        let queue = self.queue.as_ref().expect("cannot enqueue after drain");
        let pending = match queue.try_send(reply) {
            Ok(()) => return Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(self.failure().await),
            Err(mpsc::error::TrySendError::Full(pending)) => pending,
        };

        let _wait = self.telemetry.begin_queue_wait();
        tokio::select! {
            biased;
            exit = self.writer.join_next() => return Err(unexpected_exit(self.h2.as_ref(), exit)),
            slot = queue.reserve() => {
                if let Ok(permit) = slot {
                    permit.send(pending);
                    return Ok(());
                }
            }
        }
        // The receiver can close just before the task's result becomes available.
        // Recover the original error rather than reporting a closed channel.
        Err(unexpected_exit(
            self.h2.as_ref(),
            self.writer.join_next().await,
        ))
    }

    pub(super) fn heartbeat(&self) {
        let queue = self.queue.as_ref().expect("cannot enqueue after drain");
        if let Ok(pending) = self.heartbeat.clone().try_acquire_owned() {
            // Full queues backpressure required replies, not heartbeats.
            let _ = queue.try_send(Pending::Heartbeat(pending));
        }
    }

    pub(super) fn check(&mut self) -> Result<(), ProviderError> {
        match self.writer.try_join_next() {
            Some(exit) => Err(unexpected_exit(self.h2.as_ref(), Some(exit))),
            None => Ok(()),
        }
    }

    pub(super) async fn failure(&mut self) -> ProviderError {
        unexpected_exit(self.h2.as_ref(), self.writer.join_next().await)
    }

    pub(super) async fn finish(&mut self) -> Result<(), ProviderError> {
        drop(self.queue.take());
        match tokio::time::timeout(DRAIN_TIMEOUT, self.writer.join_next()).await {
            Ok(Some(Ok(Ok(())))) => Ok(()),
            Ok(exit) => Err(unexpected_exit(self.h2.as_ref(), exit)),
            Err(_) => Err(match &self.h2 {
                Some(target) => target.fail(H2Failure::DrainTimeout),
                None => ProviderError::Timeout,
            }),
        }
    }

    pub(super) fn cancel(&mut self) {
        self.writer.abort_all();
        drop(self.queue.take());
    }
}

enum WriteError {
    Provider(ProviderError),
    H2(H2Failure),
}

fn unexpected_exit(
    target: Option<&H2Target>,
    exit: Option<Result<Result<(), WriteError>, JoinError>>,
) -> ProviderError {
    match exit {
        Some(Ok(Err(WriteError::Provider(error)))) => error,
        // Only remember a failure the reader actually observes. Dropping a Run
        // aborts the writer without turning its own cancellation into a cooldown.
        Some(Ok(Err(WriteError::H2(error)))) => target.expect("H2 writer has a target").fail(error),
        _ => protocol_error("Cursor send writer stopped unexpectedly"),
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::status_error;
    use super::*;
    use tokio::time::Instant;

    #[tokio::test(start_paused = true)]
    async fn full_queue_wait_is_measured_and_wakes_with_the_original_error() {
        let (fail, gate) = oneshot::channel();
        let telemetry = CursorTelemetry::default();
        let started = Instant::now();
        let mut outbound = Outbound::spawn(telemetry.clone(), |queue| async move {
            let error = gate.await.unwrap();
            drop(queue);
            Err(error)
        });

        // The opening append is still held by the writer; exactly four replies fit.
        for _ in 0..4 {
            assert!(matches!(
                futures_util::poll!(std::pin::pin!(outbound.enqueue(Proto::new()))),
                std::task::Poll::Ready(Ok(())),
            ));
        }
        let mut full = std::pin::pin!(outbound.enqueue(Proto::new()));
        assert!(futures_util::poll!(&mut full).is_pending());
        tokio::time::advance(Duration::from_millis(7)).await;
        fail.send(status_error(503, "Cursor BidiAppend failed"))
            .unwrap();
        assert!(matches!(
            full.await,
            Err(ProviderError::Http { status: 503, .. })
        ));
        assert_eq!(telemetry.snapshot(started).receive_blocked_on_append_ms, 7);
    }

    #[tokio::test]
    async fn heartbeats_do_not_accumulate_while_an_ack_is_outstanding() {
        let (heartbeat_started, started) = oneshot::channel();
        let (ack, heartbeat_ack) = oneshot::channel();
        let mut outbound = Outbound::spawn(CursorTelemetry::default(), |mut queue| async move {
            let Pending::Heartbeat(permit) = queue.recv().await.unwrap() else {
                panic!("expected the first heartbeat");
            };
            heartbeat_started.send(()).unwrap();
            heartbeat_ack.await.unwrap();
            drop(permit);
            assert!(matches!(queue.recv().await, Some(Pending::Reply(_, _))));
            assert!(
                queue.recv().await.is_none(),
                "only one heartbeat was enqueued"
            );
            Ok(())
        });

        outbound.heartbeat();
        outbound.heartbeat(); // One is already queued or in flight.
        started.await.unwrap();
        outbound.heartbeat(); // The writer has dequeued it but not received the ACK.
        outbound.enqueue(Proto::new()).await.unwrap();
        ack.send(()).unwrap();
        outbound.finish().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn unfinished_drain_has_a_single_thirty_second_deadline() {
        let mut outbound = Outbound::spawn(CursorTelemetry::default(), |mut queue| async move {
            while queue.recv().await.is_some() {}
            std::future::pending().await
        });
        let mut finish = std::pin::pin!(outbound.finish());
        assert!(futures_util::poll!(&mut finish).is_pending());
        tokio::time::advance(Duration::from_secs(29)).await;
        assert!(futures_util::poll!(&mut finish).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(matches!(finish.await, Err(ProviderError::Timeout)));
    }
}
