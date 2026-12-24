//! A request that needs a new or resumed Claude Agent SDK session takes its place in the resident
//! table before it sends anything (ADR 0048, K18). When the table is full it waits in line.
//!
//! What a waiting request does, and does not do, is fixed here:
//!
//! * Nothing of the run changes while it waits: no pin is written to the run's real affinity (the
//!   route and the backend are worked out on a copy, [`PendingPins`]), no boundary is offered, no
//!   input is recorded and nothing is sent.
//! * It holds neither a request slot (`max_concurrent_requests`) nor the run's hub slot: the slot
//!   is given back before the wait, and the hub knows the run only by a preparation marker.
//! * It leaves the line when a quiesce wants an acknowledgement from the run, if its place was not
//!   granted yet (the withdrawal is decided under the queue's lock by [`LaunchTicket::withdraw`]).
//!
//! The place the request is given belongs to one attempt: [`PlacedClient`] hands it to the first
//! `stream` of the client and to nothing else.

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use event_bus::{Event, EventBus, LifecycleEvent, RunActivity};
use futures_util::StreamExt;
use providers::{
    ChatRequest, ChatResponse, ProviderAuth, ProviderCapabilities, ProviderClient, ProviderError,
    SideQuestion, StreamEvent, stream::DeltaStream,
};
use providers::{LaunchAdmission, PreparedLaunch, ResidentLaunchHost};
use routing::SessionAffinity;

use super::ProviderReservation;
use crate::MainCall;
use crate::RuntimeError;

/// Where a request's route and backend choices are written: on a copy of the run's own entries
/// while the request has not been given its place, and on the real affinity once it has. A
/// request that waits changes nothing the run's other requests decide from.
pub(super) struct PendingPins<'a> {
    real: &'a Mutex<SessionAffinity>,
    run_id: String,
    scratch: SessionAffinity,
    base: SessionAffinity,
    state: PinState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PinState {
    Active,
    Parked,
    Done,
}

impl<'a> PendingPins<'a> {
    pub(super) fn new(real: &'a Mutex<SessionAffinity>, run_id: &str) -> Self {
        let base = run_scoped(&real.lock().unwrap_or_else(PoisonError::into_inner), run_id);
        Self {
            real,
            run_id: run_id.to_owned(),
            scratch: base.clone(),
            base,
            state: PinState::Active,
        }
    }

    /// The copy the request's resolution and backend choice work on.
    pub(super) fn scratch(&mut self) -> &mut SessionAffinity {
        &mut self.scratch
    }

    /// Whether the copy still stands in for the real affinity.
    pub(super) fn is_active(&self) -> bool {
        self.state != PinState::Done
    }

    /// Writes what the request's resolution added to the copy into the real affinity, once: a
    /// chain pin that differs from the one the run had, and a backend choice it did not have
    /// (which never overwrites). A second call, and a call after a discard, do nothing.
    pub(super) fn commit(&mut self) {
        if self.state == PinState::Done {
            return;
        }
        self.state = PinState::Done;
        let mut real = self.real.lock().unwrap_or_else(PoisonError::into_inner);
        for (chain, pin) in self.scratch.pins(&self.run_id) {
            if self.base.pinned(&self.run_id, &chain) != Some(&pin) {
                real.pin(&self.run_id, &chain, pin);
            }
        }
        for (profile, backend) in self.scratch.backends(&self.run_id) {
            if self.base.backend(&self.run_id, &profile).is_none() {
                real.pin_backend(&self.run_id, &profile, backend);
            }
        }
    }

    /// The request waits: nothing is written until it is given its place.
    pub(super) fn park(&mut self) {
        if self.state == PinState::Active {
            self.state = PinState::Parked;
        }
    }

    /// The request left without a place: nothing is written, ever.
    pub(super) fn discard(&mut self) {
        self.state = PinState::Done;
    }
}

impl Drop for PendingPins<'_> {
    fn drop(&mut self) {
        // An exit before the request took its place keeps what resolution has always pinned; a
        // request that is dropped while it waits (a cancel) writes nothing.
        if self.state == PinState::Active {
            self.commit();
        }
    }
}

/// The part of `real` that belongs to `run_id`: its chain pins, its backend choices and where its
/// SDK first answered.
fn run_scoped(real: &SessionAffinity, run_id: &str) -> SessionAffinity {
    let mut copy = SessionAffinity::default();
    for (chain, pin) in real.pins(run_id) {
        copy.pin(run_id, &chain, pin);
    }
    for (profile, backend) in real.backends(run_id) {
        copy.pin_backend(run_id, &profile, backend);
    }
    for (profile, end) in real.first_sdk_ends(run_id) {
        copy.record_first_sdk_end(run_id, &profile, end);
    }
    copy
}

/// Tells the clients that read the run's summary to read it again, when it starts and when it
/// stops waiting for a resident place. Registered in the table first (the status reads it there),
/// announced after.
pub(super) struct ResidentWaitShown<'a> {
    run_id: &'a str,
    bus: Option<&'a EventBus>,
}

impl<'a> ResidentWaitShown<'a> {
    pub(super) fn begin(run_id: &'a str, bus: Option<&'a EventBus>) -> Self {
        let shown = Self { run_id, bus };
        shown.announce();
        shown
    }

    fn announce(&self) {
        if let Some(bus) = self.bus {
            bus.emit(Event::new(LifecycleEvent::RunProgress {
                run_id: self.run_id.to_owned(),
                activity: RunActivity::Model,
                compaction_operation_id: None,
                context: None,
            }));
        }
    }
}

impl Drop for ResidentWaitShown<'_> {
    fn drop(&mut self) {
        self.announce();
    }
}

/// Resolves while the call may leave its wait, never for a call that cannot.
async fn yield_requested(call: &MainCall) {
    match &call.resident_yield {
        Some(signal) => signal.requested().await,
        None => std::future::pending().await,
    }
}

/// Takes a place for the run's request from `host`, waiting in line when the table is full.
///
/// `None` when the run needs no place from here (it has a session, a request in flight, a stop or
/// a deletion in progress, or a place of its own): the request takes today's path. The pins are
/// committed on every way out that gives the request its place or none at all.
///
/// # Errors
/// [`RuntimeError::ResidentWithdrawn`] when a quiesce wanted an acknowledgement while the request
/// waited and its place was not granted; the run's stall text as a model error when no place came
/// for the stall limit. Nothing was sent, offered or recorded in either case.
///
/// `unbounded` is for a restart summary (EX-1): its queue entry never stalls, so only a place or
/// the quiesce's withdrawal ends the wait (and the caller's drop of this future).
pub(super) async fn admit(
    host: &dyn ResidentLaunchHost,
    run_id: &str,
    call: &MainCall,
    pins: &mut PendingPins<'_>,
    reservation: &mut Option<ProviderReservation>,
    bus: Option<&EventBus>,
    unbounded: bool,
) -> Result<Option<PreparedLaunch>, RuntimeError> {
    let Some(guard) = host.prepare_launch(run_id) else {
        pins.commit();
        return Ok(None);
    };
    let admission = if unbounded {
        host.admit_or_queue_unbounded(run_id)
    } else {
        host.admit_or_queue(run_id)
    };
    match admission {
        LaunchAdmission::Admitted(place) => {
            pins.commit();
            Ok(Some(PreparedLaunch { guard, place }))
        }
        LaunchAdmission::Queued(mut ticket) => {
            // The request slot goes back first: nothing waits for a resident place while it
            // holds a place of another kind.
            *reservation = None;
            pins.park();
            let _shown = ResidentWaitShown::begin(run_id, bus);
            let granted = loop {
                tokio::select! {
                    biased;
                    granted = ticket.wait() => break granted,
                    () = yield_requested(call) => {
                        if ticket.withdraw() {
                            pins.discard();
                            return Err(RuntimeError::ResidentWithdrawn);
                        }
                    }
                }
            };
            match granted {
                Ok(place) => {
                    pins.commit();
                    Ok(Some(PreparedLaunch { guard, place }))
                }
                Err(stall) => {
                    pins.discard();
                    drop(guard);
                    Err(RuntimeError::Model { reason: stall })
                }
            }
        }
    }
}

/// A client that gives its first `stream` the launch the request prepared, and every other call
/// the client it wraps: the retry of a prompt-only resend takes today's path. A launch that was
/// never used goes back when this is dropped: the marker is removed and the place is counted
/// back once.
pub(super) struct PlacedClient {
    raw: Arc<dyn ProviderClient>,
    launch: Mutex<Option<PreparedLaunch>>,
}

impl PlacedClient {
    pub(super) fn new(raw: Arc<dyn ProviderClient>, launch: PreparedLaunch) -> Self {
        Self {
            raw,
            launch: Mutex::new(Some(launch)),
        }
    }
}

#[async_trait]
impl ProviderClient for PlacedClient {
    async fn resolve_responses_scope(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<Option<providers::ResolvedResponsesScope>, ProviderError> {
        self.raw.resolve_responses_scope(auth, request).await
    }

    async fn attribute_refusal(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<Option<String>, ProviderError> {
        self.raw.attribute_refusal(auth, request).await
    }

    fn generation_refusal(&self, request: &ChatRequest) -> Option<String> {
        self.raw.generation_refusal(request)
    }

    fn setup_readiness(&self) -> Result<(), providers::SetupProblem> {
        self.raw.setup_readiness()
    }

    fn unavailable_reason(&self) -> Option<String> {
        self.raw.unavailable_reason()
    }

    async fn list_models(&self, auth: &ProviderAuth) -> Result<Option<Vec<String>>, ProviderError> {
        self.raw.list_models(auth).await
    }

    async fn list_model_catalog(
        &self,
        auth: &ProviderAuth,
    ) -> Result<Option<Vec<providers::CodexModelInfo>>, ProviderError> {
        self.raw.list_model_catalog(auth).await
    }

    fn summary_boundary_host(&self) -> Option<&dyn providers::SummaryBoundaryHost> {
        self.raw.summary_boundary_host()
    }

    fn replays_compaction(&self) -> bool {
        self.raw.replays_compaction()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        self.raw.capabilities()
    }

    fn supports_structured_output(&self) -> bool {
        self.raw.supports_structured_output()
    }

    async fn supports_tool_choice_none(&self, request: &ChatRequest) -> bool {
        self.raw.supports_tool_choice_none(request).await
    }

    fn answers_side_questions_by_fork(&self) -> bool {
        self.raw.answers_side_questions_by_fork()
    }

    async fn answer_side_question(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
        side: SideQuestion,
    ) -> Result<ChatResponse, ProviderError> {
        self.raw.answer_side_question(auth, request, side).await
    }

    fn retry_policy(&self) -> providers::RetryPolicy {
        self.raw.retry_policy()
    }

    async fn send(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        let mut stream = self.stream(auth, request).await?;
        while let Some(event) = stream.next().await {
            if let StreamEvent::Completed { response } = event? {
                return Ok(response);
            }
        }
        Err(ProviderError::Request(
            "the step ended without a response".to_owned(),
        ))
    }

    async fn stream(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError> {
        let launch = self
            .launch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match (launch, self.raw.resident_launch_host()) {
            (Some(launch), Some(host)) => host.stream_placed(auth, request, launch).await,
            (_, _) => self.raw.stream(auth, request).await,
        }
    }
}
