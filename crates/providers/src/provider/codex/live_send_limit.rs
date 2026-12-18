//! A test-only, single-use limit on the requests a Codex client sends, for a one-off measurement
//! against the real service (the live review check of #1848).
//!
//! It sits at the one place every Responses request leaves the client (`post_response_once`):
//! each planned call has exactly one slot, and a slot is spent *before* its request is handed to
//! the network. A resend of any kind (an upstream retry, a retry after a 401, a request without
//! structured outputs) finds the slot spent and is refused, so the number of requests that can
//! reach the service is bounded by the plan, not by how the service answers.
//!
//! Nothing here is built without the `test-support` feature, no configuration or environment
//! value reaches it, and a client only uses it when one was attached explicitly.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use serde::Serialize;

use crate::{error::ProviderError, http::map_request_error, observe::AttemptObserver};

/// One planned logical call: a corpus case, the profile it is sent as, and its trial number.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct CallKey {
    pub case: String,
    pub profile: String,
    pub trial: u64,
}

/// What is known of one request that was handed to the limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SendOutcome {
    /// An HTTP response arrived, so the request certainly reached the service.
    Forwarded { status: u16 },
    /// It was refused and nothing was sent.
    Blocked,
    /// It may have been sent: the slot is spent and no response was seen (a failure while
    /// sending, or the call was dropped meanwhile).
    Unknown,
}

/// One request, by the same `request_id` the provider's attempt log uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SendRecord {
    /// The call that was armed when the request was made, if any.
    pub key: Option<CallKey>,
    pub request_id: String,
    pub destination: String,
    #[serde(flatten)]
    pub outcome: SendOutcome,
}

/// Why a call could not be started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeginError {
    /// An earlier refusal, redirect or unknown send stopped the whole measurement.
    Halted,
    /// Another call is still armed.
    Busy,
    /// The key is not in the plan.
    Unplanned,
    /// The call was started before.
    AlreadyStarted,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    Fresh,
    Armed,
    Spent,
}

#[derive(Default)]
struct State {
    slots: HashMap<CallKey, Slot>,
    armed: Option<CallKey>,
    halted: bool,
    records: Vec<SendRecord>,
}

/// The single-use slots of one measurement. Share it with every client of the measurement.
pub struct LiveSendLimit {
    state: Mutex<State>,
}

impl std::fmt::Debug for LiveSendLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveSendLimit").finish_non_exhaustive()
    }
}

impl LiveSendLimit {
    /// One slot for each of `planned`.
    ///
    /// # Errors
    /// A key that appears twice.
    pub fn new(planned: Vec<CallKey>) -> Result<Arc<Self>, CallKey> {
        let mut slots = HashMap::new();
        for key in planned {
            if slots.insert(key.clone(), Slot::Fresh).is_some() {
                return Err(key);
            }
        }
        Ok(Arc::new(Self {
            state: Mutex::new(State {
                slots,
                ..State::default()
            }),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Arms `key`: the next request this limit sees belongs to it, and is the only one it may
    /// send.
    ///
    /// # Errors
    /// See [`BeginError`].
    pub fn begin(&self, key: &CallKey) -> Result<(), BeginError> {
        let mut state = self.lock();
        if state.halted {
            return Err(BeginError::Halted);
        }
        if state.armed.is_some() {
            return Err(BeginError::Busy);
        }
        match state.slots.get_mut(key) {
            None => Err(BeginError::Unplanned),
            Some(slot) if *slot != Slot::Fresh => Err(BeginError::AlreadyStarted),
            Some(slot) => {
                *slot = Slot::Armed;
                state.armed = Some(key.clone());
                Ok(())
            }
        }
    }

    /// Disarms the current call and returns every request it made. A request whose outcome is
    /// still unknown stops the measurement: its slot is never given back.
    pub fn end(&self) -> Vec<SendRecord> {
        let mut state = self.lock();
        let Some(key) = state.armed.take() else {
            return Vec::new();
        };
        let records: Vec<_> = state
            .records
            .iter()
            .filter(|record| record.key.as_ref() == Some(&key))
            .cloned()
            .collect();
        if records
            .iter()
            .any(|record| record.outcome == SendOutcome::Unknown)
        {
            state.halted = true;
        }
        records
    }

    /// Whether a refusal, a redirect or an unknown send stopped the measurement.
    pub fn halted(&self) -> bool {
        self.lock().halted
    }

    /// Every request seen so far, in order.
    pub fn records(&self) -> Vec<SendRecord> {
        self.lock().records.clone()
    }

    /// (forwarded, unknown, blocked) so far. A request that may have been sent counts as sent:
    /// the cap on real sends is `forwarded + unknown`.
    pub fn counts(&self) -> (usize, usize, usize) {
        let state = self.lock();
        let count = |wanted: fn(&SendOutcome) -> bool| {
            state
                .records
                .iter()
                .filter(|record| wanted(&record.outcome))
                .count()
        };
        (
            count(|outcome| matches!(outcome, SendOutcome::Forwarded { .. })),
            count(|outcome| *outcome == SendOutcome::Unknown),
            count(|outcome| *outcome == SendOutcome::Blocked),
        )
    }

    /// Spends the armed call's slot for this request and records it as `Unknown`, in one step
    /// under one lock and before anything is awaited: a future dropped at any later point leaves
    /// the record behind. Refuses (and halts) when nothing is armed or the slot is spent.
    fn acquire(&self, request_id: &str, destination: &str) -> bool {
        let mut state = self.lock();
        let key = state.armed.clone();
        let spendable = !state.halted
            && key
                .as_ref()
                .and_then(|key| state.slots.get(key))
                .is_some_and(|slot| *slot == Slot::Armed);
        let outcome = if spendable {
            if let Some(slot) = key.as_ref().and_then(|key| state.slots.get_mut(key)) {
                *slot = Slot::Spent;
            }
            SendOutcome::Unknown
        } else {
            state.halted = true;
            SendOutcome::Blocked
        };
        state.records.push(SendRecord {
            key,
            request_id: request_id.to_owned(),
            destination: destination.to_owned(),
            outcome,
        });
        spendable
    }

    /// A response arrived for `request_id`.
    fn forwarded(&self, request_id: &str, status: u16, halt: bool) {
        let mut state = self.lock();
        if let Some(record) = state.records.iter_mut().find(|record| {
            record.request_id == request_id && record.outcome == SendOutcome::Unknown
        }) {
            record.outcome = SendOutcome::Forwarded { status };
        }
        state.halted |= halt;
    }

    fn halt(&self) {
        self.lock().halted = true;
    }
}

/// The client every limited request is sent with: the ordinary timeouts, and none of the things
/// that could send a second request or a request elsewhere: no redirect, no automatic retry, no
/// proxy (the environment's included), no kept connection.
///
/// # Errors
/// The client could not be built.
pub fn limited_client() -> Result<reqwest::Client, ProviderError> {
    crate::http::http_client_builder(None, Duration::from_secs(90))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .pool_max_idle_per_host(0)
        .build()
        .map_err(map_request_error)
}

/// Sends `request` if the armed call still has its slot, and otherwise fails without sending.
/// The failures are fixed `ProviderError::Request` texts, which no fallback, structured-output
/// downgrade or credential recovery reacts to.
pub(super) async fn send(
    limit: &LiveSendLimit,
    request: reqwest::Request,
    observer: &mut AttemptObserver,
) -> Result<reqwest::Response, ProviderError> {
    let request_id = observer.request_id().to_owned();
    if !limit.acquire(&request_id, request.url().as_str()) {
        observer.emit_started();
        let error = ProviderError::Request("live send limit: send refused".into());
        observer.emit_failed(&error);
        return Err(error);
    }
    observer.emit_started();
    let client = match limited_client() {
        Ok(client) => client,
        Err(error) => {
            limit.halt();
            observer.emit_failed(&error);
            return Err(ProviderError::Request(
                "live send limit: send outcome unknown".into(),
            ));
        }
    };
    match client.execute(request).await {
        Err(error) => {
            limit.halt();
            observer.emit_failed(&map_request_error(error));
            Err(ProviderError::Request(
                "live send limit: send outcome unknown".into(),
            ))
        }
        Ok(response) => {
            let status = response.status();
            limit.forwarded(&request_id, status.as_u16(), status.is_redirection());
            if status.is_redirection() {
                let error = ProviderError::Request("live send limit: redirect refused".into());
                observer.emit_failed(&error);
                return Err(error);
            }
            Ok(response)
        }
    }
}

#[cfg(test)]
#[path = "live_send_limit_tests.rs"]
mod tests;
