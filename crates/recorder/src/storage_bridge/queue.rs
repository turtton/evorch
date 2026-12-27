//! Bound both the queued event count and bytes between the bus and the storage writer, cut
//! oversized accepted responses into storable rows, and shorten oversized display copies.

use std::{io, sync::Arc, time::Duration};

use event_bus::{Event, EventKind, MessageEvent, PresentedInput};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

use super::{PersistencePolicy, StorageBridgeMonitor, WriteRequest, monitor::PendingRegistration};

pub(super) const WRITE_QUEUE_CAPACITY: usize = 16_384;
const WRITE_QUEUE_BYTES: usize = 64 * 1024 * 1024;
/// How often the bridge warns about a backlogged writer and notices that the bus has no
/// producer left.
pub(super) const MONITOR_INTERVAL: Duration = Duration::from_millis(100);

pub(super) struct QueuedEvent {
    pub(super) event: Box<Event>,
    // Held only for their Drop. Fields drop in order: decrement observations before releasing
    // capacity to a waiting producer.
    _registration: PendingRegistration,
    _event_permit: OwnedSemaphorePermit,
    _byte_permit: OwnedSemaphorePermit,
}

// Width of one character inside a JSON string literal.
fn json_char_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\u{8}' | '\u{c}' | '\n' | '\r' | '\t' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// Splits `text` on character boundaries so each piece's JSON-escaped length is
/// at most `room`. `None` when a single character does not fit.
fn split_json_bounded(text: &str, room: usize) -> Option<Vec<&str>> {
    let mut pieces = Vec::new();
    let (mut start, mut used) = (0, 0);
    for (index, c) in text.char_indices() {
        let width = json_char_len(c);
        if width > room {
            return None;
        }
        if used + width > room {
            pieces.push(&text[start..index]);
            (start, used) = (index, 0);
        }
        used += width;
    }
    pieces.push(&text[start..]);
    Some(pieces)
}

// Count JSON escapes without allocating another full serialized payload.
fn json_len(value: &(impl serde::Serialize + ?Sized)) -> usize {
    #[derive(Default)]
    struct Counter(usize);
    impl io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter::default();
    if serde_json::to_writer(&mut counter, value).is_err() {
        // Let the storage writer report serialization failure.
        return usize::MAX;
    }
    counter.0
}

pub(super) struct EventQueue {
    requests: mpsc::Sender<WriteRequest>,
    event_budget: Arc<Semaphore>,
    byte_budget: Arc<Semaphore>,
    monitor: StorageBridgeMonitor,
    policy: PersistencePolicy,
    max_event_bytes: usize,
    redactor: secret_guard::SecretRedactor,
}

impl EventQueue {
    pub(super) fn new(
        requests: mpsc::Sender<WriteRequest>,
        monitor: StorageBridgeMonitor,
        policy: PersistencePolicy,
        max_event_bytes: u64,
    ) -> Self {
        Self {
            requests,
            event_budget: Arc::new(Semaphore::new(WRITE_QUEUE_CAPACITY)),
            byte_budget: Arc::new(Semaphore::new(WRITE_QUEUE_BYTES)),
            monitor,
            policy,
            max_event_bytes: usize::try_from(max_event_bytes).unwrap_or(usize::MAX),
            redactor: secret_guard::SecretRedactor::from_env(),
        }
    }

    pub(super) async fn push(&mut self, event: Event) -> Result<(), ()> {
        if self.policy.skip(&event, &self.monitor) {
            return Ok(());
        }
        match split_oversize(&event, self.max_event_bytes, &self.redactor) {
            Some(pieces) => {
                for piece in pieces {
                    self.push_stored(piece).await?;
                }
                Ok(())
            }
            None => self.push_stored(event).await,
        }
    }

    /// Reserves queue capacity for an event the policy keeps and sends it to the writer.
    async fn push_stored(&mut self, event: Event) -> Result<(), ()> {
        let serialized_bytes = json_len(&event);
        // A single over-budget event is admitted exclusively and then subjected
        // to the existing storage event-size limit; it cannot share the queue.
        let bytes = serialized_bytes.min(WRITE_QUEUE_BYTES) as u32;
        let permits = match self.try_reserve(bytes) {
            Some(permits) => permits,
            None => {
                tracing::debug!(target: "restart_drain", phase = "backpressure", capacity = WRITE_QUEUE_CAPACITY);
                let acquire = async {
                    let events = self
                        .event_budget
                        .clone()
                        .acquire_owned()
                        .await
                        .map_err(|_| ())?;
                    let bytes = self
                        .byte_budget
                        .clone()
                        .acquire_many_owned(bytes)
                        .await
                        .map_err(|_| ())?;
                    Ok::<_, ()>((events, bytes))
                };
                tokio::pin!(acquire);
                loop {
                    tokio::select! {
                        result = &mut acquire => break result?,
                        _ = self.requests.closed() => return Err(()),
                        _ = tokio::time::sleep(Duration::from_secs(5)) => self.monitor.warn_if_backlogged(),
                    }
                }
            }
        };
        let next = QueuedEvent {
            event: Box::new(event),
            _event_permit: permits.0,
            _byte_permit: permits.1,
            _registration: self.monitor.register(serialized_bytes),
        };
        tracing::trace!(target: "restart_drain", phase = "queue_pending", pending = self.monitor.snapshot().pending_events, capacity = WRITE_QUEUE_CAPACITY);
        self.send(next).await
    }

    fn try_reserve(&self, bytes: u32) -> Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)> {
        let events = self.event_budget.clone().try_acquire_owned().ok()?;
        let bytes = self
            .byte_budget
            .clone()
            .try_acquire_many_owned(bytes)
            .ok()?;
        Some((events, bytes))
    }

    async fn send(&self, event: QueuedEvent) -> Result<(), ()> {
        self.requests
            .send(WriteRequest::Event(event))
            .await
            .map_err(|_| ())
    }

    pub(super) async fn barrier(&mut self, reply: super::FlushReply) -> Result<(), ()> {
        self.requests
            .send(WriteRequest::Barrier(reply))
            .await
            .map_err(|_| ())
    }

    pub(super) async fn flush_usage(&mut self) -> Result<(), ()> {
        self.requests
            .send(WriteRequest::FlushUsage)
            .await
            .map_err(|_| ())
    }
}

/// How an oversized event is cut into storable rows.
enum Rows {
    /// `MessagePart`s that readers reassemble.
    Parts,
    /// Independent `ReasoningCompleted` rows.
    Observations,
}

/// Keeps the storage hard limit without dropping oversized accepted responses.
/// The whole text is scanned first: splitting must not hide a secret across
/// row boundaries. A hit stays whole for storage's ordinary fail-closed check.
pub(super) fn split_oversize(
    event: &Event,
    max_event_bytes: usize,
    redactor: &secret_guard::SecretRedactor,
) -> Option<Vec<Event>> {
    let (run_id, text, complete) = match &event.kind {
        EventKind::Message(MessageEvent::MessageCompleted { run_id, text }) => {
            (run_id.as_str(), text, Rows::Parts)
        }
        // An oversized observation becomes several rows of its own; no reader reassembles them.
        EventKind::Message(MessageEvent::ReasoningCompleted { run_id, text }) => {
            (run_id.as_str(), text, Rows::Observations)
        }
        // A display copy becomes one shorter row: the conversation keeps the full text.
        EventKind::Message(MessageEvent::InputPresented {
            run_id,
            source,
            text,
        }) => {
            let shortened =
                shorten_display_copy(event, run_id, source, text, max_event_bytes, redactor);
            return shortened.map(|event| vec![event]);
        }
        _ => return None,
    };
    let limit = max_event_bytes;
    if json_len(&event.kind) <= limit || redactor.detect(text).is_some() {
        return None;
    }
    let response_id = uuid::Uuid::new_v4().to_string();
    let row = |text: &str, index: usize, total: usize| {
        EventKind::Message(match complete {
            Rows::Parts => MessageEvent::MessagePart {
                run_id: run_id.to_owned(),
                response_id: response_id.clone(),
                text: text.to_owned(),
                index,
                total,
            },
            Rows::Observations => MessageEvent::ReasoningCompleted {
                run_id: run_id.to_owned(),
                text: text.to_owned(),
            },
        })
    };
    // Neither index nor total can exceed the original byte length.
    let room = limit.checked_sub(json_len(&row("", text.len(), text.len())))?;
    let pieces = split_json_bounded(text, room)?;
    let count = pieces.len();
    Some(
        pieces
            .into_iter()
            .enumerate()
            .map(|(index, piece)| Event {
                meta: event.meta.clone(),
                kind: row(piece, index, count),
            })
            .collect(),
    )
}

/// Cuts the text of an oversized `InputPresented` to what one row holds and records its full
/// size. None leaves the event as it is: it fits, or storage has to refuse it whole, because the
/// text holds a secret or not even an empty copy fits.
fn shorten_display_copy(
    event: &Event,
    run_id: &str,
    source: &PresentedInput,
    text: &str,
    limit: usize,
    redactor: &secret_guard::SecretRedactor,
) -> Option<Event> {
    if json_len(&event.kind) <= limit || redactor.detect(text).is_some() {
        return None;
    }
    let copy = |part: &str| {
        EventKind::Message(MessageEvent::InputPresented {
            run_id: run_id.to_owned(),
            source: PresentedInput {
                truncated_from_bytes: Some(text.len() as u64),
                ..source.clone()
            },
            text: part.to_owned(),
        })
    };
    let room = limit.checked_sub(json_len(&copy("")))?;
    let mut used = 0;
    let end = text
        .char_indices()
        .find(|(_, c)| {
            used += json_char_len(*c);
            used > room
        })
        .map_or(text.len(), |(index, _)| index);
    let kind = copy(&text[..end]);
    (json_len(&kind) <= limit).then(|| Event {
        meta: event.meta.clone(),
        kind,
    })
}

#[cfg(test)]
#[path = "queue_tests.rs"]
mod tests;
