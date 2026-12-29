//! Every create and wake reaches the provider under the start record committed for that very
//! call (S29 and S30).
//!
//! The probe takes the operation ID from the task local of the call, inside its task, and
//! reads that row from another connection. Counting rows would not do: a surplus row would
//! hide a missing record.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cloud::{
    Capabilities, CheckpointId, CheckpointRef, CloudError, CloudProvider, CreateSpec,
    EnvironmentId, EnvironmentInfo, EnvironmentName, ExecSpec, ExecStream, Op, ProviderKind,
    SpendLimit, UsageQuery, UsageReport,
};
use rusqlite::{Connection, OptionalExtension as _};
use storage::cloud_ledger::{ProviderTag, StartKindTag};

use super::support::*;
use crate::control::actor::START_OP;

fn start_ops(db: &PathBuf) -> BTreeSet<i64> {
    Connection::open(db)
        .unwrap()
        .prepare("SELECT op_id FROM cloud_start_ops")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

struct Probe {
    inner: Arc<FaultProvider>,
    db: PathBuf,
    /// The starts recorded before the probe existed; no call of it may be made under one.
    baseline: BTreeSet<i64>,
    used: Mutex<BTreeSet<i64>>,
    checks: AtomicUsize,
    violations: Mutex<Vec<&'static str>>,
}

impl Probe {
    fn new(fixture: &Fixture) -> Arc<Self> {
        let db = fixture.db_path();
        Arc::new(Self {
            inner: fixture.provider.clone(),
            baseline: start_ops(&db),
            db,
            used: Mutex::default(),
            checks: AtomicUsize::new(0),
            violations: Mutex::default(),
        })
    }

    fn violations(&self) -> Vec<&'static str> {
        self.violations.lock().unwrap().clone()
    }

    fn violated(&self, what: &'static str) {
        self.violations.lock().unwrap().push(what);
    }

    async fn check(&self, kind: &'static str, env: &str) {
        self.checks.fetch_add(1, Ordering::SeqCst);
        let Ok(op) = START_OP.try_with(|op| i64::try_from(*op).unwrap()) else {
            return self.violated("no start");
        };
        if self.baseline.contains(&op) {
            return self.violated("a start of before");
        }
        if !self.used.lock().unwrap().insert(op) {
            return self.violated("a used start");
        }
        let db = self.db.clone();
        let row: Option<(String, String)> = tokio::task::spawn_blocking(move || {
            Connection::open(db)
                .unwrap()
                .query_row(
                    "SELECT kind, env_name FROM cloud_start_ops WHERE op_id=?1",
                    [op],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .unwrap()
        })
        .await
        .unwrap();
        if row != Some((kind.to_owned(), env.to_owned())) {
            self.violated("no committed row of this call");
        }
    }
}

#[async_trait]
impl CloudProvider for Probe {
    fn kind(&self) -> ProviderKind {
        self.inner.kind()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    async fn create(&self, spec: &CreateSpec) -> Result<EnvironmentInfo, CloudError> {
        self.check("create", spec.name.as_str()).await;
        self.inner.create(spec).await
    }

    async fn wake(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        self.check("wake", env.as_str()).await;
        self.inner.wake(env).await
    }

    async fn fork(
        &self,
        from: &CheckpointRef,
        spec: &CreateSpec,
    ) -> Result<EnvironmentInfo, CloudError> {
        self.inner.fork(from, spec).await
    }

    async fn checkpoint(
        &self,
        env: &EnvironmentId,
        comment: Option<&str>,
    ) -> Result<CheckpointId, CloudError> {
        self.inner.checkpoint(env, comment).await
    }

    async fn sleep(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        self.inner.sleep(env).await
    }

    async fn destroy(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        self.inner.destroy(env).await
    }

    async fn list(&self) -> Result<Vec<EnvironmentInfo>, CloudError> {
        self.inner.list().await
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

// S29, R7
// Given: lanes that are opened and woken, some calls failing before they reach the provider
// When: every create and wake passes the probe
// Then: each is made under its own committed start record
#[tokio::test(flavor = "multi_thread")]
async fn each_start_call_has_its_own_new_record() {
    let fixture = Fixture::new();
    fixture.bind(1, ProviderTag::Local);
    fixture.bind(2, ProviderTag::Local);
    fixture.names.push(name(1));
    fixture.names.push(name(2));
    fixture.provider.create_asleep();
    let probe = Probe::new(&fixture);
    let control = fixture.spawn_with(probe.clone(), 8);
    control.reconcile().await.unwrap();

    control.open(thread(1)).await.unwrap();
    control.wake(thread(1)).await.unwrap();
    control.open(thread(1)).await.unwrap();
    fixture.provider.inject(
        Op::Wake,
        When::Before,
        CloudError::Unreachable { op: Op::Wake },
    );
    control.wake(thread(1)).await.unwrap();
    fixture.provider.inject(
        Op::Create,
        When::Before,
        CloudError::Unreachable { op: Op::Create },
    );
    control.open(thread(2)).await.unwrap();
    control.open(thread(2)).await.unwrap();

    assert_eq!(probe.violations(), Vec::<&str>::new());
    let entries = fixture.provider.count(Op::Create) + fixture.provider.count(Op::Wake);
    assert_eq!(probe.checks.load(Ordering::SeqCst), entries);
    assert_eq!(entries, 8);
}

// S30, R7
// Given: a start of the same name and kind that was recorded and never sent
// When: calls are made under it, under no start and under a start that was used already
// Then: each of the three is a violation
#[tokio::test(flavor = "multi_thread")]
async fn a_surplus_row_does_not_hide_a_missing_record() {
    let fixture = Fixture::new();
    fixture.bind(1, ProviderTag::Local);
    fixture.incarnate(1);
    let surplus = fixture.start(1, StartKindTag::Create, None);
    let probe = Probe::new(&fixture);
    let spec = CreateSpec {
        name: EnvironmentName::new(name(1)).unwrap(),
    };

    let _ = START_OP.scope(surplus.op_id, probe.create(&spec)).await;
    let _ = probe.create(&spec).await;
    let new = fixture.start(1, StartKindTag::Create, None);
    let _ = START_OP.scope(new.op_id, probe.create(&spec)).await;
    let _ = START_OP.scope(new.op_id, probe.create(&spec)).await;

    assert_eq!(
        probe.violations(),
        ["a start of before", "no start", "a used start"]
    );
}
