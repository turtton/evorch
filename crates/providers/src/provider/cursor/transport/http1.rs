//! RunSSE receives on one request; a single owned writer serializes unary BidiAppend requests.
use super::super::{connections::ObservedHttp, rpc, status_error};
use super::{Proto, protocol_error, wire};
use crate::{ProviderError, http::map_request_error, observe::CursorTelemetry};
use event_bus::CursorHttpVersion;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    task::{JoinError, JoinSet},
};

const QUEUE_CAPACITY: usize = 4;
const APPEND_TIMEOUT: Duration = Duration::from_secs(30);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) async fn start(
    http: ObservedHttp,
    base_url: String,
    token: String,
    first: Proto,
    telemetry: &CursorTelemetry,
) -> Result<(reqwest::Response, Outbound), ProviderError> {
    let request_id = uuid::Uuid::new_v4().to_string();
    let run_request = rpc(
        &http.client,
        &base_url,
        &token,
        "/agent.v1.AgentService/RunSSE",
        "application/connect+proto",
    )
    .header("x-request-id", &request_id)
    .header("connect-accept-encoding", "identity")
    .body(wire::frame(&Proto::new().string(1, &request_id).0));
    let connections = http.connections.clone();
    let writer = Writer {
        http,
        base_url,
        token,
        request_id,
        telemetry: telemetry.clone(),
    };
    let mut outbound = Outbound::spawn(telemetry.clone(), |queue| writer.run(first, queue));
    // Some servers need the opening append before returning headers, but its
    // successful ACK is not a prerequisite to begin reading the response.
    let response = tokio::select! {
        biased;
        error = outbound.failure() => return Err(error),
        result = run_request.send() => result.map_err(map_request_error)?,
    };
    telemetry.note_run_response(
        http_version(response.version()),
        connections.note_response(&response),
    );
    if !response.status().is_success() {
        return Err(status_error(
            response.status().as_u16(),
            "Cursor RunSSE failed",
        ));
    }
    Ok((response, outbound))
}

enum Pending {
    Reply(Proto, Option<oneshot::Sender<()>>),
    // Holding a permit through the ACK keeps at most one heartbeat queued or in flight.
    Heartbeat(OwnedSemaphorePermit),
}

/// Owns the only writer from before RunSSE's header wait until drain or cancellation.
/// JoinSet aborts on drop (including if the start future never produces a stream).
pub(super) struct Outbound {
    writer: JoinSet<Result<(), ProviderError>>,
    queue: Option<mpsc::Sender<Pending>>,
    heartbeat: Arc<Semaphore>,
    telemetry: CursorTelemetry,
}

impl Outbound {
    fn spawn<F>(telemetry: CursorTelemetry, run: impl FnOnce(mpsc::Receiver<Pending>) -> F) -> Self
    where
        F: Future<Output = Result<(), ProviderError>> + Send + 'static,
    {
        let (send, receive) = mpsc::channel(QUEUE_CAPACITY);
        let mut writer = JoinSet::new();
        writer.spawn(run(receive));
        Self {
            writer,
            queue: Some(send),
            heartbeat: Arc::new(Semaphore::new(1)),
            telemetry,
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
            exit = self.writer.join_next() => return Err(unexpected_exit(exit)),
            slot = queue.reserve() => {
                if let Ok(permit) = slot {
                    permit.send(pending);
                    return Ok(());
                }
            }
        }
        // The receiver can close just before the task's result becomes available.
        // Recover the original error rather than reporting a closed channel.
        Err(unexpected_exit(self.writer.join_next().await))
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
            Some(exit) => Err(unexpected_exit(Some(exit))),
            None => Ok(()),
        }
    }

    pub(super) async fn failure(&mut self) -> ProviderError {
        unexpected_exit(self.writer.join_next().await)
    }

    pub(super) async fn finish(&mut self) -> Result<(), ProviderError> {
        drop(self.queue.take());
        match tokio::time::timeout(DRAIN_TIMEOUT, self.writer.join_next()).await {
            Ok(Some(Ok(result))) => result,
            Ok(exit) => Err(unexpected_exit(exit)),
            Err(_) => Err(ProviderError::Timeout),
        }
    }

    pub(super) fn cancel(&mut self) {
        self.writer.abort_all();
        drop(self.queue.take());
    }
}

fn unexpected_exit(exit: Option<Result<Result<(), ProviderError>, JoinError>>) -> ProviderError {
    match exit {
        Some(Ok(Err(error))) => error,
        _ => protocol_error("Cursor append writer stopped unexpectedly"),
    }
}

struct Writer {
    http: ObservedHttp,
    base_url: String,
    token: String,
    request_id: String,
    telemetry: CursorTelemetry,
}

impl Writer {
    async fn run(
        self,
        first: Proto,
        mut queue: mpsc::Receiver<Pending>,
    ) -> Result<(), ProviderError> {
        self.append(0, first).await?;
        let mut sequence = 1;
        while let Some(pending) = queue.recv().await {
            match pending {
                Pending::Reply(message, receipt) => {
                    self.append(sequence, message).await?;
                    if let Some(ack) = receipt {
                        let _ = ack.send(());
                    }
                }
                Pending::Heartbeat(_permit) => {
                    self.append(sequence, Proto::new().message(7, Proto::new()))
                        .await?;
                }
            }
            sequence += 1;
        }
        Ok(())
    }

    async fn append(&self, sequence: u64, message: Proto) -> Result<(), ProviderError> {
        let body = Proto::new()
            .message(2, Proto::new().string(1, &self.request_id))
            .integer(3, sequence)
            .bytes(4, message.0);
        let request = rpc(
            &self.http.client,
            &self.base_url,
            &self.token,
            "/aiserver.v1.BidiService/BidiAppend",
            "application/proto",
        )
        .header("x-request-id", &self.request_id)
        .timeout(APPEND_TIMEOUT)
        .body(body.0);
        let timer = self.telemetry.begin_append();
        let response = request.send().await;
        timer.finish();
        let response = response.map_err(map_request_error)?;
        self.http.connections.note_response(&response);
        if !response.status().is_success() {
            return Err(status_error(
                response.status().as_u16(),
                "Cursor BidiAppend failed",
            ));
        }
        Ok(())
    }
}

fn http_version(version: reqwest::Version) -> Option<CursorHttpVersion> {
    match version {
        reqwest::Version::HTTP_09 => Some(CursorHttpVersion::Http09),
        reqwest::Version::HTTP_10 => Some(CursorHttpVersion::Http10),
        reqwest::Version::HTTP_11 => Some(CursorHttpVersion::Http11),
        reqwest::Version::HTTP_2 => Some(CursorHttpVersion::Http2),
        reqwest::Version::HTTP_3 => Some(CursorHttpVersion::Http3),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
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
