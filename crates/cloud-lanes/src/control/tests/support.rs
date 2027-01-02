//! A ledger on a file database and the local provider, with doubles that stop, fail and
//! observe the actor at chosen points.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use cloud::local::{LocalOptions, LocalProvider};
use cloud::{
    Capabilities, CheckpointId, CheckpointRef, CloudError, CloudProvider, CreateSpec, EnvState,
    EnvironmentId, EnvironmentInfo, EnvironmentName, ExecSpec, ExecStream, Op, ProviderKind,
    SpendLimit, UsageQuery, UsageReport,
};
use config::{CloudAtCap, CloudProviderKind};
use rusqlite::Connection;
use storage::cloud_ledger::{
    CloudIncarnationState, DestroyOutcomeTag, EnvUse, EnvUseRead, Epoch, NewCloudStart, NewEnvUse,
    ProviderTag, SavedHold, StartKey, StartKindTag, StartOutcomeTag, StartRecord, UseBasis,
};
use storage::{Storage, StorageConfig, StorageHandle};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use crate::cap::{
    CapLimits, EnvKey, Limit, LimitsUnavailable, ObligationId, OpId, OpRef, ProjectKey, RunKey,
    StartKind, StartState, ThreadKey,
};
use crate::control::actor::{
    CloudControl, ControlDeps, ControlRefusal, ControlSnapshot, Disposal, IdleEvents, NameSource,
    Observation, OpenOutcome, SessionRetire, SyncPoints, WakeStep,
};
use crate::control::clock::{BoxFuture, Clock};
use crate::control::gate::{CallId, GateProbe, GateRead, HeldState};
use crate::control::lease::{LeaseBook, UseLease};
use crate::control::ownership::Ownership;
use crate::control::{Condition, OpResult};
use crate::ledger::{HumanSurface, HumanWaiver};

pub const PROJECT: &str = "/work/project";

pub fn thread(lane: u32) -> String {
    format!("thread-{lane}")
}

pub fn name(lane: u32) -> String {
    format!("env-{lane}")
}

pub fn env(lane: u32) -> EnvKey {
    EnvKey {
        provider: CloudProviderKind::Local,
        name: EnvironmentName::new(name(lane)).unwrap(),
    }
}

pub fn id(lane: u32) -> EnvironmentId {
    EnvironmentId::new(name(lane))
}

/// The obligation of one wake of the first incarnation of a lane.
pub fn wake_of(start: &StartRecord) -> ObligationId {
    ObligationId::Start(OpRef {
        thread: ThreadKey(start.thread_id.clone()),
        incarnation: start.incarnation,
        op: OpId(start.op_id),
        kind: StartKind::Wake,
    })
}

pub fn counted(snapshot: &ControlSnapshot, lane: u32) -> bool {
    snapshot.cap.running.contains_key(&RunKey::Env(env(lane)))
}

pub fn state(snapshot: &ControlSnapshot, lane: u32) -> Ownership {
    snapshot.owned.incarnations[&(ThreadKey(thread(lane)), 1)].state
}

pub fn obligation(snapshot: &ControlSnapshot, start: &StartRecord) -> StartState {
    snapshot.cap.obligations[&wake_of(start)].state.clone()
}

/// How many starts the cap still holds in this state.
pub fn starts_in(snapshot: &ControlSnapshot, state: &StartState) -> usize {
    let obligations = snapshot.cap.obligations.values();
    obligations
        .filter(|obligation| obligation.state == *state)
        .count()
}

/// Nothing waits for a slot or holds one.
pub fn idle(snapshot: &ControlSnapshot) -> bool {
    snapshot.cap.tickets.is_empty() && snapshot.cap.reservations.is_empty()
}

pub const AWAKE: OpResult = OpResult::Effect {
    state: EnvState::Awake,
};
pub const ASLEEP: OpResult = OpResult::Effect {
    state: EnvState::Asleep,
};

pub fn opened(create: Option<OpResult>, wake: WakeStep) -> Result<OpenOutcome, ControlRefusal> {
    Ok(OpenOutcome { create, wake })
}

pub type Opening = JoinHandle<Result<OpenOutcome, ControlRefusal>>;

pub fn opening(control: &CloudControl, lane: u32) -> Opening {
    let control = control.clone();
    tokio::spawn(async move { control.open(thread(lane)).await })
}

pub fn waking(control: &CloudControl, lane: u32) -> JoinHandle<Result<OpResult, ControlRefusal>> {
    let control = control.clone();
    tokio::spawn(async move { control.wake(thread(lane)).await })
}

/// Runs a request up to its first wait, which is after it was sent to the actor. For a
/// request the actor cannot have answered by then.
pub async fn sent<T>(request: Pin<&mut impl Future<Output = T>>) {
    let mut request = Some(request);
    std::future::poll_fn(|context| {
        let request = request.take().unwrap();
        assert!(request.poll(context).is_pending());
        Poll::Ready(())
    })
    .await;
}

struct Blocker {
    /// The decisions that still pass.
    after: usize,
    entered: oneshot::Sender<()>,
    released: mpsc::Receiver<()>,
}

struct Ceilings {
    user: u32,
    at_cap: CloudAtCap,
    unavailable: bool,
    blocker: Option<Blocker>,
}

/// The settings of the cap, which a scenario may change while the actor runs. No ceiling is
/// reached unless it says so. An armed blocker holds one decision of the cap, and with it the
/// actor, until it is released.
#[derive(Clone)]
pub struct Limits(Arc<Mutex<Ceilings>>);

impl Default for Limits {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Ceilings {
            user: u32::MAX,
            at_cap: CloudAtCap::Queue,
            unavailable: false,
            blocker: None,
        })))
    }
}

impl Limits {
    /// Holds the next decision. The first is sent when the actor is held; sending on the
    /// second releases it.
    pub fn block(&self) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
        self.block_after(0)
    }

    pub fn block_after(&self, after: usize) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
        let (entered, held) = oneshot::channel();
        let (release, released) = mpsc::channel();
        self.0.lock().unwrap().blocker = Some(Blocker {
            after,
            entered,
            released,
        });
        (held, release)
    }

    pub fn set_user(&self, max: u32) {
        self.0.lock().unwrap().user = max;
    }

    pub fn set_at_cap(&self, at_cap: CloudAtCap) {
        self.0.lock().unwrap().at_cap = at_cap;
    }

    pub fn set_unavailable(&self, unavailable: bool) {
        self.0.lock().unwrap().unavailable = unavailable;
    }
}

impl CapLimits for Limits {
    fn user(&self) -> Limit {
        let blocker = {
            let mut ceilings = self.0.lock().unwrap();
            match &mut ceilings.blocker {
                Some(blocker) if blocker.after > 0 => {
                    blocker.after -= 1;
                    None
                }
                _ => ceilings.blocker.take(),
            }
        };
        if let Some(blocker) = blocker {
            let _ = blocker.entered.send(());
            let _ = blocker.released.recv();
        }
        let ceilings = self.0.lock().unwrap();
        Limit {
            max: ceilings.user,
            at_cap: ceilings.at_cap,
        }
    }

    fn project(&self, _: &ProjectKey) -> Result<Limit, LimitsUnavailable> {
        let ceilings = self.0.lock().unwrap();
        if ceilings.unavailable {
            return Err(LimitsUnavailable);
        }
        Ok(Limit {
            max: u32::MAX,
            at_cap: ceilings.at_cap,
        })
    }
}

#[derive(Default)]
struct Planned {
    next: VecDeque<String>,
    taken: usize,
}

/// Gives the names a scenario planned, then fresh ones.
#[derive(Clone, Default)]
pub struct Names(Arc<Mutex<Planned>>);

impl Names {
    pub fn push(&self, name: String) {
        self.0.lock().unwrap().next.push_back(name);
    }

    pub fn taken(&self) -> usize {
        self.0.lock().unwrap().taken
    }
}

impl NameSource for Names {
    fn next(&mut self) -> EnvironmentName {
        let mut planned = self.0.lock().unwrap();
        planned.taken += 1;
        let fresh = format!("fresh-{}", planned.taken);
        EnvironmentName::new(planned.next.pop_front().unwrap_or(fresh)).unwrap()
    }

    /// The names of the fixture's install; any other is foreign.
    fn is_ours(&self, name: &EnvironmentName) -> bool {
        let prefixes = ["env-", "fresh-", "orphan-"];
        prefixes
            .iter()
            .any(|prefix| name.as_str().starts_with(prefix))
    }
}

#[derive(Default)]
pub struct Retired(Mutex<Vec<(String, u32)>>);

impl Retired {
    /// Closes the sessions of the first incarnation of the lane behind the actor's back.
    pub fn close_for_test(&self, lane: u32) {
        self.close(&id(lane), 1);
    }

    pub fn calls(&self) -> Vec<(String, u32)> {
        self.0.lock().unwrap().clone()
    }
}

impl SessionRetire for Retired {
    fn close(&self, env: &EnvironmentId, incarnation: u32) {
        let call = (env.as_str().to_owned(), incarnation);
        self.0.lock().unwrap().push(call);
    }

    fn closed(&self, env: &EnvironmentId, incarnation: u32) -> bool {
        let calls = self.0.lock().unwrap();
        calls
            .iter()
            .any(|(closed, through)| closed == env.as_str() && *through >= incarnation)
    }
}

pub const fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

pub const DAY: Duration = secs(24 * 60 * 60);
/// How long after its saved use an environment is destroyed: 7 days, an hour and 10 minutes.
pub const THRESHOLD: Duration = secs(7 * 24 * 60 * 60 + 60 * 60 + 10 * 60);

/// The wall time, in a fixture whose wall clock was not set, of the monotonic time `at`.
pub fn wall(at: Duration) -> i64 {
    EPOCH_NS + i64::try_from(at.as_nanos()).unwrap()
}

/// The wall time `ago` before the fixture started.
pub fn before_start(ago: Duration) -> i64 {
    EPOCH_NS - i64::try_from(ago.as_nanos()).unwrap()
}

/// The conditions about the use record and the idle destroy of the lane.
pub async fn kept(control: &CloudControl, lane: u32) -> Vec<Condition> {
    let conditions = control.snapshot().await.unwrap().conditions;
    conditions
        .into_iter()
        .filter(|condition| match condition {
            Condition::UseRecordUnreadable { thread: of, .. }
            | Condition::UseRecordPending { thread: of, .. }
            | Condition::IdleDestroyUnrecorded { thread: of, .. }
            | Condition::IdleDestroyWithheld { thread: of, .. } => of.0 == thread(lane),
            _ => false,
        })
        .collect()
}

/// As [`quiet`], also when what is due came from outside the actor, such as a note, a drop or
/// the clock: the first request may be taken up by a wait that looked at the others before
/// that happened, the second only by a wait set up afterwards.
pub async fn settled(control: &CloudControl) -> IdleEvents {
    control.snapshot().await.unwrap();
    quiet(control).await
}

/// Returns once every read of a gate that was started is answered and handled.
pub async fn answered(control: &CloudControl) -> IdleEvents {
    settled(control).await;
    control
        .events_when(|events| events.answers == events.probes)
        .await
}

/// The wall clock of a fixture when it starts.
pub const EPOCH_NS: i64 = 1_800_000_000_000_000_000;

/// A clock that moves only when a scenario moves it.
#[derive(Clone)]
pub struct FakeClock(Arc<watch::Sender<(i64, Duration)>>);

impl Default for FakeClock {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new((EPOCH_NS, Duration::ZERO))))
    }
}

impl FakeClock {
    pub fn advance(&self, by: Duration) {
        let nanos = i64::try_from(by.as_nanos()).unwrap();
        self.0.send_modify(|(wall, mono)| {
            *wall += nanos;
            *mono += by;
        });
    }

    /// Moves the monotonic time to `at`, which must not lie behind it.
    pub fn advance_to(&self, at: Duration) {
        let now = self.instant();
        self.advance(at.checked_sub(now).expect("the clock does not go back"));
    }

    /// Moves the wall clock alone, as a correction of it would.
    pub fn set_wall(&self, ns: i64) {
        self.0.send_modify(|(wall, _)| *wall = ns);
    }
}

impl Clock for FakeClock {
    fn now_ns(&self) -> i64 {
        self.0.borrow().0
    }

    fn instant(&self) -> Duration {
        self.0.borrow().1
    }

    fn wait_until(&self, at: Duration) -> BoxFuture<'static, ()> {
        let mut time = self.0.subscribe();
        Box::pin(async move {
            if time.wait_for(|(_, mono)| *mono >= at).await.is_err() {
                std::future::pending::<()>().await;
            }
        })
    }
}

struct GateHold {
    entered: oneshot::Sender<()>,
    answer: oneshot::Receiver<GateRead>,
    dropped: oneshot::Sender<()>,
}

/// A read of a gate that waits for its answer.
pub struct HeldRead {
    pub entered: oneshot::Receiver<()>,
    /// Dropped unused, the read never answers.
    pub answer: oneshot::Sender<GateRead>,
    /// Sent when the read was given up on.
    pub dropped: oneshot::Receiver<()>,
}

#[derive(Default)]
struct Gates {
    answers: BTreeMap<String, GateRead>,
    holds: BTreeMap<String, GateHold>,
    reads: Vec<String>,
}

/// The gates of the environments: free unless a scenario says otherwise.
#[derive(Default)]
pub struct FakeGate(Mutex<Gates>);

impl FakeGate {
    /// What every read of the environment of the lane answers from now on.
    pub fn set(&self, lane: u32, read: GateRead) {
        self.0.lock().unwrap().answers.insert(name(lane), read);
    }

    /// Holds the next read of the environment of the lane.
    pub fn hold(&self, lane: u32) -> HeldRead {
        let (entered, was_entered) = oneshot::channel();
        let (answer, answered) = oneshot::channel();
        let (dropped, was_dropped) = oneshot::channel();
        let hold = GateHold {
            entered,
            answer: answered,
            dropped,
        };
        self.0.lock().unwrap().holds.insert(name(lane), hold);
        HeldRead {
            entered: was_entered,
            answer,
            dropped: was_dropped,
        }
    }

    /// How many reads of the environment of the lane were asked for.
    pub fn reads(&self, lane: u32) -> usize {
        let gates = self.0.lock().unwrap();
        gates.reads.iter().filter(|env| **env == name(lane)).count()
    }
}

impl GateProbe for FakeGate {
    fn read(&self, env: &EnvironmentId, _: u32) -> BoxFuture<'static, GateRead> {
        let mut gates = self.0.lock().unwrap();
        gates.reads.push(env.as_str().to_owned());
        let Some(hold) = gates.holds.remove(env.as_str()) else {
            let read = gates.answers.get(env.as_str()).cloned();
            return Box::pin(std::future::ready(read.unwrap_or(GateRead::Free)));
        };
        Box::pin(async move {
            let mut flag = DropFlag(Some(hold.dropped));
            let _ = hold.entered.send(());
            let Ok(read) = hold.answer.await else {
                return std::future::pending().await;
            };
            flag.0 = None;
            read
        })
    }
}

pub fn held_by(call: &str, state: HeldState) -> GateRead {
    GateRead::Held {
        holder: CallId(call.to_owned()),
        state,
    }
}

pub async fn lease(control: &CloudControl, lane: u32) -> Result<UseLease, ControlRefusal> {
    control.lease(thread(lane), 1).await
}

/// A fixture whose lanes own awake environments, and an actor that has listed them.
pub async fn owning(lanes: &[u32]) -> (Fixture, CloudControl) {
    let fixture = Fixture::new();
    for lane in lanes {
        fixture.own(*lane).await;
    }
    let control = fixture.open().await;
    (fixture, control)
}

/// The conditions about the gate and the auto sleep of the lane.
pub async fn about(control: &CloudControl, lane: u32) -> Vec<Condition> {
    let conditions = control.snapshot().await.unwrap().conditions;
    conditions
        .into_iter()
        .filter(|condition| match condition {
            Condition::GateHeld { thread: of, .. }
            | Condition::ExecutionRecordAnomaly { thread: of, .. }
            | Condition::GateReadRetrying { thread: of, .. }
            | Condition::AutoSleepOff { thread: of, .. } => of.0 == thread(lane),
            _ => false,
        })
        .collect()
}

/// Returns once everything that was due before this call is handled: the actor takes up a
/// request only when no answer, timer or note waits.
pub async fn quiet(control: &CloudControl) -> IdleEvents {
    control.snapshot().await.unwrap();
    control.events()
}

/// Where a held call stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum At {
    /// Before the provider is called.
    BeforeInner,
    /// After the provider answered and before the caller learns the answer.
    AfterInner,
}

struct Hold {
    at: At,
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
    dropped: oneshot::Sender<()>,
}

pub struct Held {
    pub entered: oneshot::Receiver<()>,
    pub release: oneshot::Sender<()>,
    /// Confirms the provider call's drop guard ran; release-channel closure alone does not.
    pub dropped: oneshot::Receiver<()>,
}

struct DropFlag(Option<oneshot::Sender<()>>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        if let Some(dropped) = self.0.take() {
            let _ = dropped.send(());
        }
    }
}

/// Whether an injected failure keeps a call from the provider or only hides its answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    Before,
    After,
}

/// The local provider, counting every control call, failing those told to before they reach
/// it and holding one at a chosen point.
pub struct FaultProvider {
    inner: Arc<LocalProvider>,
    calls: Mutex<Vec<Op>>,
    failing: Mutex<Vec<Op>>,
    injected: Mutex<Vec<(Op, When, CloudError)>>,
    holds: Mutex<BTreeMap<&'static str, Hold>>,
    asleep_creates: AtomicBool,
    shown: Mutex<BTreeMap<String, EnvState>>,
    ghosts: Mutex<Vec<EnvironmentInfo>>,
}

impl FaultProvider {
    /// Fails the next call of `op` with `error`.
    pub fn inject(&self, op: Op, when: When, error: CloudError) {
        self.injected.lock().unwrap().push((op, when, error));
    }

    /// Makes every create leave its environment asleep.
    pub fn create_asleep(&self) {
        self.asleep_creates.store(true, Ordering::SeqCst);
    }

    /// Makes every list show the environment of the lane in `state`, or as it is again.
    pub fn list_as(&self, lane: u32, state: Option<EnvState>) {
        let mut shown = self.shown.lock().unwrap();
        match state {
            Some(state) => shown.insert(name(lane), state),
            None => shown.remove(&name(lane)),
        };
    }

    /// Adds the environment of the lane to the next list alone, as an old listing of one that
    /// is gone would.
    pub fn ghost_next_list(&self, lane: u32, state: EnvState) {
        self.ghosts.lock().unwrap().push(EnvironmentInfo {
            id: id(lane),
            state,
            machine: cloud::MachineCheck::Verified,
        });
    }

    pub fn count(&self, op: Op) -> usize {
        let calls = self.calls.lock().unwrap();
        calls.iter().filter(|call| **call == op).count()
    }

    pub fn calls(&self) -> Vec<Op> {
        self.calls.lock().unwrap().clone()
    }

    pub fn fail(&self, op: Op) {
        self.failing.lock().unwrap().push(op);
    }

    pub fn heal(&self, op: Op) {
        self.failing.lock().unwrap().retain(|other| *other != op);
    }

    /// Holds the next call of `op`.
    pub fn hold(&self, op: Op, at: At) -> Held {
        let (entered, was_entered) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let (dropped, was_dropped) = oneshot::channel();
        let hold = Hold {
            at,
            entered,
            release: released,
            dropped,
        };
        self.holds.lock().unwrap().insert(op.as_str(), hold);
        Held {
            entered: was_entered,
            release,
            dropped: was_dropped,
        }
    }

    async fn run<T>(
        &self,
        op: Op,
        inner: impl Future<Output = Result<T, CloudError>>,
    ) -> Result<T, CloudError> {
        self.calls.lock().unwrap().push(op);
        if self.failing.lock().unwrap().contains(&op) {
            return Err(CloudError::Unreachable { op });
        }
        let injected = {
            let mut injected = self.injected.lock().unwrap();
            let found = injected.iter().position(|(other, ..)| *other == op);
            found.map(|found| injected.remove(found))
        };
        let inner = async {
            match injected {
                Some((_, When::Before, error)) => Err(error),
                Some((_, When::After, error)) => inner.await.and(Err(error)),
                None => inner.await,
            }
        };
        let hold = self.holds.lock().unwrap().remove(op.as_str());
        let Some(hold) = hold else {
            return inner.await;
        };
        let mut flag = DropFlag(Some(hold.dropped));
        let answer = if hold.at == At::BeforeInner {
            let _ = hold.entered.send(());
            let _ = hold.release.await;
            inner.await
        } else {
            let answer = inner.await;
            let _ = hold.entered.send(());
            let _ = hold.release.await;
            answer
        };
        flag.0 = None;
        answer
    }
}

#[async_trait]
impl CloudProvider for FaultProvider {
    fn kind(&self) -> ProviderKind {
        self.inner.kind()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    async fn create(&self, spec: &CreateSpec) -> Result<EnvironmentInfo, CloudError> {
        let create = async {
            let mut info = self.inner.create(spec).await?;
            if self.asleep_creates.load(Ordering::SeqCst) {
                self.inner.sleep(&info.id).await?;
                info.state = EnvState::Asleep;
            }
            Ok(info)
        };
        self.run(Op::Create, create).await
    }

    async fn fork(
        &self,
        from: &CheckpointRef,
        spec: &CreateSpec,
    ) -> Result<EnvironmentInfo, CloudError> {
        self.run(Op::Fork, self.inner.fork(from, spec)).await
    }

    async fn checkpoint(
        &self,
        env: &EnvironmentId,
        comment: Option<&str>,
    ) -> Result<CheckpointId, CloudError> {
        self.run(Op::Checkpoint, self.inner.checkpoint(env, comment))
            .await
    }

    async fn sleep(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        self.run(Op::Sleep, self.inner.sleep(env)).await
    }

    async fn wake(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        self.run(Op::Wake, self.inner.wake(env)).await
    }

    async fn destroy(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        self.run(Op::Destroy, self.inner.destroy(env)).await
    }

    async fn list(&self) -> Result<Vec<EnvironmentInfo>, CloudError> {
        let list = async {
            let mut listed = self.inner.list().await?;
            let shown = self.shown.lock().unwrap();
            for info in &mut listed {
                if let Some(state) = shown.get(info.id.as_str()) {
                    info.state = *state;
                }
            }
            drop(shown);
            listed.append(&mut self.ghosts.lock().unwrap());
            Ok(listed)
        };
        self.run(Op::List, list).await
    }

    async fn usage(&self, query: &UsageQuery) -> Result<UsageReport, CloudError> {
        self.inner.usage(query).await
    }

    async fn spend_limit(&self, env: &EnvironmentId) -> Result<SpendLimit, CloudError> {
        self.inner.spend_limit(env).await
    }

    async fn exec(&self, env: &EnvironmentId, spec: &ExecSpec) -> Result<ExecStream, CloudError> {
        self.inner.exec(env, spec).await
    }
}

/// A trigger another connection adds, which fails every insert into one table until dropped.
pub struct FailingInserts {
    conn: Connection,
    table: &'static str,
}

impl Drop for FailingInserts {
    fn drop(&mut self) {
        let trigger = format!("DROP TRIGGER injected_{}", self.table);
        self.conn.execute_batch(&trigger).unwrap();
    }
}

pub struct Fixture {
    dir: tempfile::TempDir,
    storage: Option<Storage>,
    pub store: StorageHandle,
    /// Reached directly to change an environment behind the actor's back.
    pub local: Arc<LocalProvider>,
    pub provider: Arc<FaultProvider>,
    pub retired: Arc<Retired>,
    pub limits: Limits,
    pub names: Names,
    pub clock: FakeClock,
    /// The book of the process the actors are spawned in.
    pub leases: Arc<LeaseBook>,
    pub gate: Arc<FakeGate>,
    pub sync: SyncPoints,
    /// The epoch the fixture writes its records under.
    epoch: Epoch,
}

impl Fixture {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(StorageConfig {
            db_path: dir.path().join("cloud.db"),
            ..Default::default()
        })
        .unwrap();
        let store = storage.handle();
        let local = Arc::new(LocalProvider::new(
            dir.path().join("local"),
            LocalOptions::default(),
        ));
        let provider = Arc::new(FaultProvider {
            inner: Arc::clone(&local),
            calls: Mutex::default(),
            failing: Mutex::default(),
            injected: Mutex::default(),
            holds: Mutex::default(),
            asleep_creates: AtomicBool::new(false),
            shown: Mutex::default(),
            ghosts: Mutex::default(),
        });
        let epoch = store.begin_cloud_restore(1).unwrap().unwrap().mark.epoch;
        let clock = FakeClock::default();
        let leases = Arc::new(LeaseBook::new(Arc::new(clock.clone())));
        Self {
            dir,
            storage: Some(storage),
            store,
            local,
            provider,
            retired: Arc::default(),
            limits: Limits::default(),
            names: Names::default(),
            clock,
            leases,
            gate: Arc::default(),
            sync: SyncPoints::default(),
            epoch,
        }
    }

    /// The epoch of the fixture's own restore; an actor spawned later supersedes it.
    pub fn epoch(&self) -> Epoch {
        self.epoch
    }

    pub fn db_path(&self) -> PathBuf {
        self.dir.path().join("cloud.db")
    }

    pub fn close_storage(&mut self) {
        self.storage.take().unwrap().close();
    }

    /// The actors spawned from now on are those of a new process: no session was closed in
    /// it and its book is empty.
    pub fn new_process(&mut self) {
        self.retired = Arc::default();
        self.leases = Arc::new(LeaseBook::new(Arc::new(self.clock.clone())));
    }

    pub fn bind(&self, lane: u32, provider: ProviderTag) {
        self.store
            .bind_cloud_for_test(
                thread(lane),
                format!("lane-{lane}"),
                provider,
                PROJECT.into(),
                1,
            )
            .unwrap();
    }

    pub fn incarnate(&self, lane: u32) {
        self.store
            .record_first_cloud_incarnation(thread(lane), name(lane), self.epoch, 2)
            .unwrap()
            .unwrap();
    }

    /// Records a start of the first incarnation, and its outcome if it has one.
    pub fn start(
        &self,
        lane: u32,
        kind: StartKindTag,
        outcome: Option<StartOutcomeTag>,
    ) -> StartRecord {
        self.start_at(lane, 1, kind, outcome)
    }

    /// As [`start`](Self::start), of the incarnation, which must be the last one.
    pub fn start_at(
        &self,
        lane: u32,
        incarnation: u32,
        kind: StartKindTag,
        outcome: Option<StartOutcomeTag>,
    ) -> StartRecord {
        let start = self
            .store
            .record_cloud_start(NewCloudStart {
                thread_id: thread(lane),
                incarnation,
                kind,
                epoch: self.epoch,
                at_ns: 3,
            })
            .unwrap()
            .unwrap();
        if let Some(outcome) = outcome {
            let key = StartKey {
                thread_id: start.thread_id.clone(),
                incarnation: start.incarnation,
                op_id: start.op_id,
            };
            self.store
                .record_cloud_start_outcome(key, outcome, 4)
                .unwrap()
                .unwrap();
        }
        start
    }

    pub async fn create_environment(&self, lane: u32) {
        let spec = CreateSpec {
            name: EnvironmentName::new(name(lane)).unwrap(),
        };
        self.local.create(&spec).await.unwrap();
    }

    /// A lane that owns an awake environment.
    pub async fn own(&self, lane: u32) {
        self.bind(lane, ProviderTag::Local);
        self.incarnate(lane);
        self.start(lane, StartKindTag::Create, Some(StartOutcomeTag::Effect));
        self.create_environment(lane).await;
    }

    pub async fn environment_state(&self, lane: u32) -> Option<EnvState> {
        let listed = self.local.list().await.unwrap();
        listed
            .into_iter()
            .find(|info| info.id == id(lane))
            .map(|info| info.state)
    }

    /// A lane that owns an environment that is asleep.
    pub async fn own_asleep(&self, lane: u32) {
        self.own(lane).await;
        self.local.sleep(&id(lane)).await.unwrap();
    }

    pub fn spawn(&self, mailbox: usize) -> CloudControl {
        self.spawn_with(self.provider.clone(), mailbox)
    }

    pub fn spawn_with(&self, provider: Arc<dyn CloudProvider>, mailbox: usize) -> CloudControl {
        CloudControl::spawn(self.deps(provider, mailbox))
    }

    pub fn deps(&self, provider: Arc<dyn CloudProvider>, mailbox: usize) -> ControlDeps {
        ControlDeps {
            store: self.store.clone(),
            provider,
            limits: Box::new(self.limits.clone()),
            retire: self.retired.clone(),
            names: Box::new(self.names.clone()),
            mailbox,
            leases: self.leases.clone(),
            gate: self.gate.clone(),
            sync: self.sync.clone(),
        }
    }

    /// An actor whose first list is applied.
    pub async fn open(&self) -> CloudControl {
        let control = self.spawn(8);
        control.reconcile().await.unwrap();
        control
    }

    pub fn sql(&self) -> Connection {
        let conn = Connection::open(self.db_path()).unwrap();
        // A safety bound for SQLite's lock wait while the writer commits.
        conn.busy_timeout(std::time::Duration::from_secs(60))
            .unwrap();
        conn
    }

    pub fn rows(&self, from: &str) -> u64 {
        self.sql()
            .query_row(&format!("SELECT COUNT(*) FROM {from}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    pub fn fail_inserts(&self, table: &'static str) -> FailingInserts {
        self.fail_inserts_where(table, "1")
    }

    /// Fails every update of `table` until dropped.
    pub fn fail_updates(&self, table: &'static str) -> FailingInserts {
        let conn = self.sql();
        conn.execute_batch(&format!(
            "CREATE TRIGGER injected_{table} BEFORE UPDATE ON {table} \
             BEGIN SELECT RAISE(ABORT,'injected'); END"
        ))
        .unwrap();
        FailingInserts { conn, table }
    }

    /// Writes the use record of the first incarnation of a lane, before any actor restored.
    pub fn save_use(&self, lane: u32, last_used_at_ns: i64, hold: Option<SavedHold>) {
        self.store
            .record_cloud_env_use(NewEnvUse {
                thread_id: thread(lane),
                incarnation: 1,
                last_used_at_ns,
                basis: UseBasis::Use,
                hold,
                epoch: self.epoch,
            })
            .unwrap()
            .unwrap();
    }

    /// A use record of 8 days ago: its environment is to be destroyed.
    pub fn expired(&self, lane: u32) {
        self.save_use(lane, before_start(8 * DAY), None);
    }

    /// The readable use record of the lane.
    pub fn saved(&self, lane: u32) -> Option<EnvUse> {
        let records = self.store.cloud_env_uses().unwrap();
        records.into_iter().find_map(|read| match read {
            EnvUseRead::Readable(record) if record.thread_id == thread(lane) => Some(record),
            _ => None,
        })
    }

    /// How many destroys are recorded for the lane.
    pub fn destroys_of(&self, lane: u32) -> u64 {
        self.rows(&format!(
            "cloud_destroy_ops WHERE thread_id='{}'",
            thread(lane)
        ))
    }

    pub fn fail_inserts_where(&self, table: &'static str, when: &str) -> FailingInserts {
        let conn = self.sql();
        conn.execute_batch(&format!(
            "CREATE TRIGGER injected_{table} BEFORE INSERT ON {table} WHEN {when} \
             BEGIN SELECT RAISE(ABORT,'injected'); END"
        ))
        .unwrap();
        FailingInserts { conn, table }
    }

    /// How the cap holds the only start of this kind the lane has; `None` once resolved.
    pub fn start_state(
        &self,
        snapshot: &ControlSnapshot,
        lane: u32,
        kind: StartKind,
    ) -> Option<StartState> {
        let name = match kind {
            StartKind::Create => "create",
            StartKind::Fork => "fork",
            StartKind::Wake => "wake",
        };
        let id = ObligationId::Start(OpRef {
            thread: ThreadKey(thread(lane)),
            incarnation: 1,
            op: OpId(self.start_op(lane, name)),
            kind,
        });
        let found = snapshot.cap.obligations.get(&id);
        found.map(|obligation| obligation.state.clone())
    }

    /// The operation ID of the only start of this kind the lane has.
    pub fn start_op(&self, lane: u32, kind: &str) -> u64 {
        self.sql()
            .query_row(
                "SELECT op_id FROM cloud_start_ops WHERE thread_id=?1 AND kind=?2",
                [thread(lane), kind.to_owned()],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// The recorded outcomes of the starts of this kind the lane has.
    pub fn outcomes(&self, lane: u32, kind: &str) -> Vec<String> {
        self.sql()
            .prepare(
                "SELECT outcome FROM cloud_start_outcomes JOIN cloud_start_ops USING (op_id) \
                 WHERE thread_id=?1 AND kind=?2 ORDER BY outcome",
            )
            .unwrap()
            .query_map([thread(lane), kind.to_owned()], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// Runs `sql` with the triggers of `table` and the CHECK constraints off, to write a row
    /// no build can write.
    pub fn plant(&self, table: &str, sql: &str) {
        let conn = self.sql();
        let triggers: BTreeSet<(String, String)> = conn
            .prepare("SELECT name, sql FROM sqlite_master WHERE type='trigger' AND tbl_name=?1")
            .unwrap()
            .query_map([table], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for (trigger, _) in &triggers {
            conn.execute_batch(&format!("DROP TRIGGER {trigger}"))
                .unwrap();
        }
        conn.execute_batch(&format!("PRAGMA ignore_check_constraints=ON; {sql};"))
            .unwrap();
        for (_, definition) in &triggers {
            conn.execute_batch(definition).unwrap();
        }
    }

    /// The operation ID of the only destroy recorded for the lane.
    pub fn destroy_op(&self, lane: u32) -> u64 {
        self.sql()
            .query_row(
                "SELECT op_id FROM cloud_destroy_ops WHERE thread_id=?1",
                [thread(lane)],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// The recorded outcomes of the destroys of the lane.
    pub fn destroy_outcomes(&self, lane: u32) -> Vec<String> {
        self.sql()
            .prepare(
                "SELECT outcome FROM cloud_destroy_outcomes JOIN cloud_destroy_ops USING (op_id) \
                 WHERE thread_id=?1 ORDER BY outcome",
            )
            .unwrap()
            .query_map([thread(lane)], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// What the ledger alone says about the first incarnation of the lane.
    pub fn ledger_state(&self, lane: u32) -> CloudIncarnationState {
        self.store.cloud_incarnation_state(thread(lane), 1).unwrap()
    }

    /// Removes every row of `table`, as a lost tail of the database would.
    pub fn lose(&self, table: &str) {
        self.plant(table, &format!("DELETE FROM {table}"));
    }

    /// The close of the lane requests the destroy of its environment.
    pub fn close_lane(&self, lane: u32) {
        self.sql()
            .execute(
                "UPDATE cloud_environments SET destroy_requested_at_ns=5, \
                 destroy_reason='lane_closed', destroy_close_id='close' WHERE thread_id=?1",
                [thread(lane)],
            )
            .unwrap();
    }
}

pub fn human() -> HumanWaiver {
    HumanWaiver::new(HumanSurface::Cli, "client".into()).unwrap()
}

/// What the list of one more reconcile shows.
pub async fn observe(control: &CloudControl) -> Observation {
    control.reconcile().await.unwrap();
    current(control).await
}

/// What the last applied list shows.
pub async fn current(control: &CloudControl) -> Observation {
    control.snapshot().await.unwrap().observation.unwrap()
}

/// What a person picks, as the observation shows it.
pub fn picked(observation: &Observation, env: EnvKey) -> Disposal {
    Disposal {
        observation: observation.id,
        class: observation.environments[&env].class.clone(),
        env,
    }
}

pub async fn dispose(
    control: &CloudControl,
    disposal: Disposal,
) -> Result<DestroyOutcomeTag, ControlRefusal> {
    let outcome = control.dispose(human(), disposal).await;
    outcome.map(|outcome| outcome.result)
}
