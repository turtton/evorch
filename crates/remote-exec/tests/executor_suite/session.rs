//! The session pool against real executors (S1–S16 of the plan).
//!
//! Every step that races another is taken only after an event proves the other side is
//! where the test needs it: a probe of the pool, a FIFO a process writes, an event of the
//! transport switch or a lease's drop. A wait on virtual time is in the unit tests.

use std::collections::BTreeSet;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cloud::CloudProvider;
use remote_exec::connect::ConnectOptions;
use remote_exec::protocol::{
    BlockedReason, CancelCause, CoreFrame, RejectReason, State, StateKind,
};
use remote_exec::session::{
    BlockedNotice, CallLease, CloseReason, CloudTarget, DeathCause, EnvironmentHandle, Handoff,
    HandoffReason, Incarnation, LeaseError, NotSent, PendingCall, PoolConfig, PoolObserver,
    Refusal, RemoteCall, RemoteOutcome, SessionKey, SessionPool, UnconfirmedCall, UnconfirmedCause,
    UnknownReason,
};
use remote_exec::testing::{Interference, ProbeEvent, TransportSwitch};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use crate::support::{Env, Fifo, RUN, Release, bundle, guard, id};

// Noting calls before they are sent, and asking about them after a restart.
mod journal;
mod recovery;

struct TestLease {
    key: SessionKey,
    provider: Arc<dyn CloudProvider>,
    serial: usize,
    dropped: mpsc::UnboundedSender<usize>,
}

impl CallLease for TestLease {
    fn key(&self) -> &SessionKey {
        &self.key
    }

    fn provider(&self) -> Arc<dyn CloudProvider> {
        Arc::clone(&self.provider)
    }
}

impl Drop for TestLease {
    fn drop(&mut self) {
        let _ = self.dropped.send(self.serial);
    }
}

/// Which leases were dropped.
struct Drops {
    events: mpsc::UnboundedReceiver<usize>,
    seen: BTreeSet<usize>,
}

impl Drops {
    async fn wait(&mut self, serial: usize) {
        while !self.seen.contains(&serial) {
            let dropped = self.events.recv().await.unwrap();
            assert!(self.seen.insert(dropped), "lease {dropped} dropped twice");
        }
    }

    /// Whether it is dropped by now; only meaningful after an event that orders it.
    fn has(&mut self, serial: usize) -> bool {
        while let Ok(dropped) = self.events.try_recv() {
            assert!(self.seen.insert(dropped), "lease {dropped} dropped twice");
        }
        self.seen.contains(&serial)
    }
}

/// Hands out leases of one incarnation, numbered from 1 across the rig.
struct TestHandle {
    key: SessionKey,
    provider: Arc<dyn CloudProvider>,
    serials: Arc<AtomicUsize>,
    dropped: mpsc::UnboundedSender<usize>,
    /// While this holds a receiver, `lease` waits for its sender to go.
    gate: Mutex<Option<watch::Receiver<()>>>,
    asked: watch::Sender<usize>,
}

#[async_trait]
impl EnvironmentHandle for TestHandle {
    async fn lease(&self) -> Result<Box<dyn CallLease>, LeaseError> {
        self.asked.send_modify(|asked| *asked += 1);
        let gate = self.gate.lock().unwrap().clone();
        if let Some(mut gate) = gate {
            let _ = gate.changed().await;
        }
        Ok(Box::new(TestLease {
            key: self.key.clone(),
            provider: Arc::clone(&self.provider),
            serial: self.serials.fetch_add(1, Ordering::SeqCst) + 1,
            dropped: self.dropped.clone(),
        }))
    }
}

struct TestObserver {
    handoffs: mpsc::UnboundedSender<Handoff>,
    blocked: mpsc::UnboundedSender<BlockedNotice>,
}

impl PoolObserver for TestObserver {
    fn handoff(&self, handoff: Handoff) {
        let _ = self.handoffs.send(handoff);
    }

    fn blocked(&self, _key: &SessionKey, notice: &BlockedNotice) {
        let _ = self.blocked.send(notice.clone());
    }
}

/// An environment behind a transport switch, and a pool.
struct Rig {
    env: Env,
    switch: Arc<TransportSwitch>,
    pool: Arc<SessionPool>,
    handoffs: mpsc::UnboundedReceiver<Handoff>,
    blocked: mpsc::UnboundedReceiver<BlockedNotice>,
    drops: Drops,
    serials: Arc<AtomicUsize>,
    dropped: mpsc::UnboundedSender<usize>,
    calls: AtomicUsize,
}

fn pool_over(
    handoffs: mpsc::UnboundedSender<Handoff>,
    blocked: mpsc::UnboundedSender<BlockedNotice>,
) -> Arc<SessionPool> {
    SessionPool::new(
        PoolConfig {
            bundle: Arc::new(bundle().clone()),
            connect: ConnectOptions::default(),
        },
        Arc::new(TestObserver { handoffs, blocked }),
    )
}

fn installed(env: &Env) {
    env.preinstall(bundle(), &guard().manifest);
}

impl Rig {
    fn over(env: Env) -> Self {
        if !env.bundle_dir(bundle()).join("ready").exists() {
            installed(&env);
        }
        Self::uninstalled(env)
    }

    fn uninstalled(env: Env) -> Self {
        let switch = TransportSwitch::new(env.provider.clone());
        let (handoffs, received) = mpsc::unbounded_channel();
        let (blocked, notices) = mpsc::unbounded_channel();
        let (dropped, events) = mpsc::unbounded_channel();
        Self {
            env,
            switch,
            pool: pool_over(handoffs, blocked),
            handoffs: received,
            blocked: notices,
            drops: Drops {
                events,
                seen: BTreeSet::new(),
            },
            serials: Arc::new(AtomicUsize::new(0)),
            dropped,
            calls: AtomicUsize::new(0),
        }
    }

    async fn new() -> Self {
        Self::over(Env::new().await)
    }

    fn handle(&self, incarnation: u64) -> Arc<TestHandle> {
        self.handle_of(&self.env, self.switch.clone(), incarnation)
    }

    fn handle_of(
        &self,
        env: &Env,
        provider: Arc<dyn CloudProvider>,
        incarnation: u64,
    ) -> Arc<TestHandle> {
        Arc::new(TestHandle {
            key: SessionKey {
                env: env.id.clone(),
                incarnation: Incarnation(incarnation),
            },
            provider,
            serials: Arc::clone(&self.serials),
            dropped: self.dropped.clone(),
            gate: Mutex::new(None),
            asked: watch::channel(0).0,
        })
    }

    fn target(&self, incarnation: u64) -> CloudTarget {
        CloudTarget(self.handle(incarnation))
    }

    fn remote(&self, tool: &str, args: Value) -> RemoteCall {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        RemoteCall {
            tool: tool.to_owned(),
            args,
            run_id: RUN.to_owned(),
            call_id: format!("call-{call}"),
            parent_call_id: None,
        }
    }

    fn dispatch_at(&self, incarnation: u64, tool: &str, args: Value) -> PendingCall {
        self.pool
            .dispatch(&self.target(incarnation), self.remote(tool, args))
    }

    fn dispatch(&self, tool: &str, args: Value) -> PendingCall {
        self.dispatch_at(1, tool, args)
    }

    fn shell(&self, command: &str) -> PendingCall {
        self.dispatch("shell", json!({ "command": command }))
    }

    /// A `test_wait` that runs, with what releases it.
    async fn waiting(&self) -> (PendingCall, Release) {
        let (started, release) = (Fifo::new(), Release::new());
        let call = self.dispatch(
            "test_wait",
            json!({"started": started.path(), "release": release.path()}),
        );
        started.read().await;
        (call, release)
    }

    async fn reached(&self, event: ProbeEvent, times: usize) {
        self.pool.probe().reached(event, times).await;
    }

    fn close(&self, incarnation: u64) -> remote_exec::session::CloseReport {
        self.pool
            .close(&self.env.id, Incarnation(incarnation), CloseReason::Closed)
    }

    async fn query(&self, id: &str) -> State {
        let control = self.pool.control(&self.target(1)).await.unwrap();
        control.query(id, None).await.unwrap()
    }

    /// Takes over the call `record_id` as one more unconfirmed entry, and returns the serial
    /// of its lease.
    async fn adopt(&self, record_id: &str) -> usize {
        let control = self.pool.control(&self.target(1)).await.unwrap();
        let lease = self.handle(1).lease().await.unwrap();
        let serial = self.serials.load(Ordering::SeqCst);
        self.pool
            .adopt(&control, vec![(recorded(record_id), lease)])
            .unwrap();
        serial
    }

    fn launcher_fails(&self) {
        self.env
            .provider
            .interfere(&["evorch-launch"], Interference::Unsent);
    }
}

fn recorded(record_id: &str) -> UnconfirmedCall {
    UnconfirmedCall {
        record_id: record_id.to_owned(),
        run_id: RUN.to_owned(),
        call_id: "call-adopted".to_owned(),
        parent_call_id: None,
        tool: "shell".to_owned(),
        cause: UnconfirmedCause::Lost,
        last_observed: None,
    }
}

/// Stops the next launch in the activation; later ones are not held.
struct Activation {
    reached: Fifo,
    release: Release,
}

impl Activation {
    fn hold(env: &Env) -> Self {
        let (reached, release) = (Fifo::new(), Release::new());
        fs::create_dir_all(env.state_dir()).unwrap();
        let marker = env.state_dir().join("hold-next-launch");
        fs::write(&marker, "").unwrap();
        // The environment can be held only through files, so the script polls for its
        // release.
        env.activation(&format!(
            "if [ -e '{marker}' ]; then rm -f '{marker}'; echo reached > '{reached}'; \
             while [ ! -e '{release}' ]; do sleep 0.02; done; fi\n",
            marker = marker.display(),
            reached = reached.path(),
            release = release.path(),
        ));
        Self { reached, release }
    }
}

fn completed(outcome: RemoteOutcome) -> String {
    match outcome {
        RemoteOutcome::Completed {
            result,
            settled: true,
            ..
        } => result.content,
        other => panic!("{other:?}"),
    }
}

fn unknown(outcome: RemoteOutcome) -> (UnknownReason, Option<StateKind>, bool) {
    match outcome {
        RemoteOutcome::Unknown {
            reason,
            observed,
            settled,
        } => (reason, observed.map(|observed| observed.state), settled),
        other => panic!("{other:?}"),
    }
}

fn blocked_by(outcome: RemoteOutcome, holder: &str) -> Option<StateKind> {
    match outcome {
        RemoteOutcome::NotStarted(Refusal::Blocked(notice)) => {
            assert_eq!(notice.holder.as_deref(), Some(holder));
            assert_eq!(notice.reason, BlockedReason::Held);
            notice.holder_state.map(|state| state.state)
        }
        other => panic!("{other:?}"),
    }
}

/// How many calls the ledger ever admitted.
fn starts(env: &Env) -> usize {
    fs::read_dir(env.ledger_dir())
        .unwrap()
        .filter(|entry| {
            let name = entry.as_ref().unwrap().file_name();
            name.to_string_lossy().ends_with(".start")
        })
        .count()
}

/// Neither a second call frame nor a cancel reached any later executor.
async fn only_queries(rig: &Rig, links: std::ops::Range<usize>) {
    for index in links {
        let input = rig.switch.link(index).await.input();
        assert!(matches!(input[0], CoreFrame::Hello { .. }), "{input:?}");
        assert!(input.len() > 1, "{input:?}");
        assert!(
            input[1..]
                .iter()
                .all(|frame| matches!(frame, CoreFrame::Query { .. })),
            "{input:?}"
        );
    }
}

#[cfg(feature = "fault-injection")]
mod held {
    use super::*;

    #[tokio::test]
    async fn s01_one_call_runs_in_an_environment_across_the_pool_and_an_older_executor() {
        let env = Env::new().await;
        let log = env.root().join("intervals");
        let mut old = env.client().await;
        let (started, release) = (Fifo::new(), Release::new());
        let tool = |started: &Fifo, release: &Release, label: &str| {
            json!({
                "started": started.path(), "release": release.path(),
                "log": log, "label": label,
            })
        };
        let held = old.call("test_wait", tool(&started, &release, "a")).await;
        started.read().await;
        let mut rig = Rig::over(env);

        let mut refused = rig.shell("touch ran");
        assert_eq!(
            blocked_by(refused.outcome().await, &held),
            Some(StateKind::Running)
        );
        let notice = rig.blocked.recv().await.unwrap();
        assert_eq!(notice.holder.as_deref(), Some(held.as_str()));
        assert_eq!(rig.query(&held).await, State::Running);
        assert!(!rig.env.checkout().join("ran").exists());
        // S1b: the pool's connection leaves the older one able to ask and to cancel.
        assert_eq!(old.query(&held).await, State::Running);

        release.release();
        old.outcome(&held).await;
        let (after, other) = (Fifo::new(), Release::new());
        other.release();
        let mut next = rig.dispatch("test_wait", tool(&after, &other, "b"));
        after.read().await;
        completed(next.outcome().await);
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "start a\nend a\nstart b\nend b\n"
        );
    }

    #[tokio::test]
    async fn s01b_the_older_executor_can_still_cancel_its_call_beside_the_pool() {
        let env = Env::new().await;
        let mut old = env.client().await;
        let (started, release) = (Fifo::new(), Release::new());
        let held = old
            .call(
                "test_wait",
                json!({"started": started.path(), "release": release.path()}),
            )
            .await;
        started.read().await;
        let rig = Rig::over(env);
        blocked_by(rig.shell("true").outcome().await, &held);
        assert_eq!(old.query(&held).await, State::Running);
        assert!(old.cancel(&held).await);
        old.outcome(&held).await;
        assert_eq!(rig.query(&held).await, State::Interrupted);
    }

    #[tokio::test]
    async fn s03a_replacing_a_slot_hands_off_the_written_call_with_its_lease() {
        let mut rig = Rig::new().await;
        let (mut first, _release) = rig.waiting().await;
        let record = first.record_id().to_owned();
        let mut second = rig.shell("touch ran");
        rig.reached(ProbeEvent::PermitWaiting, 1).await;

        let mut third = rig.dispatch_at(2, "shell", json!({"command": "touch ran"}));
        assert_eq!(
            unknown(first.outcome().await),
            (UnknownReason::Retired, None, false)
        );
        assert_eq!(
            second.outcome().await,
            RemoteOutcome::NotSent(NotSent::Retired)
        );
        let handoff = rig.handoffs.recv().await.unwrap();
        assert_eq!(handoff.reason, HandoffReason::Replaced);
        assert_eq!(handoff.key.incarnation, Incarnation(1));
        assert_eq!(handoff.calls.len(), 1);
        assert_eq!(handoff.calls[0].record_id, record);
        assert_eq!(handoff.calls[0].cause, UnconfirmedCause::InFlight);
        assert_eq!(handoff.leases.len(), 1);
        // The new incarnation is of the same environment, whose gate the call still holds.
        blocked_by(third.outcome().await, &record);
        rig.drops.wait(2).await;
        assert!(!rig.drops.has(1));
        drop(handoff);
        rig.drops.wait(1).await;
    }

    #[tokio::test]
    async fn s03b_a_replacement_between_the_result_and_its_settlement_reports_once() {
        let mut rig = Rig::new().await;
        let (mut first, release) = rig.waiting().await;
        let mut second = rig.shell("touch ran");
        rig.reached(ProbeEvent::PermitWaiting, 1).await;
        let hold = rig.pool.probe().hold(ProbeEvent::BeforeFinish);
        release.release();
        rig.reached(ProbeEvent::ResultReceived, 1).await;
        rig.reached(ProbeEvent::BeforeFinish, 1).await;

        let control = rig.pool.control(&rig.target(2)).await.unwrap();
        assert_eq!(
            second.outcome().await,
            RemoteOutcome::NotSent(NotSent::Retired)
        );
        drop(hold);
        let outcome = first.outcome().await;
        assert_eq!(
            unknown(outcome.clone()),
            (UnknownReason::Retired, None, false)
        );
        assert_eq!(first.outcome().await, outcome);
        let handoff = rig.handoffs.recv().await.unwrap();
        assert_eq!(handoff.reason, HandoffReason::Replaced);
        assert_eq!(handoff.calls[0].record_id, first.record_id());
        rig.drops.wait(2).await;
        assert!(!rig.drops.has(1));
        drop(handoff);
        rig.drops.wait(1).await;
        drop(control);
    }

    #[tokio::test]
    async fn s03c_a_connection_of_a_replaced_slot_is_never_attached() {
        let mut rig = Rig::new().await;
        let activation = Activation::hold(&rig.env);
        let mut first = rig.shell("true");
        activation.reached.read().await;
        let stale = rig.switch.link(0).await;

        let control = rig.pool.control(&rig.target(2)).await.unwrap();
        assert_eq!(
            first.outcome().await,
            RemoteOutcome::NotSent(NotSent::Retired)
        );
        stale.closed().await;
        activation.release.release();
        rig.drops.wait(1).await;
        let mut next = rig.dispatch_at(2, "shell", json!({"command": "echo two"}));
        assert!(completed(next.outcome().await).contains("two"));
        assert_eq!(rig.switch.launches(), 2);
        assert_eq!(stale.input().len(), 1, "only the hello");
        drop(control);
    }

    #[tokio::test]
    async fn s04a_close_from_another_thread_returns_while_the_tool_runs() {
        let mut rig = Rig::new().await;
        let (mut first, _release) = rig.waiting().await;
        let mut second = rig.shell("touch ran");
        rig.reached(ProbeEvent::PermitWaiting, 1).await;

        let (pool, env) = (Arc::clone(&rig.pool), rig.env.id.clone());
        let report =
            std::thread::spawn(move || pool.close(&env, Incarnation(1), CloseReason::Closed))
                .join()
                .unwrap();
        assert_eq!(report.closed.len(), 1);
        assert_eq!(report.possibly_executed.len(), 1);
        assert_eq!(report.possibly_executed[0].record_id, first.record_id());
        assert_eq!(
            unknown(first.outcome().await),
            (UnknownReason::Closed, None, false)
        );
        assert_eq!(
            second.outcome().await,
            RemoteOutcome::NotSent(NotSent::Closed)
        );
        rig.drops.wait(1).await;
        rig.drops.wait(2).await;
        let launches = rig.switch.launches();
        let mut late = rig.shell("true");
        assert_eq!(
            late.outcome().await,
            RemoteOutcome::NotSent(NotSent::Closed)
        );
        assert_eq!(rig.switch.launches(), launches);
    }

    #[tokio::test]
    async fn s04b_close_while_connecting_abandons_the_connection() {
        let mut rig = Rig::new().await;
        let activation = Activation::hold(&rig.env);
        let mut call = rig.shell("true");
        activation.reached.read().await;
        let link = rig.switch.link(0).await;
        assert!(rig.close(1).possibly_executed.is_empty());
        assert_eq!(
            call.outcome().await,
            RemoteOutcome::NotSent(NotSent::Closed)
        );
        link.closed().await;
        rig.drops.wait(1).await;
        activation.release.release();
    }

    #[tokio::test]
    async fn s04c_close_while_installing_abandons_the_install() {
        let mut rig = Rig::uninstalled(Env::new().await);
        let mut probe = rig.switch.hold_exec(&["evorch-install"]);
        let mut call = rig.shell("true");
        probe.arrived(1).await;
        rig.close(1);
        assert_eq!(
            call.outcome().await,
            RemoteOutcome::NotSent(NotSent::Closed)
        );
        probe.abandoned(1).await;
        rig.drops.wait(1).await;
        assert_eq!(rig.switch.launches(), 0);
    }

    #[tokio::test]
    async fn s04d_close_during_a_stalled_write_returns_and_reports_the_call() {
        let mut rig = Rig::new().await;
        completed(rig.shell("true").outcome().await);
        let link = rig.switch.link(0).await;
        link.stall_writes();
        let mut call = rig.shell("touch ran");
        link.stalled().await;
        let report = rig.close(1);
        assert_eq!(report.possibly_executed.len(), 1);
        assert_eq!(
            unknown(call.outcome().await),
            (UnknownReason::Closed, None, false)
        );
        rig.drops.wait(2).await;
    }

    #[tokio::test]
    async fn s04e_shutdown_ends_a_wait_for_a_lease_without_admitting_it() {
        let rig = Rig::new().await;
        let handle = rig.handle(1);
        let (release, gate) = watch::channel(());
        *handle.gate.lock().unwrap() = Some(gate);
        let mut asked = handle.asked.subscribe();
        let target = CloudTarget(handle.clone());
        let mut call = rig.pool.dispatch(&target, rig.remote("shell", json!({})));
        asked.wait_for(|asked| *asked == 1).await.unwrap();
        assert!(rig.pool.shutdown().closed.is_empty());
        assert_eq!(
            call.outcome().await,
            RemoteOutcome::NotSent(NotSent::Shutdown)
        );
        drop(release);
        assert_eq!(rig.pool.probe().count(ProbeEvent::Admitted), 0);
        assert_eq!(rig.switch.launches(), 0);
        let control = rig.pool.control(&rig.target(1)).await;
        assert_eq!(control.unwrap_err(), NotSent::Shutdown);
    }

    #[tokio::test]
    async fn s05a_a_cancel_while_waiting_for_the_lease_sends_nothing() {
        let rig = Rig::new().await;
        let handle = rig.handle(1);
        let (_release, gate) = watch::channel(());
        *handle.gate.lock().unwrap() = Some(gate);
        let mut asked = handle.asked.subscribe();
        let target = CloudTarget(handle.clone());
        let mut call = rig.pool.dispatch(&target, rig.remote("shell", json!({})));
        asked.wait_for(|asked| *asked == 1).await.unwrap();
        call.cancel();
        assert_eq!(
            call.outcome().await,
            RemoteOutcome::NotSent(NotSent::Cancelled)
        );
        assert_eq!(rig.switch.launches(), 0);
    }

    #[tokio::test]
    async fn s05b_a_cancel_of_a_running_call_stops_it_on_its_own_executor() {
        let mut rig = Rig::new().await;
        let (mut call, _release) = rig.waiting().await;
        call.cancel();
        assert_eq!(
            call.outcome().await,
            RemoteOutcome::Cancelled {
                cause: Some(CancelCause::Requested),
                settled: true,
                recovered: false,
            }
        );
        rig.drops.wait(1).await;
        assert_eq!(rig.switch.launches(), 1);
    }

    #[tokio::test]
    async fn s05c_a_cancel_held_in_the_stop_procedure_gives_one_outcome() {
        let rig = Rig::new().await;
        let (held, resume) = (Fifo::new(), Release::new());
        rig.env
            .faults(&json!({"stop_hold": {"reached": held.path(), "release": resume.path()}}));
        let (mut call, _release) = rig.waiting().await;
        call.cancel();
        held.read().await;
        resume.release();
        let outcome = call.outcome().await;
        assert!(matches!(
            outcome,
            RemoteOutcome::Cancelled { settled: true, .. }
        ));
        assert_eq!(call.outcome().await, outcome);
        assert_eq!(rig.query(call.record_id()).await, State::Interrupted);
    }

    #[tokio::test]
    async fn s05d_a_dropped_call_keeps_its_lease_until_the_ledger_is_final() {
        let mut rig = Rig::new().await;
        let (held, resume) = (Fifo::new(), Release::new());
        rig.env
            .faults(&json!({"stop_hold": {"reached": held.path(), "release": resume.path()}}));
        let (call, _release) = rig.waiting().await;
        let record = call.record_id().to_owned();
        drop(call);
        held.read().await;
        // The stop is not proven, so the call still owns its lease.
        assert!(!rig.drops.has(1));
        resume.release();
        rig.drops.wait(1).await;
        assert_eq!(rig.query(&record).await, State::Interrupted);
    }

    #[tokio::test]
    async fn s06_an_unproven_result_keeps_the_lease_until_the_ledger_is_final() {
        let mut rig = Rig::new().await;
        let (held, resume) = (Fifo::new(), Release::new());
        rig.env.faults(&json!({
            "notify_ms": 100,
            "stop_hold": {"reached": held.path(), "release": resume.path()},
        }));
        let (mut call, _release) = rig.waiting().await;
        call.cancel();
        assert_eq!(
            call.outcome().await,
            RemoteOutcome::Cancelled {
                cause: Some(CancelCause::Requested),
                settled: false,
                recovered: false,
            }
        );
        let mut next = rig.shell("true");
        assert_eq!(
            next.outcome().await,
            RemoteOutcome::NotStarted(Refusal::Busy)
        );
        rig.drops.wait(2).await;
        assert!(!rig.drops.has(1));
        held.read().await;
        resume.release();
        rig.drops.wait(1).await;
        assert!(rig.handoffs.try_recv().is_err());
    }

    #[tokio::test]
    async fn s07_a_stop_that_cannot_be_proven_is_handed_off() {
        let mut rig = Rig::new().await;
        // The notify deadline is out of reach: only the failed proof sends the result.
        rig.env.faults(&json!({
            "reap": true, "notify_ms": 1_000_000_000_u64, "proof_ms": 2_000_000_000_u64,
        }));
        let mut call = rig.shell("echo ran");
        assert!(matches!(
            call.outcome().await,
            RemoteOutcome::Completed { settled: false, .. }
        ));
        let handoff = rig.handoffs.recv().await.unwrap();
        assert_eq!(handoff.reason, HandoffReason::Unsettleable);
        assert_eq!(handoff.calls[0].record_id, call.record_id());
        assert_eq!(handoff.calls[0].cause, UnconfirmedCause::NotProven);
        assert_eq!(
            handoff.calls[0].last_observed.unwrap().state,
            StateKind::ResultUnsettled
        );
        assert!(!rig.drops.has(1));
        let mut next = rig.shell("true");
        assert_eq!(
            blocked_by(next.outcome().await, call.record_id()),
            Some(StateKind::ResultUnsettled)
        );
    }

    #[tokio::test]
    async fn s09_a_held_environment_stops_neither_its_queries_nor_another_environment() {
        let rig = Rig::over(Env::named("env-a").await);
        let other = Env::named("env-b").await;
        installed(&other);
        let (mut held, release) = rig.waiting().await;
        assert_eq!(rig.query(held.record_id()).await, State::Running);
        let target = CloudTarget(rig.handle_of(&other, other.provider.clone(), 1));
        let mut call = rig
            .pool
            .dispatch(&target, rig.remote("shell", json!({"command": "echo b"})));
        assert!(completed(call.outcome().await).contains('b'));
        release.release();
        completed(held.outcome().await);
    }

    #[tokio::test]
    async fn s10a_a_lost_connection_to_a_live_executor_is_only_asked_about() {
        let mut rig = Rig::new().await;
        let (mut call, release) = rig.waiting().await;
        rig.switch.link(0).await.cut();
        assert_eq!(
            unknown(call.outcome().await),
            (
                UnknownReason::Transport(DeathCause::Eof),
                Some(StateKind::Running),
                false
            )
        );
        only_queries(&rig, 1..2).await;
        assert_eq!(starts(&rig.env), 1);
        assert!(!rig.drops.has(1));
        release.release();
        rig.drops.wait(1).await;
        assert!(rig.handoffs.try_recv().is_err());
    }

    #[tokio::test]
    async fn s10b_a_result_lost_on_the_way_is_read_from_the_ledger() {
        let mut rig = Rig::new().await;
        let (mut call, release) = rig.waiting().await;
        rig.switch.link(0).await.cut_on_result();
        release.release();
        match call.outcome().await {
            RemoteOutcome::Completed {
                result,
                settled: true,
                recovered: true,
            } => assert_eq!(result.content, "released"),
            other => panic!("{other:?}"),
        }
        only_queries(&rig, 1..2).await;
        rig.drops.wait(1).await;
    }

    #[tokio::test]
    async fn s10c_a_cancel_that_cannot_be_written_is_not_sent_to_another_executor() {
        let mut rig = Rig::new().await;
        let (mut call, release) = rig.waiting().await;
        let link = rig.switch.link(0).await;
        let mut recovery = rig.switch.hold_exec(&["evorch-launch"]);
        link.fail_writes();
        call.cancel();
        recovery.arrived(1).await;
        release.release();
        link.results(1).await;
        drop(recovery);
        match call.outcome().await {
            RemoteOutcome::Completed {
                settled: true,
                recovered: true,
                ..
            } => {}
            other => panic!("{other:?}"),
        }
        only_queries(&rig, 1..2).await;
        rig.drops.wait(1).await;
    }

    #[tokio::test]
    async fn s10d_a_recovery_that_cannot_connect_hands_off_after_one_attempt() {
        let mut rig = Rig::new().await;
        let (mut call, _release) = rig.waiting().await;
        rig.launcher_fails();
        rig.switch.link(0).await.cut();
        assert_eq!(
            unknown(call.outcome().await),
            (UnknownReason::Transport(DeathCause::Eof), None, false)
        );
        let handoff = rig.handoffs.recv().await.unwrap();
        assert_eq!(handoff.reason, HandoffReason::Unreachable);
        assert_eq!(handoff.calls[0].record_id, call.record_id());
        assert_eq!(handoff.leases.len(), 1);
        assert_eq!(rig.switch.launches(), 2);
        assert!(!rig.drops.has(1));
    }

    #[tokio::test]
    async fn s10e_a_dead_executor_leaves_an_unconfirmed_stop() {
        let mut rig = Rig::new().await;
        let (mut call, _release) = rig.waiting().await;
        // Returns after the executor's exit; only then does the pool hear of the loss.
        rig.switch.link(0).await.cut_and_kill().await;
        assert_eq!(
            unknown(call.outcome().await),
            (
                UnknownReason::Transport(DeathCause::Eof),
                Some(StateKind::StopUnconfirmed),
                false
            )
        );
        let handoff = rig.handoffs.recv().await.unwrap();
        assert_eq!(handoff.reason, HandoffReason::Unsettleable);
        assert!(!rig.drops.has(1));
        only_queries(&rig, 1..2).await;
        let mut next = rig.shell("true");
        assert_eq!(
            blocked_by(next.outcome().await, call.record_id()),
            Some(StateKind::StopUnconfirmed)
        );
    }

    #[tokio::test]
    async fn s11b_recovery_and_the_watcher_share_one_connection_after_a_death() {
        let mut rig = Rig::new().await;
        let (mut call, release) = rig.waiting().await;
        let adopted = rig.adopt(call.record_id()).await;
        let link = rig.switch.link(0).await;
        // The watcher's first query is answered before the session dies.
        link.states(1).await;
        let mut connecting = rig.switch.hold_exec(&["evorch-launch"]);
        let notice = rig.pool.probe().hold(ProbeEvent::DieBeforeNotify);
        link.cut();
        rig.reached(ProbeEvent::DieBeforeNotify, 1).await;
        // The watcher finds no session and connects.
        connecting.arrived(1).await;
        drop(notice);
        rig.reached(ProbeEvent::JoinedConnecting, 1).await;
        drop(connecting);
        assert_eq!(
            unknown(call.outcome().await),
            (
                UnknownReason::Transport(DeathCause::Eof),
                Some(StateKind::Running),
                false
            )
        );
        assert_eq!(rig.switch.launches(), 2);
        release.release();
        rig.drops.wait(1).await;
        rig.drops.wait(adopted).await;
        only_queries(&rig, 1..2).await;
        assert!(rig.handoffs.try_recv().is_err());
    }

    #[tokio::test]
    async fn s14a_adopted_calls_are_each_settled_on_their_own() {
        let mut rig = Rig::new().await;
        // One call whose executor died with it, its gate then opened by hand so that the
        // same ledger can also hold a finished and a running call.
        let mut dead = rig.env.client().await;
        let started = Fifo::new();
        let unconfirmed = dead
            .call(
                "test_wait",
                json!({"started": started.path(), "release": Release::new().path()}),
            )
            .await;
        started.read().await;
        let (stdin, _frames, mut control) = dead.conn.into_parts();
        control.kill().unwrap();
        control.wait().await.unwrap();
        drop(stdin);
        fs::write(
            rig.env.ledger_dir().join("gate"),
            r#"{"v":1,"holder":null,"instance":"test","at":0}"#,
        )
        .unwrap();
        let mut live = rig.env.client().await;
        let (finished, _) = live.run("shell", json!({"command": "true"})).await;
        let (started, release) = (Fifo::new(), Release::new());
        let running = live
            .call(
                "test_wait",
                json!({"started": started.path(), "release": release.path()}),
            )
            .await;
        started.read().await;

        let control = rig.pool.control(&rig.target(1)).await.unwrap();
        let mut calls = Vec::new();
        for record in [&finished, &running, &unconfirmed] {
            calls.push((recorded(record), rig.handle(1).lease().await.unwrap()));
        }
        rig.pool.adopt(&control, calls).unwrap();

        rig.drops.wait(2).await;
        let handoff = rig.handoffs.recv().await.unwrap();
        assert_eq!(handoff.reason, HandoffReason::Unsettleable);
        assert_eq!(handoff.calls.len(), 1);
        assert_eq!(handoff.calls[0].record_id, unconfirmed);
        assert_eq!(handoff.calls[0].cause, UnconfirmedCause::Adopted);
        assert!(!rig.drops.has(3));
        release.release();
        live.outcome(&running).await;
        rig.drops.wait(3).await;
        drop(handoff);
        rig.drops.wait(4).await;
    }

    #[tokio::test]
    async fn s14a_close_while_the_watcher_connects_reports_the_adopted_call() {
        let mut rig = Rig::new().await;
        let mut live = rig.env.client().await;
        let (started, release) = (Fifo::new(), Release::new());
        let running = live
            .call(
                "test_wait",
                json!({"started": started.path(), "release": release.path()}),
            )
            .await;
        started.read().await;
        let adopted = rig.adopt(&running).await;
        let link = rig.switch.link(0).await;
        link.states(1).await;
        let activation = Activation::hold(&rig.env);
        link.cut();
        activation.reached.read().await;
        let reconnect = rig.switch.link(1).await;

        let report = rig.close(1);
        assert_eq!(report.possibly_executed.len(), 1);
        assert_eq!(report.possibly_executed[0].record_id, running);
        reconnect.closed().await;
        rig.drops.wait(adopted).await;
        activation.release.release();
        release.release();
        live.outcome(&running).await;
        assert!(rig.handoffs.try_recv().is_err());
    }

    #[tokio::test]
    async fn s14a_calls_are_not_adopted_across_incarnations() {
        let mut rig = Rig::new().await;
        let control = rig.pool.control(&rig.target(1)).await.unwrap();
        let newer = rig.handle(2).lease().await.unwrap();
        let rejected = rig
            .pool
            .adopt(&control, vec![(recorded(&id()), newer)])
            .unwrap_err();
        assert_eq!(
            rejected.reason,
            remote_exec::session::AdoptRejectReason::KeyMismatch
        );
        rig.drops.wait(2).await;

        let replacement = rig.pool.control(&rig.target(2)).await.unwrap();
        let older = rig.handle(1).lease().await.unwrap();
        let rejected = rig
            .pool
            .adopt(&control, vec![(recorded(&id()), older)])
            .unwrap_err();
        assert_eq!(
            rejected.reason,
            remote_exec::session::AdoptRejectReason::Retired
        );
        assert_eq!(rejected.calls.len(), 1);
        rig.drops.wait(4).await;
        assert_eq!(
            control.query(&id(), None).await,
            Err(remote_exec::session::ControlError::Retired)
        );
        assert!(control.welcome().is_none());
        assert!(replacement.welcome().is_some());
    }

    #[tokio::test]
    async fn s14b_a_watcher_that_cannot_connect_hands_off_only_unconfirmed_calls() {
        let mut rig = Rig::new().await;
        let (mut sent, _release) = rig.waiting().await;
        let waiting = rig.shell("true");
        rig.reached(ProbeEvent::PermitWaiting, 1).await;
        let control = rig.pool.control(&rig.target(1)).await.unwrap();
        // Leases: 1 sent, 2 waiting, 3 the control, 4 and 5 adopt's control and call.
        let adopted = rig.adopt(sent.record_id()).await;
        let link = rig.switch.link(0).await;
        link.states(1).await;
        rig.launcher_fails();
        // The written call does not hear of the death, so it stays written.
        let notice = rig.pool.probe().hold(ProbeEvent::DieBeforeNotify);
        link.cut();

        let handoff = rig.handoffs.recv().await.unwrap();
        assert_eq!(handoff.reason, HandoffReason::Unreachable);
        assert_eq!(handoff.calls.len(), 1);
        assert_eq!(handoff.calls[0].cause, UnconfirmedCause::Adopted);
        for kept in [1, 2, 3] {
            assert!(!rig.drops.has(kept), "lease {kept}");
        }
        assert!(!rig.drops.has(adopted));
        drop(notice);
        unknown(sent.outcome().await);
        assert_eq!(
            rig.handoffs.recv().await.unwrap().calls[0].record_id,
            sent.record_id()
        );
        drop((waiting, control));
    }

    #[tokio::test]
    async fn s16a_a_control_joins_the_connection_of_a_call_and_does_not_wait_for_its_tool() {
        let rig = Rig::new().await;
        let activation = Activation::hold(&rig.env);
        let (started, release) = (Fifo::new(), Release::new());
        let mut call = rig.dispatch(
            "test_wait",
            json!({"started": started.path(), "release": release.path()}),
        );
        activation.reached.read().await;
        let (pool, target) = (Arc::clone(&rig.pool), rig.target(1));
        let control = tokio::spawn(async move { pool.control(&target).await });
        rig.reached(ProbeEvent::JoinedConnecting, 1).await;
        activation.release.release();
        let control = control.await.unwrap().unwrap();
        started.read().await;
        let state = control.query(call.record_id(), None).await.unwrap();
        assert_eq!(state, State::Running);
        let listed = control.list(RUN, &["call-0".to_owned()]).await.unwrap();
        assert_eq!(listed.entries.len(), 1);
        release.release();
        completed(call.outcome().await);
        assert_eq!(rig.switch.launches(), 1);
    }

    #[tokio::test]
    async fn s16b_a_connection_goes_on_while_another_lease_holder_waits_for_it() {
        let mut rig = Rig::new().await;
        let activation = Activation::hold(&rig.env);
        let call = rig.shell("true");
        activation.reached.read().await;
        let (pool, target) = (Arc::clone(&rig.pool), rig.target(1));
        let control = tokio::spawn(async move { pool.control(&target).await });
        rig.reached(ProbeEvent::JoinedConnecting, 1).await;
        drop(call);
        rig.drops.wait(1).await;
        assert_eq!(rig.pool.probe().count(ProbeEvent::ConnectInvalidated), 0);
        activation.release.release();
        let control = control.await.unwrap().unwrap();
        assert!(control.welcome().is_some());
        assert_eq!(rig.switch.launches(), 1);
    }

    #[tokio::test]
    async fn s16c_the_last_lease_holder_takes_the_connection_attempt_with_it() {
        for by_control in [false, true] {
            let mut rig = Rig::new().await;
            let activation = Activation::hold(&rig.env);
            let waiter = if by_control {
                let (pool, target) = (Arc::clone(&rig.pool), rig.target(1));
                Err(tokio::spawn(async move { pool.control(&target).await }))
            } else {
                Ok(rig.shell("true"))
            };
            activation.reached.read().await;
            let link = rig.switch.link(0).await;
            match waiter {
                Ok(call) => drop(call),
                Err(task) => task.abort(),
            }
            rig.reached(ProbeEvent::ConnectInvalidated, 1).await;
            rig.drops.wait(1).await;
            link.closed().await;
            activation.release.release();
            // A new operation connects anew: nothing was attached.
            completed(rig.shell("true").outcome().await);
            assert_eq!(rig.switch.launches(), 2, "by_control={by_control}");
        }
    }
}

#[tokio::test]
async fn s02a_a_late_lease_of_an_older_incarnation_is_refused() {
    let mut rig = Rig::new().await;
    completed(rig.shell("true").outcome().await);
    completed(
        rig.dispatch_at(2, "shell", json!({"command": "true"}))
            .outcome()
            .await,
    );
    let launches = rig.switch.launches();
    let mut late = rig.shell("touch ran");
    assert_eq!(
        late.outcome().await,
        RemoteOutcome::NotSent(NotSent::StaleIncarnation)
    );
    rig.drops.wait(3).await;
    completed(
        rig.dispatch_at(2, "shell", json!({"command": "true"}))
            .outcome()
            .await,
    );
    assert_eq!(rig.switch.launches(), launches);
    assert!(!rig.env.checkout().join("ran").exists());
    assert!(rig.handoffs.try_recv().is_err());
}

#[tokio::test]
async fn s02b_a_close_is_remembered_for_an_environment_not_yet_seen() {
    let mut rig = Rig::over(Env::named("env-a").await);
    let other = Env::named("env-b").await;
    installed(&other);
    assert!(rig.close(1).closed.is_empty());
    let mut late = rig.shell("touch ran");
    assert_eq!(
        late.outcome().await,
        RemoteOutcome::NotSent(NotSent::Closed)
    );
    rig.drops.wait(1).await;
    assert_eq!(rig.switch.launches(), 0);
    let target = CloudTarget(rig.handle_of(&other, other.provider.clone(), 1));
    let mut call = rig
        .pool
        .dispatch(&target, rig.remote("shell", json!({"command": "true"})));
    completed(call.outcome().await);
    assert!(!rig.env.checkout().join("ran").exists());
}

#[tokio::test]
async fn s08_a_superseded_session_is_replaced_by_the_next_call() {
    let rig = Rig::new().await;
    completed(rig.shell("true").outcome().await);
    let _other = rig.env.client().await;
    let mut superseded = rig.shell("touch ran");
    assert_eq!(
        superseded.outcome().await,
        RemoteOutcome::NotStarted(Refusal::Superseded)
    );
    assert!(!rig.env.checkout().join("ran").exists());
    completed(rig.shell("true").outcome().await);
    assert_eq!(rig.switch.launches(), 2);
    let mut refused = rig.dispatch("run_js", json!({}));
    assert_eq!(
        refused.outcome().await,
        RemoteOutcome::NotStarted(Refusal::Rejected(RejectReason::Tool))
    );
}

#[tokio::test]
async fn s11a_a_connection_of_unknown_outcome_is_not_repeated() {
    let mut rig = Rig::new().await;
    rig.launcher_fails();
    let mut call = rig.shell("touch ran");
    assert!(matches!(
        call.outcome().await,
        RemoteOutcome::NotSent(NotSent::Connect(_))
    ));
    rig.drops.wait(1).await;
    assert_eq!(rig.switch.launches(), 1);
}
