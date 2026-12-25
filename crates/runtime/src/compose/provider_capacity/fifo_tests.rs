//! The order in which an SDK-capable profile hands out its slots, and how a configuration
//! change moves it. Waiters are polled by hand with a flag waker, so a test sees which of them
//! were woken (every waiter of the bucket, on each return or change) separately from which was
//! given the slot (the head ticket only); nothing waits on a clock.
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Wake, Waker};

use super::*;

struct Flag(AtomicBool);

impl Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct Waiter<'a, T> {
    future: Pin<Box<dyn Future<Output = T> + 'a>>,
    flag: Arc<Flag>,
    waker: Waker,
}

impl<'a, T> Waiter<'a, T> {
    fn new(future: impl Future<Output = T> + 'a) -> Self {
        let flag = Arc::new(Flag(AtomicBool::new(false)));
        Self {
            future: Box::pin(future),
            waker: Waker::from(Arc::clone(&flag)),
            flag,
        }
    }

    fn poll(&mut self) -> Option<T> {
        match self
            .future
            .as_mut()
            .poll(&mut Context::from_waker(&self.waker))
        {
            Poll::Ready(value) => Some(value),
            Poll::Pending => None,
        }
    }

    /// Whether the waiter was woken since the last call. Clears the flag, so a waiter that is
    /// checked must be polled again before the next change for its next wake-up to be seen.
    fn woken(&self) -> bool {
        self.flag.0.swap(false, Ordering::SeqCst)
    }
}

fn waiter(capacity: &ProviderCapacity) -> Waiter<'_, CapacityGuard> {
    Waiter::new(capacity.acquire("a", None))
}

/// A waiter already queued: polled once, pending.
fn queued_waiter(capacity: &ProviderCapacity) -> Waiter<'_, CapacityGuard> {
    let mut waiter = waiter(capacity);
    assert!(waiter.poll().is_none(), "no slot is free: it queues");
    waiter
}

fn limit(limit: Option<u32>) -> BTreeMap<String, Option<NonZeroU32>> {
    BTreeMap::from([("a".to_owned(), limit.and_then(NonZeroU32::new))])
}

fn config_of(profiles: &[(&str, bool, Option<u32>)]) -> config::Config {
    let mut config = config::Config::default();
    for (name, sdk, limit) in profiles {
        let (provider_type, api_protocol) = if *sdk {
            (
                config::ProviderTypeConfig::AnthropicSubscription,
                config::ApiProtocolConfig::AnthropicMessages,
            )
        } else {
            (
                config::ProviderTypeConfig::OpenAi,
                config::ApiProtocolConfig::OpenAiResponses,
            )
        };
        config.providers.insert(
            (*name).to_owned(),
            config::ProviderProfileConfig {
                provider_type,
                api_protocol,
                max_concurrent_requests: limit.and_then(NonZeroU32::new),
                ..Default::default()
            },
        );
    }
    config
}

fn sdk(limit: u32) -> ProviderCapacity {
    ProviderCapacity::from_config(&config_of(&[("a", true, Some(limit))]))
}

fn plain(limit: u32) -> ProviderCapacity {
    ProviderCapacity::from_config(&config_of(&[("a", false, Some(limit))]))
}

fn granted(capacity: &ProviderCapacity) -> usize {
    capacity.shared.lock().buckets["a"].granted.len()
}

fn queued(capacity: &ProviderCapacity) -> usize {
    capacity.shared.lock().buckets["a"].waiting.len()
}

fn counts(capacity: &ProviderCapacity) -> (usize, usize, u32) {
    (granted(capacity), queued(capacity), capacity.in_use("a"))
}

/// After the holder of a limit-1 bucket returned its slot: every waiter is woken, the head alone
/// is given the slot, the others go back to pending when polled first, and the next return
/// wakes the rest again and gives the slot to the next head. The slot goes in vector order.
fn serve_in_order(capacity: &ProviderCapacity, mut waiters: Vec<Waiter<'_, CapacityGuard>>) {
    for head in 0..waiters.len() {
        for waiter in &waiters[head..] {
            assert!(waiter.woken(), "a return wakes every waiter that is left");
        }
        assert_eq!(
            counts(capacity),
            (1, waiters.len() - head - 1, 1),
            "only the head is given the slot"
        );
        for later in waiters[head + 1..].iter_mut().rev() {
            assert!(
                later.poll().is_none(),
                "a waiter without a grant stays pending"
            );
        }
        let guard = waiters[head].poll().expect("the head takes its slot");
        drop(guard);
    }
    assert_eq!(counts(capacity), (0, 0, 0));
}

// C1
#[test]
fn a_returned_slot_goes_to_the_head_waiter_alone_in_arrival_order() {
    let capacity = sdk(1);
    let holder = capacity.try_acquire("a").unwrap();
    let waiters: Vec<_> = (0..3).map(|_| queued_waiter(&capacity)).collect();
    assert_eq!(queued(&capacity), 3);
    drop(holder);
    serve_in_order(&capacity, waiters);
}

// C2
#[test]
fn a_slot_given_to_a_waiter_cannot_be_taken_by_anyone_who_arrives_later() {
    let capacity = sdk(1);
    let holder = capacity.try_acquire("a").unwrap();
    let mut first = queued_waiter(&capacity);
    drop(holder);
    assert!(capacity.try_acquire("a").is_none());
    assert!(!capacity.has_room("a"));
    assert_eq!(capacity.in_use("a"), 1, "the given slot is already counted");
    let mut later = waiter(&capacity);
    assert!(
        later.poll().is_none(),
        "a newcomer queues behind the given slot"
    );
    let guard = first.poll().expect("the given slot is taken by its waiter");
    assert!(later.poll().is_none());
    drop(guard);
    assert!(later.woken());
    assert!(later.poll().is_some());
}

/// A request that holds a slot of the bucket and gives it back when finished.
struct Call<'a> {
    kind: Kind<'a>,
    running: bool,
}

enum Kind<'a> {
    /// A caller that asks the registry for a slot itself, as a new run does.
    Run {
        waiter: Waiter<'a, CapacityGuard>,
        held: Option<CapacityGuard>,
    },
    /// A request through the capacity client, as a follow-up does. The inner call is held until
    /// the test sends on `finish`.
    Followup {
        waiter: Waiter<'a, Result<ChatResponse, ProviderError>>,
        started: tokio::sync::mpsc::UnboundedReceiver<()>,
        finish: Option<tokio::sync::oneshot::Sender<()>>,
    },
}

/// A fake inner client whose streaming call reports that it started and then waits for the test.
struct HeldInner {
    started: tokio::sync::mpsc::UnboundedSender<()>,
    release: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

fn held_inner() -> (
    Arc<HeldInner>,
    tokio::sync::mpsc::UnboundedReceiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (started, started_rx) = tokio::sync::mpsc::unbounded_channel();
    let (finish, release) = tokio::sync::oneshot::channel();
    (
        Arc::new(HeldInner {
            started,
            release: Mutex::new(Some(release)),
        }),
        started_rx,
        finish,
    )
}

#[async_trait]
impl ProviderClient for HeldInner {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            streaming: false,
            tool_use: false,
            reasoning: false,
        }
    }

    async fn send(&self, _: &ProviderAuth, _: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        Err(ProviderError::Timeout)
    }

    async fn stream(
        &self,
        _: &ProviderAuth,
        _: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError> {
        Err(ProviderError::Timeout)
    }

    async fn send_streaming(
        &self,
        _: &ProviderAuth,
        _: &ChatRequest,
        _: &EventBus,
    ) -> Result<ChatResponse, ProviderError> {
        self.started.send(()).unwrap();
        let release = self.release.lock().unwrap().take().unwrap();
        release.await.unwrap();
        Ok(super::tests::response())
    }
}

fn agent_request(run_id: &str) -> ChatRequest {
    ChatRequest {
        observation: Some(providers::ObservationContext {
            attempts: None,
            turn: None,
            run_id: run_id.to_owned(),
            purpose: RequestPurpose::Agent,
            cache_observation: None,
            reasoning_pin: None,
        }),
        ..super::tests::request()
    }
}

impl<'a> Call<'a> {
    fn run(capacity: &'a ProviderCapacity) -> Self {
        assert!(
            capacity.try_acquire("a").is_none(),
            "a new run looks first and finds no slot"
        );
        Self {
            kind: Kind::Run {
                waiter: waiter(capacity),
                held: None,
            },
            running: false,
        }
    }

    fn followup(capacity: &'a ProviderCapacity) -> Self {
        let (inner, started, finish) = held_inner();
        let client = CapacityClient::new(inner, "a", capacity.clone());
        let bus = EventBus::new(16);
        let future = async move {
            client
                .send_streaming(&ProviderAuth::new("key"), &agent_request("run"), &bus)
                .await
        };
        Self {
            kind: Kind::Followup {
                waiter: Waiter::new(future),
                started,
                finish: Some(finish),
            },
            running: false,
        }
    }

    /// Polls once. True when the call now holds its slot (for a follow-up: reached the inner call).
    fn progress(&mut self) -> bool {
        if self.running {
            return false;
        }
        self.running = match &mut self.kind {
            Kind::Run { waiter, held } => {
                *held = waiter.poll();
                held.is_some()
            }
            Kind::Followup {
                waiter, started, ..
            } => {
                assert!(waiter.poll().is_none(), "the inner call is held open");
                started.try_recv().is_ok()
            }
        };
        self.running
    }

    fn finish(&mut self) {
        match &mut self.kind {
            Kind::Run { held, .. } => drop(held.take()),
            Kind::Followup { waiter, finish, .. } => {
                finish.take().unwrap().send(()).unwrap();
                assert!(waiter.poll().expect("the inner call ends").is_ok());
            }
        }
    }
}

/// Continuous competition on a limit-1 bucket: two calls queue ahead of H, then in every round a
/// new caller arrives before one slot returns. Each round gives the slot to exactly the next
/// ticket in arrival order, so H runs in round 3 and the late arrivals after it.
fn contention(h_is_followup: bool) {
    let capacity = sdk(1);
    let make = |followup: bool| {
        if followup {
            Call::followup(&capacity)
        } else {
            Call::run(&capacity)
        }
    };
    let mut initial = capacity.try_acquire("a");
    assert!(initial.is_some());
    let mut calls = vec![
        make(!h_is_followup),
        make(!h_is_followup),
        make(h_is_followup),
    ];
    for call in &mut calls {
        assert!(!call.progress(), "no slot is free: every call queues");
    }
    let mut serving: Option<usize> = None;
    for round in 0..6 {
        calls.push(make(!h_is_followup));
        assert!(!calls.last_mut().unwrap().progress());
        match serving {
            None => drop(initial.take()),
            Some(index) => calls[index].finish(),
        }
        let progressed: Vec<usize> = (0..calls.len())
            .rev()
            .filter(|&index| calls[index].progress())
            .collect();
        assert_eq!(
            progressed,
            vec![round],
            "round {round}: the slot goes to ticket {round} only, whoever is polled first"
        );
        serving = Some(round);
    }
    calls[serving.unwrap()].finish();
    drop(calls);
    assert_eq!(counts(&capacity), (0, 0, 0), "nothing is left behind");
}

// C3a
#[tokio::test]
async fn a_follow_up_waits_for_exactly_those_ahead_while_new_runs_keep_arriving() {
    contention(true);
}

// C3b
#[tokio::test]
async fn a_new_run_waits_for_exactly_those_ahead_while_follow_ups_keep_arriving() {
    contention(false);
}

// C4a (i)
#[test]
fn a_waiter_that_leaves_from_the_middle_keeps_the_order_of_the_rest() {
    let capacity = sdk(1);
    let holder = capacity.try_acquire("a").unwrap();
    let first = queued_waiter(&capacity);
    let middle = queued_waiter(&capacity);
    let last = queued_waiter(&capacity);
    drop(middle);
    assert!(
        !first.woken() && !last.woken(),
        "no slot is free: nothing to wake"
    );
    assert_eq!(counts(&capacity), (0, 2, 1));
    drop(holder);
    serve_in_order(&capacity, vec![first, last]);
}

// C4a (ii)
#[test]
fn a_head_that_leaves_before_it_was_given_a_slot_does_not_stall_the_next_waiter() {
    let capacity = sdk(1);
    let holder = capacity.try_acquire("a").unwrap();
    let head = queued_waiter(&capacity);
    let mut next = queued_waiter(&capacity);
    drop(head);
    assert!(!next.woken(), "no slot is free: nobody has to be woken");
    assert_eq!(counts(&capacity), (0, 1, 1));
    drop(holder);
    assert!(next.woken(), "the return wakes the waiter that is left");
    assert_eq!(counts(&capacity), (1, 0, 1));
    assert!(next.poll().is_some());
}

// C4b
#[test]
fn a_waiter_that_leaves_after_its_grant_passes_the_slot_on_exactly_once() {
    let capacity = sdk(1);
    let holder = capacity.try_acquire("a").unwrap();
    let first = queued_waiter(&capacity);
    let mut second = queued_waiter(&capacity);
    drop(holder);
    assert!(second.woken());
    assert!(second.poll().is_none(), "the slot is the first one's");
    assert_eq!(counts(&capacity), (1, 1, 1));
    drop(first);
    assert!(
        second.woken(),
        "the returned slot wakes the next waiter by itself"
    );
    assert_eq!(
        counts(&capacity),
        (1, 0, 1),
        "the slot moved on, it was not counted twice"
    );
    let guard = second.poll().unwrap();
    drop(guard);
    assert_eq!(counts(&capacity), (0, 0, 0));
}

// C5a
#[test]
fn a_raised_limit_wakes_everyone_but_gives_slots_only_to_the_first_tickets() {
    let capacity = sdk(1);
    let holder = capacity.try_acquire("a").unwrap();
    let mut waiters: Vec<_> = (0..4).map(|_| queued_waiter(&capacity)).collect();
    capacity.apply_limits(&limit(Some(3)));
    for waiter in &waiters {
        assert!(waiter.woken(), "a changed limit wakes every waiter");
    }
    assert_eq!(
        counts(&capacity),
        (2, 2, 3),
        "two free slots, two tickets served"
    );
    for later in waiters[2..].iter_mut().rev() {
        assert!(later.poll().is_none());
    }
    let first = waiters[0].poll().unwrap();
    let second = waiters[1].poll().unwrap();
    drop(holder);
    assert!(waiters[2].woken() && waiters[3].woken());
    assert_eq!(
        counts(&capacity),
        (1, 1, 3),
        "the return serves the third ticket only"
    );
    assert!(waiters[3].poll().is_none());
    let third = waiters[2].poll().unwrap();

    capacity.apply_limits(&limit(Some(1)));
    assert!(waiters[3].woken());
    assert!(waiters[3].poll().is_none());
    drop((first, second));
    assert!(waiters[3].woken());
    assert_eq!(
        granted(&capacity),
        0,
        "nobody is served until the count is under the limit"
    );
    assert!(waiters[3].poll().is_none());
    drop(third);
    assert_eq!(granted(&capacity), 1);
    assert!(waiters[3].poll().is_some());
}

// C5b
#[test]
fn a_removed_limit_serves_every_queued_ticket_before_a_newcomer_and_a_restored_one_takes_nothing_back()
 {
    let capacity = sdk(1);
    let held = capacity.try_acquire("a").unwrap();
    let mut first = queued_waiter(&capacity);
    let mut second = queued_waiter(&capacity);
    capacity.apply_limits(&limit(None));
    assert_eq!(
        counts(&capacity),
        (2, 0, 3),
        "both are served under the lock"
    );
    let newcomer = capacity
        .try_acquire("a")
        .expect("without a limit a newcomer takes at once, after the queued ones");
    capacity.apply_limits(&limit(Some(1)));
    assert!(capacity.try_acquire("a").is_none());
    let first = first.poll().expect("a given slot is not taken back");
    let second = second.poll().expect("a given slot is not taken back");
    assert_eq!(capacity.in_use("a"), 4);
    let mut last = queued_waiter(&capacity);
    drop((held, first, second));
    assert!(last.woken());
    assert_eq!(
        granted(&capacity),
        0,
        "one slot is still in use, the limit is one"
    );
    assert!(last.poll().is_none());
    drop(newcomer);
    assert!(last.poll().is_some());
}

// C5c
#[test]
fn a_deleted_and_re_added_profile_keeps_its_count_its_given_slots_and_their_order() {
    let capacity = sdk(1);
    let held = capacity.try_acquire("a").unwrap();
    let mut first = queued_waiter(&capacity);
    let mut second = queued_waiter(&capacity);
    capacity.apply_config(&config::Config::default());
    assert_eq!(counts(&capacity), (2, 0, 3));
    assert!(!capacity.serves_in_order("a"));
    capacity.apply_config(&config_of(&[("a", true, Some(1))]));
    assert!(
        capacity.serves_in_order("a"),
        "the mode follows the re-added configuration"
    );
    assert!(capacity.try_acquire("a").is_none());
    let first = first.poll().unwrap();
    let second = second.poll().unwrap();
    assert_eq!(capacity.in_use("a"), 3);
    let mut last = queued_waiter(&capacity);
    drop((held, first));
    assert!(last.poll().is_none());
    drop(second);
    assert!(last.poll().is_some());
}

// C6
#[test]
fn a_profile_that_is_not_sdk_capable_keeps_the_open_race_and_its_wake_ups() {
    let capacity = plain(1);
    assert!(!capacity.serves_in_order("a"));
    let holder = capacity.try_acquire("a").unwrap();
    let mut first = queued_waiter(&capacity);
    let mut second = queued_waiter(&capacity);
    drop(holder);
    assert!(first.woken() && second.woken());
    let winner = capacity
        .try_acquire("a")
        .expect("a newcomer still beats a woken waiter that has not run");
    assert!(first.poll().is_none() && second.poll().is_none());
    drop(first);
    assert!(!second.woken(), "a waiter that leaves wakes nobody");
    capacity.apply_config(&config_of(&[("a", false, Some(1))]));
    assert!(!second.woken(), "an unchanged configuration wakes nobody");
    drop(winner);
    assert!(second.woken());
    assert!(second.poll().is_some());
}

// C7
#[test]
fn a_profile_that_becomes_sdk_capable_keeps_the_order_of_those_already_waiting() {
    let capacity = plain(1);
    let holder = capacity.try_acquire("a").unwrap();
    let mut early = queued_waiter(&capacity);
    capacity.apply_config(&config_of(&[("a", true, Some(1))]));
    assert!(capacity.serves_in_order("a"));
    assert!(early.woken(), "a changed mode wakes the waiters");
    assert!(early.poll().is_none());
    let mut waiters = vec![early];
    waiters.extend((0..3).map(|_| queued_waiter(&capacity)));
    drop(holder);
    serve_in_order(&capacity, waiters);
}

// C8a
#[test]
fn waiters_from_before_the_mode_ended_are_served_first_and_a_later_one_cannot_overtake() {
    let capacity = sdk(1);
    let holder = capacity.try_acquire("a").unwrap();
    let mut first = queued_waiter(&capacity);
    let mut second = queued_waiter(&capacity);
    capacity.apply_config(&config_of(&[("a", false, Some(1))]));
    assert!(
        capacity.serves_in_order("a"),
        "the two are still being served in order"
    );
    assert!(first.woken() && second.woken());
    assert!(first.poll().is_none() && second.poll().is_none());
    let mut late = queued_waiter(&capacity);
    assert!(capacity.try_acquire("a").is_none());

    drop(holder);
    assert!(first.woken() && second.woken() && late.woken());
    assert_eq!(granted(&capacity), 1);
    assert!(
        late.poll().is_none(),
        "the late one is not overtaking the two"
    );
    assert!(second.poll().is_none());
    let first = first.poll().unwrap();
    assert!(capacity.serves_in_order("a"));
    drop(first);
    assert!(
        !capacity.serves_in_order("a"),
        "the last protected ticket was served"
    );
    assert!(late.woken());
    assert!(late.poll().is_none(), "the slot belongs to the second");
    let second = second.poll().unwrap();
    drop(second);
    assert!(late.woken());
    let winner = capacity
        .try_acquire("a")
        .expect("the open race is back for everything after the two");
    assert!(late.poll().is_none());
    drop(winner);
    assert!(late.woken());
    assert!(late.poll().is_some());
}

// C8b
#[test]
fn a_limit_raised_during_the_drain_serves_the_protected_and_leaves_the_late_one_to_the_race() {
    let capacity = sdk(1);
    let holder = capacity.try_acquire("a").unwrap();
    let mut first = queued_waiter(&capacity);
    let mut second = queued_waiter(&capacity);
    capacity.apply_config(&config_of(&[("a", false, Some(1))]));
    assert!(first.woken() && second.woken());
    assert!(first.poll().is_none() && second.poll().is_none());
    let mut late = queued_waiter(&capacity);
    drop(holder);
    assert_eq!(granted(&capacity), 1);
    assert!(late.woken() && second.woken());
    assert!(late.poll().is_none() && second.poll().is_none());

    capacity.apply_config(&config_of(&[("a", false, Some(3))]));
    assert!(
        !capacity.serves_in_order("a"),
        "the drain ended with the protected tickets"
    );
    assert_eq!(
        counts(&capacity),
        (2, 1, 2),
        "the second is served, the late one is not"
    );
    assert!(late.woken(), "the late one is woken to race");
    let late = late.poll().expect("it takes a free slot in the open race");
    let first = first.poll().unwrap();
    let second = second.poll().unwrap();
    assert_eq!(capacity.in_use("a"), 3);
    drop((first, second, late));
}

// C8c (i)
#[test]
fn the_last_protected_ticket_cancelled_after_its_grant_returns_the_slot_once() {
    let capacity = sdk(1);
    let holder = capacity.try_acquire("a").unwrap();
    let protected = queued_waiter(&capacity);
    capacity.apply_config(&config_of(&[("a", false, Some(1))]));
    let mut late = queued_waiter(&capacity);
    drop(holder);
    assert_eq!(counts(&capacity), (1, 1, 1));
    assert!(late.woken());
    assert!(late.poll().is_none());
    drop(protected);
    assert_eq!(counts(&capacity), (0, 1, 0), "the slot came back once");
    assert!(late.woken());
    let guard = late.poll().expect("the returned slot is the late one's");
    assert_eq!(counts(&capacity), (0, 0, 1));
    drop(guard);
}

// C8c (ii)
#[test]
fn a_protected_ticket_cancelled_while_waiting_ends_the_drain_and_the_next_return_wakes_the_rest() {
    let capacity = sdk(1);
    let holder = capacity.try_acquire("a").unwrap();
    let protected = queued_waiter(&capacity);
    capacity.apply_config(&config_of(&[("a", false, Some(1))]));
    assert!(capacity.serves_in_order("a"));
    let mut late = queued_waiter(&capacity);
    drop(protected);
    assert!(!capacity.serves_in_order("a"), "nobody protected is left");
    assert!(!late.woken(), "no slot is free: nobody has to be woken");
    drop(holder);
    assert!(late.woken());
    assert!(
        late.poll().is_some(),
        "the late one takes the slot in the open race"
    );
}

// C9
#[test]
fn switching_a_profile_back_and_forth_follows_the_last_configuration_and_keeps_the_count() {
    let capacity = sdk(2);
    let held = capacity.try_acquire("a").unwrap();
    assert!(capacity.serves_in_order("a"));
    capacity.apply_config(&config_of(&[("a", false, Some(3))]));
    assert!(
        !capacity.serves_in_order("a"),
        "nobody waits: nothing to drain"
    );
    let more: Vec<_> = (0..2).map(|_| capacity.try_acquire("a").unwrap()).collect();
    assert_eq!(
        capacity.in_use("a"),
        3,
        "the count carried over, the new limit applies"
    );
    assert!(capacity.try_acquire("a").is_none());
    capacity.apply_config(&config_of(&[("a", true, Some(2))]));
    assert!(capacity.serves_in_order("a"));
    assert_eq!(capacity.in_use("a"), 3);
    drop((held, more));
    assert_eq!(capacity.in_use("a"), 0);
}

// C12
#[tokio::test]
async fn a_cancelled_agent_request_gives_its_given_slot_back_and_leaves_no_wait_behind() {
    let capacity = sdk(2);
    let first = capacity.try_acquire("a").unwrap();
    let second = capacity.try_acquire("a").unwrap();
    let (inner, mut started, _finish) = held_inner();
    let client = CapacityClient::new(inner, "a", capacity.clone());
    let bus = EventBus::new(16);
    let request = agent_request("run");
    let mut call = Waiter::new(async move {
        client
            .send_streaming(&ProviderAuth::new("key"), &request, &bus)
            .await
    });
    assert!(call.poll().is_none());
    assert!(
        capacity.is_waiting("run"),
        "the Agent request shows as waiting"
    );
    drop(first);
    assert!(call.woken());
    assert_eq!(
        counts(&capacity),
        (1, 0, 2),
        "the slot is given before the call runs"
    );
    assert!(
        call.poll().is_none(),
        "the call is now in the inner client, held open"
    );
    assert!(started.try_recv().is_ok());
    assert!(
        !capacity.is_waiting("run"),
        "the wait ends with the slot, not with the call"
    );
    drop(call);
    assert_eq!(
        counts(&capacity),
        (0, 0, 1),
        "the cancelled call returned its slot"
    );
    drop(second);
    assert_eq!(capacity.in_use("a"), 0);
}
