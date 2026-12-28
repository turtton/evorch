//! Unit tests of the pool and its sessions (S11, S12, S13, S15 and S17 of the plan).
//!
//! The provider is a fake whose execs hand their streams to the test, so the test is the
//! executor: it decides every answer and its order. Tests of time run on tokio's paused
//! clock.

use std::collections::BTreeSet;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use cloud::{
    Capabilities, CheckpointId, CheckpointRef, CloudError, CloudProvider, CreateSpec,
    EnvironmentId, EnvironmentInfo, ExecControl, ExecOutcome, ExecSpec, ExecStream, Op,
    ProviderKind, SpendLimit, UsageQuery, UsageReport,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::connect::ConnectOptions;
use crate::install::ExecutorBundle;
use crate::protocol::{
    Activation, BlockedReason, CancelCause, CoreFrame, ExecFrame, FrameReader, GateStatus,
    GateSummary, GuardInfo, LedgerInfo, ListEntry, Listed, ListedLedger, MAX_CONTENT,
    MAX_WHOLE_TEXT, Outcome, RejectReason, State, StateKind, StateSummary, UnknownReason as Why,
    Welcome, WireImage, WireResult, decode, encode,
};
use crate::testing::ProbeEvent;

use super::outcome::{Disposition, from_result, from_state, state_within_bounds, within_bounds};
use super::pool::CALL_HORIZON;
use super::*;

/// What the core sees of one launch.
struct Executor {
    /// `None` once the executor stopped reading: the core's writes then fail.
    from: Option<FrameReader<BufReader<DuplexStream>>>,
    to: DuplexStream,
    control_drops: Arc<AtomicUsize>,
}

impl Executor {
    async fn line(&mut self) -> Option<Vec<u8>> {
        self.from
            .as_mut()
            .expect("still reading")
            .line()
            .await
            .ok()?
    }

    async fn recv(&mut self) -> CoreFrame {
        decode(&self.line().await.expect("a frame")).expect("a core frame")
    }

    /// The next frame if one is complete now.
    async fn pending(&mut self) -> Option<CoreFrame> {
        let mut line = std::pin::pin!(self.line());
        match poll_once(&mut line).await {
            Poll::Ready(line) => line.map(|line| decode(&line).unwrap()),
            Poll::Pending => None,
        }
    }

    async fn send(&mut self, frame: ExecFrame) {
        // The core may have given the session up.
        let _ = self.to.write_all(&encode(&frame).unwrap()).await;
    }

    async fn welcome(&mut self) {
        assert!(matches!(self.recv().await, CoreFrame::Hello { .. }));
        self.send(ExecFrame::Welcome(Box::new(Welcome {
            v: 1,
            instance: uuid::Uuid::new_v4().to_string(),
            root: "/fake".to_owned(),
            checkout: "/fake/project".to_owned(),
            bid: String::new(),
            ledger: LedgerInfo {
                id: None,
                damaged: false,
            },
            gate: gate(),
            activation: Activation::Absent,
            guard: GuardInfo {
                manifest: String::new(),
            },
        })))
        .await;
    }

    async fn called(&mut self) -> String {
        match self.recv().await {
            CoreFrame::Call { id, .. } => id,
            other => panic!("{other:?}"),
        }
    }

    async fn queried(&mut self) -> (u64, String) {
        match self.recv().await {
            CoreFrame::Query { req, id } => (req, id),
            other => panic!("{other:?}"),
        }
    }

    async fn result(&mut self, id: &str, outcome: Outcome) {
        self.send(ExecFrame::Result {
            id: id.to_owned(),
            outcome,
        })
        .await;
    }

    async fn state(&mut self, (req, id): (u64, String), state: State) {
        self.send(ExecFrame::State { req, id, state }).await;
    }
}

async fn poll_once<F: Future>(future: &mut Pin<&mut F>) -> Poll<F::Output> {
    poll_fn(|context| Poll::Ready(future.as_mut().poll(context))).await
}

fn gate() -> GateSummary {
    GateSummary {
        status: GateStatus::Ok,
        holder: None,
        holder_state: None,
    }
}

fn ran(stopped: bool) -> Outcome {
    Outcome::Completed {
        result: result("ran"),
        stopped,
    }
}

fn result(content: &str) -> WireResult {
    WireResult {
        content: content.to_owned(),
        is_error: false,
        images: Vec::new(),
        detail: None,
        whole_text: None,
    }
}

struct FakeControl(Arc<AtomicUsize>);

#[async_trait]
impl ExecControl for FakeControl {
    async fn wait(&mut self) -> Result<ExecOutcome, CloudError> {
        std::future::pending().await
    }

    fn kill(&mut self) -> Result<(), CloudError> {
        Ok(())
    }
}

impl Drop for FakeControl {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

struct Ended;

#[async_trait]
impl ExecControl for Ended {
    async fn wait(&mut self) -> Result<ExecOutcome, CloudError> {
        Ok(ExecOutcome::Exited(0))
    }

    fn kill(&mut self) -> Result<(), CloudError> {
        Ok(())
    }
}

struct FakeProvider {
    launches: AtomicUsize,
    launched: mpsc::UnboundedSender<Executor>,
    fail_launch: AtomicBool,
    /// How much of the core's writing fits before the executor reads.
    capacity: AtomicUsize,
}

#[async_trait]
impl CloudProvider for FakeProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Fly
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            fork: false,
            readable_spend_limit: false,
            usage_api: false,
            egress_control: false,
        }
    }

    async fn exec(&self, _: &EnvironmentId, spec: &ExecSpec) -> Result<ExecStream, CloudError> {
        if !spec.argv().iter().any(|arg| arg == "evorch-launch") {
            return Ok(ExecStream {
                stdin: Box::new(tokio::io::sink()),
                stdout: Box::new(std::io::Cursor::new(b"ready\n".to_vec())),
                control: Box::new(Ended),
            });
        }
        self.launches.fetch_add(1, Ordering::SeqCst);
        if self.fail_launch.load(Ordering::SeqCst) {
            return Err(CloudError::OutcomeUnknown { op: Op::Exec });
        }
        let (stdin, from) = tokio::io::duplex(self.capacity.load(Ordering::SeqCst));
        let (to, stdout) = tokio::io::duplex(64 * 1024);
        let drops = Arc::new(AtomicUsize::new(0));
        let _ = self.launched.send(Executor {
            from: Some(FrameReader::new(BufReader::new(from))),
            to,
            control_drops: Arc::clone(&drops),
        });
        Ok(ExecStream {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            control: Box::new(FakeControl(drops)),
        })
    }

    async fn create(&self, _: &CreateSpec) -> Result<EnvironmentInfo, CloudError> {
        unimplemented!("the pool never manages environments")
    }

    async fn fork(&self, _: &CheckpointRef, _: &CreateSpec) -> Result<EnvironmentInfo, CloudError> {
        unimplemented!("the pool never manages environments")
    }

    async fn checkpoint(
        &self,
        _: &EnvironmentId,
        _: Option<&str>,
    ) -> Result<CheckpointId, CloudError> {
        unimplemented!("the pool never manages environments")
    }

    async fn sleep(&self, _: &EnvironmentId) -> Result<(), CloudError> {
        unimplemented!("the pool never manages environments")
    }

    async fn wake(&self, _: &EnvironmentId) -> Result<(), CloudError> {
        unimplemented!("the pool never wakes an environment")
    }

    async fn destroy(&self, _: &EnvironmentId) -> Result<(), CloudError> {
        unimplemented!("the pool never manages environments")
    }

    async fn list(&self) -> Result<Vec<EnvironmentInfo>, CloudError> {
        unimplemented!("the pool never manages environments")
    }

    async fn usage(&self, _: &UsageQuery) -> Result<UsageReport, CloudError> {
        unimplemented!("the pool never manages environments")
    }

    async fn spend_limit(&self, _: &EnvironmentId) -> Result<SpendLimit, CloudError> {
        unimplemented!("the pool never manages environments")
    }
}

struct FakeLease {
    key: SessionKey,
    provider: Arc<FakeProvider>,
    serial: usize,
    dropped: mpsc::UnboundedSender<usize>,
}

impl CallLease for FakeLease {
    fn key(&self) -> &SessionKey {
        &self.key
    }

    fn provider(&self) -> Arc<dyn CloudProvider> {
        self.provider.clone()
    }
}

impl Drop for FakeLease {
    fn drop(&mut self) {
        let _ = self.dropped.send(self.serial);
    }
}

struct FakeHandle {
    key: SessionKey,
    provider: Arc<FakeProvider>,
    serials: Arc<AtomicUsize>,
    dropped: mpsc::UnboundedSender<usize>,
}

#[async_trait]
impl EnvironmentHandle for FakeHandle {
    async fn lease(&self) -> Result<Box<dyn CallLease>, LeaseError> {
        Ok(Box::new(FakeLease {
            key: self.key.clone(),
            provider: Arc::clone(&self.provider),
            serial: self.serials.fetch_add(1, Ordering::SeqCst) + 1,
            dropped: self.dropped.clone(),
        }))
    }
}

type Reaction = Box<dyn Fn(&Handoff) + Send + Sync>;

struct FakeObserver {
    handoffs: mpsc::UnboundedSender<Handoff>,
    reaction: Arc<Mutex<Option<Reaction>>>,
}

impl PoolObserver for FakeObserver {
    fn handoff(&self, handoff: Handoff) {
        if let Some(react) = &*self.reaction.lock().unwrap() {
            react(&handoff);
        }
        let _ = self.handoffs.send(handoff);
    }

    fn blocked(&self, _: &SessionKey, _: &BlockedNotice) {}
}

struct Rig {
    provider: Arc<FakeProvider>,
    launched: mpsc::UnboundedReceiver<Executor>,
    pool: Arc<SessionPool>,
    handoffs: mpsc::UnboundedReceiver<Handoff>,
    reaction: Arc<Mutex<Option<Reaction>>>,
    drops: mpsc::UnboundedReceiver<usize>,
    dropped_seen: BTreeSet<usize>,
    serials: Arc<AtomicUsize>,
    dropped: mpsc::UnboundedSender<usize>,
}

fn bundle() -> ExecutorBundle {
    let mut executor = b"\x7fELF\x02".to_vec();
    executor.resize(18, 0);
    executor.extend([62, 0]);
    let helper = b"helper".to_vec();
    let digest: String = Sha256::digest(&helper)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let manifest = json!({
        "purpose": "distribution",
        "helper": {"file": "evorch-process-guard", "size_bytes": helper.len(), "sha256": digest},
    });
    ExecutorBundle::from_parts(executor, helper, serde_json::to_vec(&manifest).unwrap()).unwrap()
}

fn env() -> EnvironmentId {
    EnvironmentId::new("env-fake")
}

impl Rig {
    fn new() -> Self {
        let (launched, receiver) = mpsc::unbounded_channel();
        let (handoffs, received) = mpsc::unbounded_channel();
        let (dropped, drops) = mpsc::unbounded_channel();
        let reaction: Arc<Mutex<Option<Reaction>>> = Arc::default();
        let observer = FakeObserver {
            handoffs,
            reaction: Arc::clone(&reaction),
        };
        let config = PoolConfig {
            bundle: Arc::new(bundle()),
            connect: ConnectOptions::default(),
        };
        Self {
            provider: Arc::new(FakeProvider {
                launches: AtomicUsize::new(0),
                launched,
                fail_launch: AtomicBool::new(false),
                capacity: AtomicUsize::new(64 * 1024),
            }),
            launched: receiver,
            pool: SessionPool::new(config, Arc::new(observer)),
            handoffs: received,
            reaction,
            drops,
            dropped_seen: BTreeSet::new(),
            serials: Arc::new(AtomicUsize::new(0)),
            dropped,
        }
    }

    fn handle(&self, incarnation: u64) -> Arc<FakeHandle> {
        Arc::new(FakeHandle {
            key: SessionKey {
                env: env(),
                incarnation: Incarnation(incarnation),
            },
            provider: Arc::clone(&self.provider),
            serials: Arc::clone(&self.serials),
            dropped: self.dropped.clone(),
        })
    }

    fn target(&self, incarnation: u64) -> CloudTarget {
        CloudTarget(self.handle(incarnation))
    }

    async fn lease(&self) -> (Box<dyn CallLease>, usize) {
        let lease = self.handle(1).lease().await.unwrap();
        (lease, self.serials.load(Ordering::SeqCst))
    }

    fn dispatch_with(&self, incarnation: u64, parent: Option<&str>) -> PendingCall {
        let call = RemoteCall {
            tool: "shell".to_owned(),
            args: Value::Null,
            run_id: "run".to_owned(),
            call_id: "call".to_owned(),
            parent_call_id: parent.map(str::to_owned),
        };
        self.pool.dispatch(&self.target(incarnation), call)
    }

    fn dispatch(&self) -> PendingCall {
        self.dispatch_with(1, None)
    }

    /// The next launch, welcomed.
    async fn executor(&mut self) -> Executor {
        let mut executor = self.launched.recv().await.unwrap();
        executor.welcome().await;
        executor
    }

    /// A control on a new launch.
    async fn control(&mut self) -> (Arc<Control>, Executor) {
        let (pool, target) = (Arc::clone(&self.pool), self.target(1));
        let control = tokio::spawn(async move { pool.control(&target).await.unwrap() });
        let executor = self.executor().await;
        (Arc::new(control.await.unwrap()), executor)
    }

    /// Takes a call over with the control, under a new lease whose serial is returned.
    async fn adopt(&self, control: &Control, record_id: &str) -> usize {
        let (lease, serial) = self.lease().await;
        let call = UnconfirmedCall {
            record_id: record_id.to_owned(),
            run_id: "run".to_owned(),
            call_id: "call".to_owned(),
            parent_call_id: None,
            tool: "shell".to_owned(),
            cause: UnconfirmedCause::Lost,
            last_observed: None,
        };
        self.pool.adopt(control, vec![(call, lease)]).unwrap();
        serial
    }

    fn dropped(&mut self) -> &BTreeSet<usize> {
        while let Ok(serial) = self.drops.try_recv() {
            assert!(self.dropped_seen.insert(serial), "{serial} dropped twice");
        }
        &self.dropped_seen
    }

    async fn dropped_now(&mut self, serial: usize) {
        while !self.dropped_seen.contains(&serial) {
            let dropped = self.drops.recv().await.unwrap();
            assert!(self.dropped_seen.insert(dropped), "{dropped} dropped twice");
        }
    }

    fn launches(&self) -> usize {
        self.provider.launches.load(Ordering::SeqCst)
    }
}

fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn unknown(outcome: RemoteOutcome) -> UnknownReason {
    match outcome {
        RemoteOutcome::Unknown { reason, .. } => reason,
        other => panic!("{other:?}"),
    }
}

fn spawn_query(control: &Arc<Control>) -> tokio::task::JoinHandle<Result<State, ControlError>> {
    let control = Arc::clone(control);
    tokio::spawn(async move { control.query(&id(), None).await })
}

#[tokio::test]
async fn s12a_a_frame_is_written_to_its_end_after_its_caller_is_gone() {
    let mut rig = Rig::new();
    rig.provider.capacity.store(16, Ordering::SeqCst);
    let (control, mut executor) = rig.control().await;
    let first = id();
    {
        let mut asked = std::pin::pin!(control.query(&first, None));
        assert!(poll_once(&mut asked).await.is_pending());
        tokio::task::yield_now().await;
        // The writer filled the 16 bytes and is in the middle of the line.
        assert!(executor.pending().await.is_none());
    }
    assert_eq!(executor.queried().await.1, first);
    let second = id();
    let (answer, ()) = tokio::join!(control.query(&second, None), async {
        let asked = executor.queried().await;
        assert_eq!(asked.1, second);
        executor.state(asked, State::Running).await;
    });
    assert_eq!(answer, Ok(State::Running));
}

#[tokio::test(start_paused = true)]
async fn s12b_eight_unanswered_requests_end_the_session() {
    let mut rig = Rig::new();
    let (control, mut executor) = rig.control().await;
    let asked = Instant::now();
    let waiting: Vec<_> = (0..9).map(|_| spawn_query(&control)).collect();
    for _ in 0..8 {
        executor.queried().await;
    }
    assert!(
        executor.pending().await.is_none(),
        "a ninth request was sent"
    );
    for query in waiting {
        assert_eq!(
            query.await.unwrap(),
            Err(ControlError::Transport(DeathCause::RequestTimeout))
        );
    }
    assert_eq!(asked.elapsed().as_secs(), 60);
    assert!(control.welcome().is_none());
}

#[tokio::test]
async fn s12c_a_result_and_a_failing_write_resolve_a_call_once() {
    for result_first in [true, false] {
        let mut rig = Rig::new();
        let (control, mut executor) = rig.control().await;
        let mut call = rig.dispatch();
        let record = executor.called().await;
        if result_first {
            let hold = rig.pool.probe().hold(ProbeEvent::BeforeFinish);
            executor.result(&record, ran(true)).await;
            rig.pool.probe().reached(ProbeEvent::BeforeFinish, 1).await;
            executor.from = None;
            assert_eq!(
                spawn_query(&control).await.unwrap(),
                Err(ControlError::Transport(DeathCause::WriteFailed))
            );
            drop(hold);
            assert!(matches!(
                call.outcome().await,
                RemoteOutcome::Completed {
                    recovered: false,
                    ..
                }
            ));
            assert_eq!(rig.launches(), 1);
        } else {
            executor.from = None;
            assert_eq!(
                spawn_query(&control).await.unwrap(),
                Err(ControlError::Transport(DeathCause::WriteFailed))
            );
            executor.result(&record, ran(true)).await;
            let mut next = rig.executor().await;
            let asked = next.queried().await;
            next.state(
                asked,
                State::Finished {
                    result: result("ledger"),
                },
            )
            .await;
            match call.outcome().await {
                RemoteOutcome::Completed {
                    result,
                    recovered: true,
                    ..
                } => assert_eq!(result.content, "ledger"),
                other => panic!("{other:?}"),
            }
        }
        rig.dropped_now(2).await;
    }
}

fn listed(req: u64, entries: Vec<ListEntry>) -> ExecFrame {
    ExecFrame::Listed(Box::new(Listed {
        req,
        entries,
        complete: true,
        ledger: ListedLedger {
            present: true,
            id_ok: true,
        },
        gate: gate(),
        unreadable: 0,
        orphans: 0,
        oversize: 0,
        scan_errors: 0,
        truncated: false,
    }))
}

fn entry(record: &str, call_id: &str, tool: &str) -> ListEntry {
    ListEntry {
        id: record.to_owned(),
        tool: tool.to_owned(),
        call_id: call_id.to_owned(),
        parent_call_id: None,
        state: StateSummary {
            state: StateKind::Running,
            is_error: None,
        },
    }
}

async fn listing(executor: &mut Executor) -> (u64, String) {
    match executor.recv().await {
        CoreFrame::List { req, run_id, .. } => (req, run_id),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn s12d_s12e_lists_are_matched_by_request_and_over_bounds_are_not_sent() {
    let mut rig = Rig::new();
    let (control, mut executor) = rig.control().await;
    let long = "x".repeat(257);
    for (run_id, calls) in [
        (long.as_str(), vec![]),
        ("run", vec![long.clone()]),
        ("run", vec!["call".to_owned(); 65]),
    ] {
        assert_eq!(
            control.list(run_id, &calls).await,
            Err(ControlError::InvalidRequest)
        );
    }
    let (first, second, ()) = tokio::join!(
        control.list("first", &[]),
        control.list("second", &[]),
        async {
            let requests = [listing(&mut executor).await, listing(&mut executor).await];
            // The first frames after the welcome: nothing over a bound was written.
            for (req, run_id) in requests.iter().rev() {
                let frame = listed(*req, vec![entry(&id(), run_id, "shell")]);
                executor.send(frame).await;
            }
        }
    );
    assert_eq!(first.unwrap().entries[0].call_id, "first");
    assert_eq!(second.unwrap().entries[0].call_id, "second");
}

#[tokio::test]
async fn s12f_the_whole_text_is_taken_only_for_a_call_with_a_parent() {
    let whole = Outcome::Completed {
        result: WireResult {
            whole_text: Some("all of it".to_owned()),
            ..result("ran")
        },
        stopped: true,
    };
    let mut rig = Rig::new();
    let mut nested = rig.dispatch_with(1, Some("parent"));
    let mut executor = rig.executor().await;
    let record = executor.called().await;
    executor.result(&record, whole.clone()).await;
    assert!(matches!(
        nested.outcome().await,
        RemoteOutcome::Completed { .. }
    ));

    let mut plain = rig.dispatch();
    let record = executor.called().await;
    executor.result(&record, whole.clone()).await;
    let mut next = rig.executor().await;
    let asked = next.queried().await;
    let Outcome::Completed { result, .. } = whole else {
        unreachable!();
    };
    next.state(asked, State::Finished { result }).await;
    assert_eq!(
        plain.outcome().await,
        RemoteOutcome::Unknown {
            reason: UnknownReason::InvalidResult,
            observed: None,
            settled: false,
        }
    );
    assert_eq!(
        rig.handoffs.recv().await.unwrap().reason,
        HandoffReason::Unreachable
    );
}

#[tokio::test(start_paused = true)]
async fn s12g_a_late_answer_of_an_old_session_reaches_nobody() {
    let mut rig = Rig::new();
    let (first, mut old) = rig.control().await;
    let unanswered = spawn_query(&first);
    let asked = old.queried().await;
    assert!(unanswered.await.unwrap().is_err());
    let (second, mut new) = rig.control().await;
    let query = spawn_query(&second);
    let again = new.queried().await;
    assert_eq!(again.0, asked.0, "request numbers are per session");
    old.state((again.0, again.1.clone()), State::NotExecuted)
        .await;
    new.state(again, State::Running).await;
    assert_eq!(query.await.unwrap(), Ok(State::Running));
}

#[tokio::test]
async fn s12h_a_dead_session_is_never_handed_out_again() {
    let mut rig = Rig::new();
    let (first, mut old) = rig.control().await;
    let unanswered = spawn_query(&first);
    old.queried().await;
    let drops = Arc::clone(&old.control_drops);
    let (session, epoch) = (first.session.id, first.guard.ticket.epoch);
    let notice = rig.pool.probe().hold(ProbeEvent::DieBeforeNotify);
    drop(old);
    rig.pool
        .probe()
        .reached(ProbeEvent::DieBeforeNotify, 1)
        .await;

    let (second, mut new) = rig.control().await;
    assert!(!unanswered.is_finished());
    drop(notice);
    assert_eq!(
        unanswered.await.unwrap(),
        Err(ControlError::Transport(DeathCause::Eof))
    );
    // A report of the old session that comes late leaves its successor alone.
    rig.pool.session_ended(&env(), epoch, session);
    let third = rig.pool.control(&rig.target(1)).await.unwrap();
    assert!(third.welcome().is_some());
    assert_eq!(rig.launches(), 2);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    let query = spawn_query(&second);
    let asked = new.queried().await;
    new.state(asked, State::Running).await;
    assert_eq!(query.await.unwrap(), Ok(State::Running));
}

#[tokio::test(start_paused = true)]
async fn s12i_a_request_keeps_its_deadline_without_its_caller() {
    let mut rig = Rig::new();
    let (control, mut executor) = rig.control().await;
    // An answered request leaves no deadline behind.
    let query = spawn_query(&control);
    let asked = executor.queried().await;
    executor.state(asked, State::Running).await;
    assert_eq!(query.await.unwrap(), Ok(State::Running));
    tokio::time::sleep(Duration::from_secs(61)).await;
    assert!(control.welcome().is_some());

    let dropped = Instant::now();
    for _ in 0..8 {
        let record = id();
        let mut asked = std::pin::pin!(control.query(&record, None));
        assert!(poll_once(&mut asked).await.is_pending());
    }
    for _ in 0..8 {
        executor.queried().await;
    }
    // Waits for a permit that only the end of the session gives back.
    assert_eq!(
        spawn_query(&control).await.unwrap(),
        Err(ControlError::Transport(DeathCause::RequestTimeout))
    );
    assert_eq!(dropped.elapsed().as_secs(), 60);
}

#[tokio::test]
async fn s12j_a_list_over_its_bounds_ends_the_session() {
    let too_long = "x".repeat(257);
    let tool = "t".repeat(5000);
    let cases: [Vec<ListEntry>; 5] = [
        (0..256).map(|_| entry(&id(), "call", &tool)).collect(),
        vec![entry("not-a-record-id", "call", "shell")],
        vec![entry(&id(), &too_long, "shell")],
        vec![ListEntry {
            parent_call_id: Some(too_long.clone()),
            ..entry(&id(), "call", "shell")
        }],
        (0..257).map(|_| entry(&id(), "call", "shell")).collect(),
    ];
    let mut rig = Rig::new();
    for entries in cases {
        let (control, mut executor) = rig.control().await;
        let (answer, ()) = tokio::join!(control.list("run", &[]), async {
            let (req, _) = listing(&mut executor).await;
            executor.send(listed(req, entries)).await;
        });
        assert_eq!(answer, Err(ControlError::Transport(DeathCause::Violation)));
    }
    // An answer to nothing that was asked.
    let (control, mut executor) = rig.control().await;
    let query = spawn_query(&control);
    let (req, _) = executor.queried().await;
    executor.send(listed(req, Vec::new())).await;
    assert_eq!(
        query.await.unwrap(),
        Err(ControlError::Transport(DeathCause::Violation))
    );
}

#[tokio::test]
async fn s13_admission_refuses_closed_and_older_incarnations() {
    let mut rig = Rig::new();
    let mut call = rig.dispatch_with(2, None);
    let mut executor = rig.executor().await;
    let record = executor.called().await;
    executor.result(&record, ran(true)).await;
    call.outcome().await;
    let mut older = rig.dispatch();
    assert_eq!(
        older.outcome().await,
        RemoteOutcome::NotSent(NotSent::StaleIncarnation)
    );
    let report = rig.pool.close(&env(), Incarnation(2), CloseReason::Closed);
    assert_eq!(report.closed.len(), 1);
    assert!(report.possibly_executed.is_empty());
    for incarnation in [1, 2] {
        let mut closed = rig.dispatch_with(incarnation, None);
        assert_eq!(
            closed.outcome().await,
            RemoteOutcome::NotSent(NotSent::Closed)
        );
    }
    // Closing an older one again does not take the tombstone back.
    rig.pool.close(&env(), Incarnation(1), CloseReason::Closed);
    let mut closed = rig.dispatch_with(2, None);
    assert_eq!(
        closed.outcome().await,
        RemoteOutcome::NotSent(NotSent::Closed)
    );
}

#[tokio::test]
async fn s13_a_close_before_the_write_and_one_after_it_are_told_apart() {
    for written in [false, true] {
        let mut rig = Rig::new();
        let mut call = rig.dispatch();
        let mut launched = rig.launched.recv().await.unwrap();
        if written {
            launched.welcome().await;
            launched.called().await;
        }
        let report = rig.pool.close(&env(), Incarnation(1), CloseReason::Closed);
        assert_eq!(report.possibly_executed.len(), usize::from(written));
        let outcome = call.outcome().await;
        if written {
            assert_eq!(unknown(outcome), UnknownReason::Closed);
        } else {
            assert_eq!(outcome, RemoteOutcome::NotSent(NotSent::Closed));
        }
        rig.dropped_now(1).await;
        assert_eq!(
            rig.pool.probe().count(ProbeEvent::Sent),
            usize::from(written)
        );
    }
}

#[tokio::test]
async fn s13_a_close_between_the_result_and_its_settlement_reports_the_loss_once() {
    let mut rig = Rig::new();
    let mut call = rig.dispatch();
    let mut executor = rig.executor().await;
    let record = executor.called().await;
    let hold = rig.pool.probe().hold(ProbeEvent::BeforeFinish);
    executor.result(&record, ran(true)).await;
    rig.pool.probe().reached(ProbeEvent::BeforeFinish, 1).await;
    let report = rig.pool.close(&env(), Incarnation(1), CloseReason::Closed);
    assert_eq!(report.possibly_executed[0].record_id, record);
    rig.dropped_now(1).await;
    drop(hold);
    assert_eq!(
        call.outcome().await,
        RemoteOutcome::Unknown {
            reason: UnknownReason::Closed,
            observed: None,
            settled: false,
        }
    );
    assert_eq!(rig.dropped().len(), 1);
    assert!(rig.handoffs.try_recv().is_err());
}

#[tokio::test]
async fn s13_an_observer_may_close_from_inside_a_handoff() {
    let mut rig = Rig::new();
    let pool = Arc::downgrade(&rig.pool);
    *rig.reaction.lock().unwrap() = Some(Box::new(move |handoff: &Handoff| {
        if let Some(pool) = pool.upgrade() {
            pool.close(&handoff.key.env, Incarnation(9), CloseReason::Closed);
        }
    }));
    let mut call = rig.dispatch();
    let mut executor = rig.executor().await;
    let record = executor.called().await;
    executor.result(&record, ran(false)).await;
    call.outcome().await;
    let asked = executor.queried().await;
    // The watcher hands off and, from inside that, closes its own slot.
    executor.state(asked, State::StopUnconfirmed).await;
    assert_eq!(
        rig.handoffs.recv().await.unwrap().reason,
        HandoffReason::Unsettleable
    );
    let mut closed = rig.dispatch();
    assert_eq!(
        closed.outcome().await,
        RemoteOutcome::NotSent(NotSent::Closed)
    );
}

#[test]
fn s15_only_live_refusals_say_that_a_call_did_not_start() {
    let holder = id();
    let summary = StateSummary {
        state: StateKind::Running,
        is_error: None,
    };
    let refusals = [
        Outcome::Rejected {
            reason: RejectReason::Tool,
        },
        Outcome::Busy,
        Outcome::Blocked {
            holder: Some(holder.clone()),
            holder_state: Some(summary),
            reason: BlockedReason::Held,
        },
        Outcome::Superseded,
    ];
    for refusal in refusals {
        let (outcome, disposition) = from_result(refusal);
        assert!(
            matches!(outcome, RemoteOutcome::NotStarted(_)),
            "{outcome:?}"
        );
        assert_eq!(disposition, Disposition::Release);
    }
    let (outcome, _) = from_result(Outcome::Blocked {
        holder: Some("../../etc".to_owned()),
        holder_state: None,
        reason: BlockedReason::Held,
    });
    assert!(matches!(
        outcome,
        RemoteOutcome::NotStarted(Refusal::Blocked(BlockedNotice { holder: None, .. }))
    ));

    let not_proven = Disposition::Keep(UnconfirmedCause::NotProven, None);
    for (stopped, expected) in [(true, Disposition::Release), (false, not_proven)] {
        let cancelled = Outcome::Cancelled {
            stopped,
            cause: CancelCause::ExecLimit,
        };
        for answer in [ran(stopped), cancelled] {
            let (outcome, disposition) = from_result(answer);
            assert_eq!(disposition, expected);
            assert!(matches!(
                outcome,
                RemoteOutcome::Completed { settled, recovered: false, .. }
                | RemoteOutcome::Cancelled { settled, recovered: false, .. }
                    if settled == stopped
            ));
        }
    }
}

/// Every state, for a duplicate and for a query after a loss.
#[test]
fn s15_a_state_maps_to_a_result_only_when_the_ledger_holds_one() {
    fn keep(state: &State) -> Disposition {
        Disposition::Keep(UnconfirmedCause::Lost, Some(state.summary()))
    }
    fn handoff(state: &State) -> Disposition {
        Disposition::Handoff(
            HandoffReason::Unsettleable,
            UnconfirmedCause::Lost,
            Some(state.summary()),
        )
    }
    let lost = UnknownReason::Transport(DeathCause::Eof);
    let body = || Some(result("ran"));
    let unknown_of = |state: &State, settled| RemoteOutcome::Unknown {
        reason: lost,
        observed: Some(state.summary()),
        settled,
    };
    let completed = |settled| RemoteOutcome::Completed {
        result: result("ran"),
        settled,
        recovered: true,
    };

    let finished = State::Finished {
        result: result("ran"),
    };
    assert_eq!(
        from_state(finished, lost),
        (completed(true), Disposition::Release)
    );
    assert_eq!(
        from_state(State::Interrupted, lost),
        (
            RemoteOutcome::Cancelled {
                cause: None,
                settled: true,
                recovered: true,
            },
            Disposition::Release
        )
    );
    for state in [State::FinishedUnreadable, State::NotExecuted] {
        let expected = unknown_of(&state, true);
        assert_eq!(from_state(state, lost), (expected, Disposition::Release));
    }
    let stopping = State::Stopping { result: body() };
    let expected = keep(&stopping);
    assert_eq!(from_state(stopping, lost), (completed(false), expected));
    for state in [State::Running, State::Stopping { result: None }] {
        let expected = (unknown_of(&state, false), keep(&state));
        assert_eq!(from_state(state, lost), expected);
    }
    let unsettled = State::ResultUnsettled { result: body() };
    let expected = handoff(&unsettled);
    assert_eq!(from_state(unsettled, lost), (completed(false), expected));
    for state in [
        State::ResultUnsettled { result: None },
        State::StopUnconfirmed,
        State::Unknown {
            reason: Why::Unsynced,
        },
        State::NoRecord,
    ] {
        let expected = (unknown_of(&state, false), handoff(&state));
        assert_eq!(from_state(state, lost), expected);
    }

    for (kind, settled) in [
        (StateKind::Finished, true),
        (StateKind::NotExecuted, true),
        (StateKind::Running, false),
        (StateKind::NoRecord, false),
    ] {
        let summary = StateSummary {
            state: kind,
            is_error: None,
        };
        let (outcome, disposition) = from_result(Outcome::Duplicate { state: summary });
        assert_eq!(
            outcome,
            RemoteOutcome::Unknown {
                reason: UnknownReason::Duplicate,
                observed: Some(summary),
                settled,
            }
        );
        match kind {
            StateKind::Running => assert!(matches!(disposition, Disposition::Keep(..))),
            StateKind::NoRecord => assert!(matches!(disposition, Disposition::Handoff(..))),
            _ => assert_eq!(disposition, Disposition::Release),
        }
    }
}

#[test]
fn s15_results_over_a_bound_are_refused() {
    let at = WireResult {
        content: "x".repeat(MAX_CONTENT),
        images: vec![image(); 4],
        whole_text: Some("y".repeat(MAX_WHOLE_TEXT)),
        ..result("")
    };
    assert!(within_bounds(&at, true));
    assert!(!within_bounds(&at, false));
    let over = [
        WireResult {
            content: "x".repeat(MAX_CONTENT + 1),
            ..result("")
        },
        WireResult {
            images: vec![image(); 5],
            ..result("")
        },
        WireResult {
            whole_text: Some("y".repeat(MAX_WHOLE_TEXT + 1)),
            ..result("")
        },
    ];
    for result in over {
        assert!(!within_bounds(&result, true));
        for state in [
            State::Finished {
                result: result.clone(),
            },
            State::Stopping {
                result: Some(result.clone()),
            },
            State::ResultUnsettled {
                result: Some(result),
            },
        ] {
            assert!(!state_within_bounds(&state, true));
        }
    }
}

fn image() -> WireImage {
    WireImage {
        media_type: "image/png".to_owned(),
        data_b64: String::new(),
    }
}

/// A call whose result arrived without the proof of the stop, on the first launch.
async fn unproven(rig: &mut Rig) -> (Executor, String) {
    let mut call = rig.dispatch();
    let mut executor = rig.executor().await;
    let record = executor.called().await;
    executor.result(&record, ran(false)).await;
    assert!(matches!(
        call.outcome().await,
        RemoteOutcome::Completed { settled: false, .. }
    ));
    (executor, record)
}

#[tokio::test(start_paused = true)]
async fn s11_no_watcher_connects_after_a_connection_failed() {
    let mut rig = Rig::new();
    let (mut executor, record) = unproven(&mut rig).await;
    let asked = executor.queried().await;
    executor.state(asked, State::Running).await;
    rig.provider.fail_launch.store(true, Ordering::SeqCst);
    drop(executor);
    rig.pool
        .probe()
        .reached(ProbeEvent::DieBeforeNotify, 1)
        .await;
    let mut explicit = rig.dispatch();
    assert!(matches!(
        explicit.outcome().await,
        RemoteOutcome::NotSent(NotSent::Connect(_))
    ));
    assert_eq!(rig.launches(), 2);
    let handoff = rig.handoffs.recv().await.unwrap();
    assert_eq!(handoff.reason, HandoffReason::Unreachable);
    assert_eq!(handoff.calls[0].record_id, record);
    assert_eq!(rig.launches(), 2);
}

/// How long after `from` it is, in whole seconds.
fn seconds(from: Instant) -> u64 {
    from.elapsed().as_secs()
}

#[tokio::test(start_paused = true)]
async fn s17a_the_watcher_asks_at_growing_intervals_until_the_horizon() {
    let mut rig = Rig::new();
    let sent = Instant::now();
    let (mut executor, record) = unproven(&mut rig).await;
    let mut asked_at = Vec::new();
    for _ in 0..9 {
        let asked = executor.queried().await;
        asked_at.push(seconds(sent));
        executor.state(asked, State::Running).await;
    }
    assert_eq!(asked_at, [0, 1, 3, 7, 15, 31, 61, 91, 121]);
    // A lost session is replaced once; the horizon stays where it was.
    drop(executor);
    let mut executor = rig.executor().await;
    let handoff = loop {
        tokio::select! {
            biased;
            handoff = rig.handoffs.recv() => break handoff.unwrap(),
            asked = executor.queried() => executor.state(asked, State::Running).await,
        }
    };
    assert_eq!(seconds(sent), CALL_HORIZON.as_secs());
    assert_eq!(handoff.reason, HandoffReason::Expired);
    assert_eq!(handoff.calls[0].record_id, record);
    assert_eq!(rig.launches(), 2);
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert!(executor.pending().await.is_none());
}

#[tokio::test(start_paused = true)]
async fn s17a_the_watcher_stops_with_the_last_call_and_at_shutdown() {
    let mut rig = Rig::new();
    let (mut executor, _) = unproven(&mut rig).await;
    let asked = executor.queried().await;
    executor
        .state(
            asked,
            State::Finished {
                result: result("ran"),
            },
        )
        .await;
    rig.dropped_now(1).await;
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert!(executor.pending().await.is_none());

    let mut call = rig.dispatch();
    let record = executor.called().await;
    executor.result(&record, ran(false)).await;
    call.outcome().await;
    let asked = executor.queried().await;
    executor.state(asked, State::Running).await;
    let report = rig.pool.shutdown();
    assert_eq!(report.possibly_executed[0].record_id, record);
    rig.dropped_now(2).await;
    tokio::time::sleep(Duration::from_secs(120)).await;
    // The session was killed: its input ended with nothing more asked.
    assert!(executor.line().await.is_none());
}

#[tokio::test(start_paused = true)]
async fn s17b_a_call_without_a_result_ends_its_session_at_the_horizon() {
    let mut rig = Rig::new();
    let sent = Instant::now();
    let mut call = rig.dispatch();
    let mut executor = rig.executor().await;
    let record = executor.called().await;
    assert_eq!(unknown(call.outcome().await), UnknownReason::Expired);
    assert_eq!(seconds(sent), CALL_HORIZON.as_secs());
    let handoff = rig.handoffs.recv().await.unwrap();
    assert_eq!(handoff.reason, HandoffReason::Expired);
    assert_eq!(handoff.calls[0].record_id, record);
    assert_eq!(handoff.calls[0].cause, UnconfirmedCause::InFlight);
    // Nothing is asked again, and the session that held the call is gone.
    assert!(executor.line().await.is_none());
    assert_eq!(rig.launches(), 1);

    let mut next = rig.dispatch();
    let mut executor = rig.executor().await;
    let record = executor.called().await;
    executor.result(&record, ran(true)).await;
    assert!(matches!(
        next.outcome().await,
        RemoteOutcome::Completed { .. }
    ));
}

#[tokio::test(start_paused = true)]
async fn s17c_the_horizon_of_a_recovering_call_leaves_the_new_session_alone() {
    let mut rig = Rig::new();
    let sent = Instant::now();
    let mut call = rig.dispatch();
    let mut executor = rig.executor().await;
    executor.called().await;
    tokio::time::sleep(Duration::from_secs(3700)).await;
    drop(executor);
    let mut recovery = rig.executor().await;
    recovery.queried().await;
    assert_eq!(unknown(call.outcome().await), UnknownReason::Expired);
    assert_eq!(seconds(sent), CALL_HORIZON.as_secs());
    assert_eq!(
        rig.handoffs.recv().await.unwrap().reason,
        HandoffReason::Expired
    );
    assert!(recovery.pending().await.is_none());
    let control = rig.pool.control(&rig.target(1)).await.unwrap();
    assert!(control.welcome().is_some());
    assert_eq!(rig.launches(), 2);
}

#[tokio::test(start_paused = true)]
async fn s17d_a_cancel_waiting_to_be_sent_holds_up_neither_the_result_nor_a_close() {
    let mut rig = Rig::new();
    let start = Instant::now();
    let mut first = rig.dispatch();
    let mut executor = rig.executor().await;
    let record = executor.called().await;
    let control = Arc::new(rig.pool.control(&rig.target(1)).await.unwrap());
    let queries: Vec<_> = (0..8).map(|_| spawn_query(&control)).collect();
    for _ in 0..8 {
        executor.queried().await;
    }
    first.cancel();
    tokio::task::yield_now().await;
    assert!(
        executor.pending().await.is_none(),
        "no permit for the cancel"
    );
    executor.result(&record, ran(true)).await;
    assert!(matches!(
        first.outcome().await,
        RemoteOutcome::Completed { .. }
    ));

    let mut second = rig.dispatch();
    executor.called().await;
    second.cancel();
    tokio::task::yield_now().await;
    let report = rig.pool.close(&env(), Incarnation(1), CloseReason::Closed);
    assert_eq!(report.possibly_executed.len(), 1);
    assert_eq!(unknown(second.outcome().await), UnknownReason::Closed);
    for query in queries {
        assert_eq!(query.await.unwrap(), Err(ControlError::Retired));
    }
    assert_eq!(seconds(start), 0);
}

#[tokio::test(start_paused = true)]
async fn s17e_each_call_leaves_at_its_own_horizon_and_nothing_else_does() {
    let mut rig = Rig::new();
    let start = Instant::now();
    let (control, mut executor) = rig.control().await;
    let early = id();
    rig.adopt(&control, &early).await;
    let asked = executor.queried().await;
    executor.state(asked, State::Running).await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    let late = id();
    rig.adopt(&control, &late).await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    let mut sent = rig.dispatch();
    let waiting = rig.dispatch();
    rig.pool.probe().reached(ProbeEvent::PermitWaiting, 1).await;

    // Answered until close to the horizons; the query after that is never answered.
    let first = loop {
        tokio::select! {
            biased;
            handoff = rig.handoffs.recv() => break handoff.unwrap(),
            frame = executor.recv() => match frame {
                CoreFrame::Query { req, id } if seconds(start) < 3685 => {
                    executor.state((req, id), State::Running).await;
                }
                CoreFrame::Query { .. } | CoreFrame::Call { .. } => {}
                other => panic!("{other:?}"),
            },
        }
    };
    assert_eq!(seconds(start), CALL_HORIZON.as_secs());
    assert_eq!(first.reason, HandoffReason::Expired);
    assert_eq!(first.calls.len(), 1);
    assert_eq!(first.calls[0].record_id, early);
    let second = rig.handoffs.recv().await.unwrap();
    assert_eq!(seconds(start), CALL_HORIZON.as_secs() + 10);
    assert_eq!(second.calls[0].record_id, late);
    // The handoffs hold two leases; the control's and the two calls' are where they were.
    assert!(rig.dropped().is_empty());
    assert_eq!(unknown(sent.outcome().await), UnknownReason::Expired);
    assert_eq!(seconds(start), CALL_HORIZON.as_secs() + 20);
    drop(waiting);
}
