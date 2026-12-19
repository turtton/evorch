//! A main call that needs a new or resumed Claude Agent SDK session takes its place in the
//! resident table before it offers, records or sends anything, and waits in line when the table
//! is full. The SDK host is a fake: it counts what it is asked, and its tickets are granted,
//! stalled and dropped by the test.
//!
//! Every wait is event-driven: the fake ticket signals when it is first polled, the test grants or
//! stalls it, and a withdrawal is requested through a `ResidentYield` the test owns. Nothing
//! sleeps and nothing has a deadline.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use futures_util::future::BoxFuture;
use providers::{
    LaunchAdmission, LaunchPart, LaunchTicket, PrepareGuard, PreparedLaunch, QueuedLaunch,
    ResidentLaunchHost, ResolvedResponsesScope, ResponsesAccount, ResponsesDialect, RetryPolicy,
    StreamEvent,
};
use routing::factory::SubscriptionClients;
use tokio::sync::Notify;

use super::fallback::fixture_with_efforts;
use super::sdk_recovery::{cool_down, invocation, on_sdk, records, verified, work};
use super::*;
use crate::compose::resident_launch::PlacedClient;
use crate::{MainCall, ProviderCapacity, ProviderReservation, ResidentYield};

type Requests = Arc<Mutex<Vec<ChatRequest>>>;

/// Counts its own drop: what a guard or a place going back looks like to the test.
struct Probe(Arc<AtomicUsize>);

impl Drop for Probe {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// One queued entry of the fake host.
#[derive(Default)]
struct TicketState {
    place: Mutex<Option<LaunchPart>>,
    stall: Mutex<Option<String>>,
    wake: Notify,
    /// Signalled whenever the owner starts waiting.
    polled: Notify,
    withdrawn: AtomicBool,
    dropped: AtomicBool,
}

impl TicketState {
    fn grant(&self, places_dropped: &Arc<AtomicUsize>) {
        *self.place.lock().unwrap() = Some(LaunchPart::new(Probe(Arc::clone(places_dropped))));
        self.wake.notify_one();
    }

    fn stall(&self, text: &str) {
        *self.stall.lock().unwrap() = Some(text.to_owned());
        self.wake.notify_one();
    }
}

struct FakeTicket(Arc<TicketState>);

impl QueuedLaunch for FakeTicket {
    fn wait(&mut self) -> BoxFuture<'_, Result<LaunchPart, String>> {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            state.polled.notify_one();
            loop {
                let woken = state.wake.notified();
                if let Some(place) = state.place.lock().unwrap().take() {
                    return Ok(place);
                }
                if let Some(stall) = state.stall.lock().unwrap().take() {
                    return Err(stall);
                }
                woken.await;
            }
        })
    }

    fn withdraw(&mut self) -> bool {
        if self.0.place.lock().unwrap().is_some() {
            return false;
        }
        self.0.withdrawn.store(true, Ordering::SeqCst);
        true
    }
}

impl Drop for FakeTicket {
    fn drop(&mut self) {
        self.0.dropped.store(true, Ordering::SeqCst);
    }
}

/// What the fake host was asked, and what became of what it handed out.
#[derive(Default)]
struct HostState {
    /// `prepare_launch` answers `None`: the run needs no place from here.
    needs_nothing: AtomicBool,
    /// The next `admit_or_queue` queues on this ticket instead of admitting.
    ticket: Mutex<Option<Arc<TicketState>>>,
    /// The client resolves a responses scope.
    scoped: AtomicBool,
    prepares: AtomicUsize,
    admits: AtomicUsize,
    /// How many of the admissions were asked for a restart summary (no stall).
    unbounded_admits: AtomicUsize,
    guards_dropped: Arc<AtomicUsize>,
    places_dropped: Arc<AtomicUsize>,
    placed_streams: AtomicUsize,
    raw_streams: AtomicUsize,
    /// A placed stream signals `in_flight` and waits for `release_send` before it answers.
    hold_send: AtomicBool,
    in_flight: Notify,
    release_send: Notify,
    /// A placed stream fails with this error once.
    placed_failure: Mutex<Option<ProviderError>>,
}

impl HostState {
    fn queue_next(&self) -> Arc<TicketState> {
        let ticket = Arc::new(TicketState::default());
        *self.ticket.lock().unwrap() = Some(Arc::clone(&ticket));
        ticket
    }
}

struct FakeHost(Arc<HostState>);

#[async_trait]
impl ResidentLaunchHost for FakeHost {
    fn prepare_launch(&self, _run_id: &str) -> Option<PrepareGuard> {
        self.0.prepares.fetch_add(1, Ordering::SeqCst);
        (!self.0.needs_nothing.load(Ordering::SeqCst))
            .then(|| LaunchPart::new(Probe(Arc::clone(&self.0.guards_dropped))))
    }

    fn admit_or_queue(&self, _run_id: &str) -> LaunchAdmission {
        self.0.admits.fetch_add(1, Ordering::SeqCst);
        match self.0.ticket.lock().unwrap().take() {
            Some(ticket) => LaunchAdmission::Queued(LaunchTicket::new(FakeTicket(ticket))),
            None => LaunchAdmission::Admitted(LaunchPart::new(Probe(Arc::clone(
                &self.0.places_dropped,
            )))),
        }
    }

    fn admit_or_queue_unbounded(&self, run_id: &str) -> LaunchAdmission {
        self.0.unbounded_admits.fetch_add(1, Ordering::SeqCst);
        self.admit_or_queue(run_id)
    }

    async fn stream_placed(
        &self,
        _auth: &ProviderAuth,
        _request: &ChatRequest,
        launch: PreparedLaunch,
    ) -> Result<DeltaStream, ProviderError> {
        self.0.placed_streams.fetch_add(1, Ordering::SeqCst);
        // The session a launch starts keeps the place; the marker is used up.
        drop(launch.guard);
        drop(launch.place);
        if self.0.hold_send.load(Ordering::SeqCst) {
            self.0.in_flight.notify_one();
            self.0.release_send.notified().await;
        }
        match self.0.placed_failure.lock().unwrap().take() {
            Some(error) => Err(error),
            None => Ok(completed()),
        }
    }
}

fn completed() -> DeltaStream {
    Box::pin(futures_util::stream::once(async {
        Ok(StreamEvent::Completed {
            response: response(),
        })
    }))
}

/// A streaming client that is the SDK host of the fake.
struct HostedClient {
    host: FakeHost,
}

#[async_trait]
impl ProviderClient for HostedClient {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            streaming: true,
            tool_use: true,
            reasoning: false,
        }
    }

    async fn supports_tool_choice_none(&self, _request: &ChatRequest) -> bool {
        true
    }

    fn retry_policy(&self) -> RetryPolicy {
        RetryPolicy::no_retry()
    }

    async fn resolve_responses_scope(
        &self,
        _auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<Option<ResolvedResponsesScope>, ProviderError> {
        Ok(self.host.0.scoped.load(Ordering::SeqCst).then(|| {
            ResolvedResponsesScope::resolve(
                request,
                ResponsesDialect::Codex,
                Some("local"),
                "https://example.test/v1",
                ResponsesAccount::Codex {
                    identity: "account-a".into(),
                },
            )
        }))
    }

    fn resident_launch_host(&self) -> Option<&dyn ResidentLaunchHost> {
        Some(&self.host)
    }

    async fn send(
        &self,
        _auth: &ProviderAuth,
        _request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        Err(ProviderError::Request("send unsupported".to_owned()))
    }

    async fn stream(
        &self,
        _auth: &ProviderAuth,
        _request: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError> {
        self.host.0.raw_streams.fetch_add(1, Ordering::SeqCst);
        Ok(completed())
    }
}

struct Rig {
    model: Arc<RoutedModel>,
    hosts: Vec<Arc<HostState>>,
    requests: Vec<Requests>,
    bus: Arc<EventBus>,
}

/// `members` explicit-SDK profiles served by a fake host each. With `capacity` the profiles
/// are wrapped in it, as a core's are.
fn rig_of(members: usize, capacity: Option<&ProviderCapacity>) -> Rig {
    let (mut model, requests) = fixture_with_efforts(vec![None; members], &vec![None; members]);
    let mut hosts = Vec::new();
    for index in 0..members {
        let name = format!("profile-{index}");
        on_sdk(&mut model, &name);
        let state = Arc::new(HostState::default());
        let hosted: Arc<dyn ProviderClient> = Arc::new(HostedClient {
            host: FakeHost(Arc::clone(&state)),
        });
        let provider = model.providers.get_mut(&name).unwrap();
        if capacity.is_some() {
            provider.subscription = Some(SubscriptionClients {
                native: Arc::clone(&provider.client),
                sdk: hosted,
            });
        } else {
            provider.client = hosted;
        }
        hosts.push(state);
    }
    verified(&mut model);
    if let Some(capacity) = capacity {
        model = model.with_capacity(capacity.clone());
    }
    Rig {
        model: Arc::new(model),
        hosts,
        requests,
        bus: Arc::new(EventBus::new(64)),
    }
}

fn request() -> ChatRequest {
    ChatRequest {
        sdk_boundary: None,
        responses_replay: None,
        model: "m".into(),
        messages: Vec::new(),
        tools: Vec::new(),
        temperature: None,
        max_tokens: None,
        reasoning_effort: None,
        service_tier: None,
        access_program: None,
        output_schema: None,
        tool_choice: None,
        observation: None,
    }
}

type Outcome = Result<ChatResponse, RuntimeError>;

impl Rig {
    fn call(
        &self,
        run: &str,
        main: &Arc<MainCall>,
        reservation: Option<ProviderReservation>,
    ) -> tokio::task::JoinHandle<Outcome> {
        let model = Arc::clone(&self.model);
        let (run, main, bus) = (run.to_owned(), Arc::clone(main), Arc::clone(&self.bus));
        tokio::spawn(async move {
            model
                .complete_streaming_with_replay_reserved(
                    &invocation(&run),
                    Role::Worker,
                    &work(),
                    &[],
                    &bus,
                    &crate::ResponsesReplayState::default(),
                    reservation,
                    None,
                    &main,
                )
                .await
        })
    }

    fn raw_requests(&self) -> usize {
        self.requests
            .iter()
            .map(|seen| seen.lock().unwrap().len())
            .sum()
    }
}

/// A yield the test fires.
fn yielding() -> (Arc<MainCall>, Arc<Notify>) {
    let signal = Arc::new(Notify::new());
    let resident_yield = {
        let signal = Arc::clone(&signal);
        ResidentYield::new(move || {
            let signal = Arc::clone(&signal);
            async move { signal.notified().await }
        })
    };
    let call = MainCall {
        resident_yield: Some(resident_yield),
        ..MainCall::default()
    };
    (Arc::new(call), signal)
}

fn plain() -> Arc<MainCall> {
    Arc::new(MainCall::default())
}

const STALL: &str = "SDK session table full 30 min (1/1, 1 waiting): raise max_resident_sessions";

// Given: a main call with a request slot reserved for it, and a resident table that is full
// When: it queues
// Then: the request slot is back before the wait ends, and the call takes a slot again only after
//       its place is granted, sending once on the placed client
#[tokio::test]
async fn a_queued_request_gives_back_its_request_slot_and_takes_it_after_its_grant() {
    let capacity = ProviderCapacity::new();
    let rig = rig_of(1, Some(&capacity));
    let host = &rig.hosts[0];
    let ticket = host.queue_next();
    let reservation = ProviderReservation::new(capacity.try_acquire("profile-0").unwrap());
    assert_eq!(capacity.in_use("profile-0"), 1);

    let call = rig.call("run-1", &plain(), Some(reservation));
    ticket.polled.notified().await;
    assert_eq!(
        capacity.in_use("profile-0"),
        0,
        "nothing waits holding a slot"
    );
    assert_eq!(host.placed_streams.load(Ordering::SeqCst), 0);

    ticket.grant(&host.places_dropped);
    call.await.unwrap().expect("sent after its grant");
    assert_eq!(host.placed_streams.load(Ordering::SeqCst), 1);
    assert_eq!(host.raw_streams.load(Ordering::SeqCst), 0);
    assert_eq!(
        capacity.in_use("profile-0"),
        0,
        "the slot went back with the call"
    );
}

// Given: a launch prepared for a request
// When: its client streams twice, and in another case is dropped unused
// Then: only the first stream gets the launch and the second goes to the wrapped client; an
//       unused launch gives its marker and its place back exactly once
#[tokio::test]
async fn a_placed_client_hands_its_launch_to_the_first_stream_only() {
    let state = Arc::new(HostState::default());
    let raw: Arc<dyn ProviderClient> = Arc::new(HostedClient {
        host: FakeHost(Arc::clone(&state)),
    });
    let launch = || PreparedLaunch {
        guard: LaunchPart::new(Probe(Arc::clone(&state.guards_dropped))),
        place: LaunchPart::new(Probe(Arc::clone(&state.places_dropped))),
    };
    let auth = ProviderAuth::new("secret");
    let request = request();

    let placed = PlacedClient::new(Arc::clone(&raw), launch());
    let _ = placed.stream(&auth, &request).await.unwrap();
    assert_eq!(state.placed_streams.load(Ordering::SeqCst), 1);
    let _ = placed.stream(&auth, &request).await.unwrap();
    assert_eq!(state.placed_streams.load(Ordering::SeqCst), 1, "used up");
    assert_eq!(state.raw_streams.load(Ordering::SeqCst), 1);
    drop(placed);
    assert_eq!(state.guards_dropped.load(Ordering::SeqCst), 1);
    assert_eq!(state.places_dropped.load(Ordering::SeqCst), 1);

    let unused = PlacedClient::new(raw, launch());
    drop(unused);
    assert_eq!(state.guards_dropped.load(Ordering::SeqCst), 2);
    assert_eq!(state.places_dropped.load(Ordering::SeqCst), 2);
    assert_eq!(state.placed_streams.load(Ordering::SeqCst), 1);
}

// Given: a run the host says needs no place from here (it has a session, or is stopping)
// When: its main call is made
// Then: nobody is asked for a place, nothing is counted, and the request goes the usual way
#[tokio::test]
async fn a_run_that_needs_no_place_never_asks_the_queue() {
    let rig = rig_of(1, None);
    let host = &rig.hosts[0];
    host.needs_nothing.store(true, Ordering::SeqCst);

    rig.call("run-1", &plain(), None).await.unwrap().unwrap();
    assert_eq!(host.prepares.load(Ordering::SeqCst), 1);
    assert_eq!(host.admits.load(Ordering::SeqCst), 0);
    assert_eq!(host.raw_streams.load(Ordering::SeqCst), 1);
    assert_eq!(host.placed_streams.load(Ordering::SeqCst), 0);
}

// Given: a fresh run (no chain pin and no backend choice of its own), whose profile is
//        explicitly on the SDK, and a full table
// When: the request waits and then stalls, is cancelled, is granted, or fails after its grant
// Then: the run's pins are what they were before while it waits, after a stall and after a
//       cancel; after a grant they equal those of a run that did not wait; a failure after the
//       grant keeps them
#[tokio::test]
async fn a_waiting_request_changes_none_of_the_pins_its_run_decides_from() {
    let rig = rig_of(1, None);
    let host = &rig.hosts[0];
    assert_eq!(records(&rig.model, "run-1"), "[]", "precondition: no pins");

    // Waits, then stalls.
    let ticket = host.queue_next();
    let call = rig.call("run-1", &plain(), None);
    ticket.polled.notified().await;
    assert_eq!(records(&rig.model, "run-1"), "[]", "while it waits");
    ticket.stall(STALL);
    let stalled = call.await.unwrap().unwrap_err();
    assert_eq!(
        stalled,
        RuntimeError::Model {
            reason: STALL.to_owned()
        }
    );
    assert_eq!(records(&rig.model, "run-1"), "[]", "after the stall");
    assert_eq!(host.guards_dropped.load(Ordering::SeqCst), 1);

    // Waits, then is dropped (a cancel or a stop).
    let ticket = host.queue_next();
    let call = rig.call("run-1", &plain(), None);
    ticket.polled.notified().await;
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    assert_eq!(records(&rig.model, "run-1"), "[]", "after a cancel");
    assert!(ticket.dropped.load(Ordering::SeqCst), "the line is left");
    assert_eq!(host.guards_dropped.load(Ordering::SeqCst), 2);

    // Waits, then is granted: what a run that did not wait is left with.
    let ticket = host.queue_next();
    let call = rig.call("run-1", &plain(), None);
    ticket.polled.notified().await;
    ticket.grant(&host.places_dropped);
    call.await.unwrap().unwrap();
    rig.call("run-control", &plain(), None)
        .await
        .unwrap()
        .unwrap();
    let waited = records(&rig.model, "run-1");
    assert!(waited.contains("profile-0"), "{waited}");
    assert_eq!(waited, records(&rig.model, "run-control"));

    // Granted, then the send fails: what the attempt decided stays.
    let before = host.placed_streams.load(Ordering::SeqCst);
    let ticket = host.queue_next();
    *host.placed_failure.lock().unwrap() = Some(ProviderError::Timeout);
    let call = rig.call("run-2", &plain(), None);
    ticket.polled.notified().await;
    ticket.grant(&host.places_dropped);
    let _ = call.await.unwrap();
    assert_eq!(
        host.placed_streams.load(Ordering::SeqCst),
        before + 1,
        "the failed send was made"
    );
    assert!(records(&rig.model, "run-2").contains("profile-0"));
}

// Given: a run that already sent a turn (its checkpoint input is stored and not taken), and a
//        second member the request could fall back to
// When: its next request waits and stalls
// Then: nothing was offered, stored, sent or counted against the member: the stored input is as
//       it was, no request reached any client, and the error is the queue's own text, without a
//       fallback to the other member
#[tokio::test]
async fn a_stalled_request_leaves_the_checkpoint_and_the_members_alone() {
    let rig = rig_of(2, None);
    let host = &rig.hosts[0];
    rig.call("run-1", &plain(), None).await.unwrap().unwrap();
    let stored = format!(
        "{:?}",
        rig.model.checkpoint_inputs.lock().unwrap().get("run-1")
    );
    assert!(stored.contains("profile-0"), "{stored}");
    let before = rig.raw_requests();

    let ticket = host.queue_next();
    let call = rig.call("run-1", &plain(), None);
    ticket.polled.notified().await;
    ticket.stall(STALL);
    let error = call.await.unwrap().unwrap_err();
    assert_eq!(
        error,
        RuntimeError::Model {
            reason: STALL.to_owned()
        }
    );
    assert_eq!(
        format!(
            "{:?}",
            rig.model.checkpoint_inputs.lock().unwrap().get("run-1")
        ),
        stored
    );
    assert_eq!(rig.raw_requests(), before);
    assert_eq!(
        rig.hosts[1].prepares.load(Ordering::SeqCst),
        0,
        "no fallback"
    );
    assert_eq!(
        host.placed_streams.load(Ordering::SeqCst),
        1,
        "only the first call"
    );
}

// Given: a first attempt that fails in a way that moves the request to the next member, and a
//        next member whose table is full
// When: the request goes on
// Then: the later attempt is a single try: the next member's host is never asked
#[tokio::test]
async fn only_the_first_attempt_of_a_request_may_wait() {
    let rig = rig_of(2, None);
    *rig.hosts[0].placed_failure.lock().unwrap() = Some(ProviderError::Timeout);
    let _full = rig.hosts[1].queue_next();

    rig.call("run-1", &plain(), None).await.unwrap().unwrap();
    assert_eq!(rig.hosts[0].placed_streams.load(Ordering::SeqCst), 1);
    assert_eq!(rig.hosts[1].prepares.load(Ordering::SeqCst), 0);
    assert_eq!(rig.hosts[1].admits.load(Ordering::SeqCst), 0);
    assert_eq!(rig.hosts[1].raw_streams.load(Ordering::SeqCst), 1);
}

// Given: a run pinned to its first member, whose request is then asked to move on before it
//        reaches a client (the pinned member is cooling down, or its responses scope changed),
//        and a run whose first attempt was sent and failed before the request moved on
// Then: the mark says Unsent for the first two and Sent for the third, and a model that does not
//       report it leaves the mark Unknown, neither Unsent nor Sent
#[tokio::test]
async fn the_send_mark_tells_what_was_put_on_the_wire() {
    use crate::SendMark;

    let mark = SendMark::default();
    assert!(!mark.unsent(), "unknown until a routed invocation starts");
    mark.mark_unsent();
    assert!(mark.unsent());
    mark.mark_sent();
    assert!(!mark.unsent());
    mark.mark_unsent();
    assert!(!mark.unsent(), "a send is never taken back");

    let rig = rig_of(2, None);
    rig.call("run-1", &plain(), None).await.unwrap().unwrap();
    let sent = rig.hosts[0].placed_streams.load(Ordering::SeqCst);

    // The pinned member is cooling down: the request is asked to switch before any client.
    cool_down(&rig.model, "run-1", 0);
    let call = plain();
    let outcome = rig.call("run-1", &call, None).await.unwrap();
    assert!(
        matches!(outcome, Err(RuntimeError::ModelSwitch { .. })),
        "{outcome:?}"
    );
    assert!(call.unsent(), "a switch that came before any send");
    assert_eq!(rig.hosts[0].placed_streams.load(Ordering::SeqCst), sent);

    // The scope the replay was made for is not the one the client resolves now.
    let rig = rig_of(1, None);
    rig.hosts[0].scoped.store(true, Ordering::SeqCst);
    let call = plain();
    let outcome = rig.call("run-1", &call, None).await.unwrap();
    assert!(
        matches!(outcome, Err(RuntimeError::ResponsesScopeChanged { .. })),
        "{outcome:?}"
    );
    assert!(call.unsent(), "a scope change that came before any send");

    // The first member's send fails, the request moves to the next member and the loop is asked
    // to switch: something was sent.
    let rig = rig_of(2, None);
    rig.call("run-1", &plain(), None).await.unwrap().unwrap();
    *rig.hosts[0].placed_failure.lock().unwrap() = Some(ProviderError::Timeout);
    let call = plain();
    let outcome = rig.call("run-1", &call, None).await.unwrap();
    assert!(
        matches!(outcome, Err(RuntimeError::ModelSwitch { .. })),
        "{outcome:?}"
    );
    assert!(!call.unsent(), "the request was sent");

    // A model that does not report it.
    struct Silent;
    #[async_trait]
    impl AgentModel for Silent {
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "silent".into()
        }

        async fn complete(
            &self,
            _: &AgentInvocationContext,
            _: Role,
            _: &[Message],
            _: &[ToolSpec],
        ) -> Result<ChatResponse, RuntimeError> {
            Ok(response())
        }
    }
    let call = MainCall::default();
    Silent
        .complete_streaming_with_replay_reserved(
            &invocation("run-1"),
            Role::Worker,
            &work(),
            &[],
            &EventBus::new(4),
            &crate::ResponsesReplayState::default(),
            None,
            None,
            &call,
        )
        .await
        .unwrap();
    assert!(!call.unsent());
}

// Given: a request that waits, with a yield the test fires
// When: the yield fires before the grant
// Then: the request leaves the line before anything is sent: `ResidentWithdrawn`, the entry and
//       the marker are gone, the pins were discarded, and the stored input is untouched, and the
//       mark still says Unsent
#[tokio::test]
async fn a_request_leaves_the_line_for_a_safe_point_and_sends_nothing() {
    let rig = rig_of(1, None);
    let host = &rig.hosts[0];
    rig.call("run-1", &plain(), None).await.unwrap().unwrap();
    let stored = format!(
        "{:?}",
        rig.model.checkpoint_inputs.lock().unwrap().get("run-1")
    );
    let pins = records(&rig.model, "run-1");
    let sent = rig.raw_requests() + host.placed_streams.load(Ordering::SeqCst);
    let guards = host.guards_dropped.load(Ordering::SeqCst);

    let ticket = host.queue_next();
    let (main, signal) = yielding();
    let call = rig.call("run-1", &main, None);
    ticket.polled.notified().await;
    signal.notify_one();
    let error = call.await.unwrap().unwrap_err();
    assert_eq!(error, RuntimeError::ResidentWithdrawn);

    assert!(ticket.withdrawn.load(Ordering::SeqCst));
    assert!(ticket.dropped.load(Ordering::SeqCst));
    assert_eq!(
        host.guards_dropped.load(Ordering::SeqCst),
        guards + 1,
        "the marker went"
    );
    assert!(main.unsent());
    assert_eq!(records(&rig.model, "run-1"), pins);
    assert_eq!(
        format!(
            "{:?}",
            rig.model.checkpoint_inputs.lock().unwrap().get("run-1")
        ),
        stored
    );
    assert_eq!(
        rig.raw_requests() + host.placed_streams.load(Ordering::SeqCst),
        sent
    );
}

// Given: a request that waits and whose place is granted at the moment its yield fires
// When: both are ready
// Then: it keeps its place: the grant wins and the request is sent once
#[tokio::test]
async fn a_grant_that_meets_the_yield_is_kept() {
    let rig = rig_of(1, None);
    let host = &rig.hosts[0];
    let ticket = host.queue_next();
    let (main, signal) = yielding();
    let call = rig.call("run-1", &main, None);
    ticket.polled.notified().await;
    ticket.grant(&host.places_dropped);
    signal.notify_one();
    call.await.unwrap().expect("sent");
    assert!(!ticket.withdrawn.load(Ordering::SeqCst));
    assert_eq!(host.placed_streams.load(Ordering::SeqCst), 1);
}

// Given: a main call on generation G0 that waits for its place while the live model is replaced
//        (G0 → G1), is granted and commits its pins to G0, and is then in flight while the live
//        model is replaced again (G1 → G2)
// When: the call ends and its pins are carried to the live model
// Then: G2 has no pin for the run before the carry (a replace copies the live generation, not the
//       one serving the call), and the same pins a run that never waited has after it; a cancel
//       after the commit is carried the same way; a cancel during the wait leaves no pin anywhere
#[tokio::test]
async fn pins_a_waiting_call_commits_reach_the_live_model_through_the_carry() {
    let control = rig_of(1, None);
    control
        .call("run-1", &plain(), None)
        .await
        .unwrap()
        .unwrap();
    let expected = records(&control.model, "run-1");
    assert!(expected.contains("profile-0"), "{expected}");

    for cancel in [false, true] {
        let g0 = rig_of(1, None);
        let host = &g0.hosts[0];
        let live = SwitchableModel::new(g0.model.clone());
        let ticket = host.queue_next();
        host.hold_send.store(true, Ordering::SeqCst);
        let call = g0.call("run-1", &plain(), None);
        ticket.polled.notified().await;

        let g1 = rig_of(1, None);
        live.replace(g1.model.clone());
        assert_eq!(records(&g0.model, "run-1"), "[]", "G0 while it waits");
        ticket.grant(&host.places_dropped);
        host.in_flight.notified().await;
        assert_eq!(records(&g1.model, "run-1"), "[]", "G1 never saw them");

        let g2 = rig_of(1, None);
        live.replace(g2.model.clone());
        assert_eq!(records(&g2.model, "run-1"), "[]", "no pin yet in G2");
        if cancel {
            call.abort();
            assert!(call.await.unwrap_err().is_cancelled());
        } else {
            host.release_send.notify_one();
            call.await.unwrap().unwrap();
        }
        assert_eq!(
            records(&g0.model, "run-1"),
            expected,
            "G0 committed at its grant"
        );

        live.restore_route_pins("run-1", &g0.model.route_pins("run-1"));
        assert_eq!(records(&g2.model, "run-1"), expected, "cancel={cancel}");
    }

    let g0 = rig_of(1, None);
    let live = SwitchableModel::new(g0.model.clone());
    let ticket = g0.hosts[0].queue_next();
    let call = g0.call("run-1", &plain(), None);
    ticket.polled.notified().await;
    let g1 = rig_of(1, None);
    live.replace(g1.model.clone());
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    live.restore_route_pins("run-1", &g0.model.route_pins("run-1"));
    for generation in [&g0, &g1] {
        assert_eq!(records(&generation.model, "run-1"), "[]");
    }
}

/// A model whose `restore_route_pins` stops until the test lets it go.
struct Barrier {
    pins: Mutex<BTreeMap<String, Vec<crate::RoutePinRecord>>>,
    entered: std::sync::mpsc::Sender<()>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

#[async_trait]
impl AgentModel for Barrier {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "barrier".into()
    }

    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        Ok(response())
    }

    fn restore_route_pins(&self, run_id: &str, pins: &[crate::RoutePinRecord]) {
        self.entered.send(()).unwrap();
        self.release.lock().unwrap().recv().unwrap();
        self.pins
            .lock()
            .unwrap()
            .insert(run_id.to_owned(), pins.to_vec());
    }

    fn route_pins_by_run(&self) -> BTreeMap<String, Vec<crate::RoutePinRecord>> {
        self.pins.lock().unwrap().clone()
    }
}

// Given: a live model whose write of restored pins is stopped half way
// When: a reload asks for the write lock
// Then: it cannot get it until the write is done, and the model it installs then holds the pins
#[test]
fn a_reload_waits_for_a_pin_write_that_is_in_progress() {
    let (entered_tx, entered) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let barrier = Arc::new(Barrier {
        pins: Mutex::default(),
        entered: entered_tx,
        release: Mutex::new(release_rx),
    });
    let live = SwitchableModel::new(barrier.clone());
    let pins = vec![crate::RoutePinRecord {
        chain: "chain".into(),
        position: 0,
        profile: "profile-0".into(),
        model: "model-0".into(),
        attributes: config::ModelAttributes::default(),
    }];
    let writer = {
        let (live, pins) = (live.clone(), pins.clone());
        std::thread::spawn(move || live.restore_route_pins("run-1", &pins))
    };
    entered.recv().unwrap();
    assert!(live.replace_would_wait(), "the write holds the read lock");
    release_tx.send(()).unwrap();
    writer.join().unwrap();
    assert!(!live.replace_would_wait());

    let (rig, _) = routed_model(Ok(response()), "model-a", None);
    let next = Arc::new(rig);
    live.replace(next.clone());
    assert_eq!(next.route_pins("run-1"), pins);
}

impl Rig {
    /// `wait_for_restart_place` of the routed model, in a task of its own.
    fn wait_for_restart(
        &self,
        run: &str,
        main: &Arc<MainCall>,
    ) -> tokio::task::JoinHandle<Result<Option<crate::RestartPlace>, RuntimeError>> {
        let model = Arc::clone(&self.model);
        let (run, main) = (run.to_owned(), Arc::clone(main));
        tokio::spawn(async move {
            model
                .wait_for_restart_place(&invocation(&run), Role::Worker, &[], &main)
                .await
        })
    }
}

// Given: a run (fresh, and one that sent before) whose restart summary meets a full table
// When: it waits, is granted its place, and gives the place back
// Then: it queued for a restart summary (the queue entry that never stalls), changed none of the
//       pins its run decides from, while it waited and after its grant; the marker and the place
//       it was given go back once when the place is dropped unused
#[tokio::test]
async fn c1_a_restart_summary_waits_in_line_and_pins_nothing_before_or_after_its_grant() {
    let rig = rig_of(1, None);
    let host = &rig.hosts[0];
    rig.call("run-old", &plain(), None).await.unwrap().unwrap();
    let pinned = records(&rig.model, "run-old");
    assert!(pinned.contains("profile-0"), "{pinned}");
    for run in ["run-new", "run-old"] {
        let before = records(&rig.model, run);
        let ticket = host.queue_next();
        let (main, _signal) = yielding();
        let waiting = rig.wait_for_restart(run, &main);
        ticket.polled.notified().await;
        assert_eq!(records(&rig.model, run), before, "while it waits");
        ticket.grant(&host.places_dropped);
        let place = waiting
            .await
            .unwrap()
            .unwrap()
            .expect("the granted place is handed to the staging");
        assert_eq!(records(&rig.model, run), before, "after its grant");
        let (guards, places) = (
            host.guards_dropped.load(Ordering::SeqCst),
            host.places_dropped.load(Ordering::SeqCst),
        );
        drop(place);
        assert_eq!(host.guards_dropped.load(Ordering::SeqCst), guards + 1);
        assert_eq!(host.places_dropped.load(Ordering::SeqCst), places + 1);
    }
    assert_eq!(host.unbounded_admits.load(Ordering::SeqCst), 2);
}

// Given: a restart summary that waits, for a run with pins and for one with none
// When: the quiesce's yield fires before the grant
// Then: it leaves the line before anything was prepared: `ResidentWithdrawn`, the entry and the
//       marker are gone, and the run's pins and backend choice are as they were
#[tokio::test]
async fn c2_a_restart_summary_leaves_the_line_for_a_quiesce_and_pins_nothing() {
    let rig = rig_of(1, None);
    let host = &rig.hosts[0];
    rig.call("run-old", &plain(), None).await.unwrap().unwrap();
    for run in ["run-new", "run-old"] {
        let before = records(&rig.model, run);
        let guards = host.guards_dropped.load(Ordering::SeqCst);
        let ticket = host.queue_next();
        let (main, signal) = yielding();
        let waiting = rig.wait_for_restart(run, &main);
        ticket.polled.notified().await;
        signal.notify_one();
        let error = waiting.await.unwrap().unwrap_err();
        assert_eq!(error, RuntimeError::ResidentWithdrawn);
        assert!(ticket.withdrawn.load(Ordering::SeqCst));
        assert!(ticket.dropped.load(Ordering::SeqCst));
        assert_eq!(host.guards_dropped.load(Ordering::SeqCst), guards + 1);
        assert_eq!(records(&rig.model, run), before, "after the withdrawal");
    }
}

// Given: a restart summary that waits
// When: the task that waits is dropped (a cancel, or a clean stop that retires the run)
// Then: the entry is dropped and the marker goes, with no place granted and nothing pinned
#[tokio::test]
async fn c2b_a_dropped_restart_summary_wait_leaves_the_line() {
    let rig = rig_of(1, None);
    let host = &rig.hosts[0];
    let ticket = host.queue_next();
    let (main, _signal) = yielding();
    let waiting = rig.wait_for_restart("run-1", &main);
    ticket.polled.notified().await;
    waiting.abort();
    assert!(waiting.await.unwrap_err().is_cancelled());
    assert!(ticket.dropped.load(Ordering::SeqCst), "the line is left");
    assert_eq!(host.guards_dropped.load(Ordering::SeqCst), 1);
    assert_eq!(records(&rig.model, "run-1"), "[]");
}

// Given: a run that is not on the SDK backend, and a run the host says needs no place (it holds
//        its slot, or is stopping)
// When: their restart summaries ask for a place
// Then: no place is asked for from the one that is not served by the SDK; the other is told
//       `None` too, and neither touches the line or counts a place
#[tokio::test]
async fn c3_c4_a_restart_summary_needs_no_place_when_the_run_has_none_to_take() {
    let (mut model, _) = fixture_with_efforts(vec![None], &[None]);
    let native = Arc::new(HostState::default());
    model.providers.get_mut("profile-0").unwrap().client = Arc::new(HostedClient {
        host: FakeHost(Arc::clone(&native)),
    });
    verified(&mut model);
    let call = MainCall::default();
    let not_sdk = model
        .wait_for_restart_place(&invocation("run-1"), Role::Worker, &[], &call)
        .await
        .unwrap();
    assert!(not_sdk.is_none());
    assert_eq!(native.prepares.load(Ordering::SeqCst), 0);
    assert_eq!(native.admits.load(Ordering::SeqCst), 0);

    let rig = rig_of(1, None);
    let host = &rig.hosts[0];
    host.needs_nothing.store(true, Ordering::SeqCst);
    let (main, _signal) = yielding();
    let placed = rig.wait_for_restart("run-1", &main).await.unwrap().unwrap();
    assert!(placed.is_none());
    assert_eq!(host.prepares.load(Ordering::SeqCst), 1);
    assert_eq!(host.admits.load(Ordering::SeqCst), 0);
    assert_eq!(records(&rig.model, "run-1"), "[]");
}

// Given: a free place
// When: a main call and a restart summary each ask for a place
// Then: the main call takes the queue entry that stalls and the restart summary the one that
//       never does
#[tokio::test]
async fn c5_only_a_restart_summary_asks_for_the_entry_that_never_stalls() {
    let rig = rig_of(1, None);
    let host = &rig.hosts[0];
    rig.call("run-1", &plain(), None).await.unwrap().unwrap();
    assert_eq!(host.admits.load(Ordering::SeqCst), 1);
    assert_eq!(host.unbounded_admits.load(Ordering::SeqCst), 0);

    let (main, _signal) = yielding();
    let place = rig.wait_for_restart("run-2", &main).await.unwrap().unwrap();
    assert!(place.is_some());
    assert_eq!(host.unbounded_admits.load(Ordering::SeqCst), 1);
}
