//! A ledger on a file database and the local provider, with doubles that stop, fail and
//! observe the actor at chosen points.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};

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
    Epoch, NewCloudStart, ProviderTag, StartKey, StartKindTag, StartOutcomeTag, StartRecord,
};
use storage::{Storage, StorageConfig, StorageHandle};
use tokio::sync::oneshot;

use crate::cap::{
    CapLimits, EnvKey, Limit, LimitsUnavailable, ObligationId, OpId, OpRef, ProjectKey, RunKey,
    StartKind, StartState, ThreadKey,
};
use crate::control::actor::{CloudControl, ControlDeps, ControlSnapshot, SessionRetire};
use crate::control::ownership::Ownership;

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

struct Blocker {
    entered: oneshot::Sender<()>,
    released: mpsc::Receiver<()>,
}

/// Ceilings no scenario reaches. An armed blocker holds the next decision of the cap, and with
/// it the actor, until it is released.
#[derive(Clone, Default)]
pub struct Limits(Arc<Mutex<Option<Blocker>>>);

impl Limits {
    /// The first is sent when the actor is held; sending on the second releases it.
    pub fn block(&self) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
        let (entered, held) = oneshot::channel();
        let (release, released) = mpsc::channel();
        *self.0.lock().unwrap() = Some(Blocker { entered, released });
        (held, release)
    }

    fn roomy() -> Limit {
        Limit {
            max: u32::MAX,
            at_cap: CloudAtCap::Queue,
        }
    }
}

impl CapLimits for Limits {
    fn user(&self) -> Limit {
        let blocker = self.0.lock().unwrap().take();
        if let Some(blocker) = blocker {
            let _ = blocker.entered.send(());
            let _ = blocker.released.recv();
        }
        Self::roomy()
    }

    fn project(&self, _: &ProjectKey) -> Result<Limit, LimitsUnavailable> {
        Ok(Self::roomy())
    }
}

#[derive(Default)]
pub struct Retired(Mutex<Vec<(String, u32)>>);

impl Retired {
    pub fn calls(&self) -> Vec<(String, u32)> {
        self.0.lock().unwrap().clone()
    }
}

impl SessionRetire for Retired {
    fn close(&self, env: &EnvironmentId, incarnation: u32) {
        let call = (env.as_str().to_owned(), incarnation);
        self.0.lock().unwrap().push(call);
    }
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
    dropped: Arc<AtomicBool>,
}

pub struct Held {
    pub entered: oneshot::Receiver<()>,
    pub release: oneshot::Sender<()>,
    /// Set when the held call was dropped instead of answered.
    pub dropped: Arc<AtomicBool>,
}

struct DropFlag(Option<Arc<AtomicBool>>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        if let Some(dropped) = &self.0 {
            dropped.store(true, Ordering::SeqCst);
        }
    }
}

/// The local provider, counting every control call, failing those told to before they reach
/// it and holding one at a chosen point.
pub struct FaultProvider {
    inner: Arc<LocalProvider>,
    calls: Mutex<Vec<Op>>,
    failing: Mutex<Vec<Op>>,
    holds: Mutex<BTreeMap<&'static str, Hold>>,
}

impl FaultProvider {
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
        let dropped = Arc::new(AtomicBool::new(false));
        let hold = Hold {
            at,
            entered,
            release: released,
            dropped: Arc::clone(&dropped),
        };
        self.holds.lock().unwrap().insert(op.as_str(), hold);
        Held {
            entered: was_entered,
            release,
            dropped,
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
        self.run(Op::Create, self.inner.create(spec)).await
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
        self.run(Op::List, self.inner.list()).await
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
            holds: Mutex::default(),
        });
        let epoch = store.begin_cloud_restore(1).unwrap().unwrap().mark.epoch;
        Self {
            dir,
            storage: Some(storage),
            store,
            local,
            provider,
            retired: Arc::default(),
            limits: Limits::default(),
            epoch,
        }
    }

    fn db_path(&self) -> PathBuf {
        self.dir.path().join("cloud.db")
    }

    pub fn close_storage(&mut self) {
        self.storage.take().unwrap().close();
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

    /// Records a start, and its outcome if it has one.
    pub fn start(
        &self,
        lane: u32,
        kind: StartKindTag,
        outcome: Option<StartOutcomeTag>,
    ) -> StartRecord {
        let start = self
            .store
            .record_cloud_start(NewCloudStart {
                thread_id: thread(lane),
                incarnation: 1,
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

    pub fn spawn(&self, mailbox: usize) -> CloudControl {
        CloudControl::spawn(ControlDeps {
            store: self.store.clone(),
            provider: self.provider.clone(),
            limits: Box::new(self.limits.clone()),
            retire: self.retired.clone(),
            mailbox,
        })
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
        let conn = self.sql();
        conn.execute_batch(&format!(
            "CREATE TRIGGER injected_{table} BEFORE INSERT ON {table} \
             BEGIN SELECT RAISE(ABORT,'injected'); END"
        ))
        .unwrap();
        FailingInserts { conn, table }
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
