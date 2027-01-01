//! Every create, wake and destroy reaches the provider under the record committed for that
//! very call (S29 and S30, T31 and T32).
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
use config::CloudProviderKind;
use rusqlite::{Connection, OptionalExtension as _};
use storage::cloud_ledger::{
    DestroyOrigin, DestroyOutcomeTag, DestroyTarget, NewCloudDestroy, ProviderTag, StartKindTag,
    WaiverProvenance, WaiverSurface,
};

use super::support::*;
use crate::cap::EnvKey;
use crate::control::actor::{DESTROY_OP, START_OP, SessionRetire as _};

fn ops(db: &PathBuf, table: &str) -> BTreeSet<i64> {
    Connection::open(db)
        .unwrap()
        .prepare(&format!("SELECT op_id FROM {table}"))
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

pub(super) struct Probe {
    inner: Arc<FaultProvider>,
    db: PathBuf,
    /// The starts recorded before the probe existed; no call of it may be made under one.
    baseline: BTreeSet<i64>,
    used: Mutex<BTreeSet<i64>>,
    checks: AtomicUsize,
    violations: Mutex<Vec<&'static str>>,
    /// The same two for destroys, which are numbered on their own.
    destroy_baseline: BTreeSet<i64>,
    destroys_used: Mutex<BTreeSet<i64>>,
    retired: Arc<Retired>,
}

impl Probe {
    pub(super) fn new(fixture: &Fixture) -> Arc<Self> {
        let db = fixture.db_path();
        Arc::new(Self {
            inner: fixture.provider.clone(),
            baseline: ops(&db, "cloud_start_ops"),
            destroy_baseline: ops(&db, "cloud_destroy_ops"),
            db,
            used: Mutex::default(),
            checks: AtomicUsize::new(0),
            violations: Mutex::default(),
            destroys_used: Mutex::default(),
            retired: fixture.retired.clone(),
        })
    }

    fn violations(&self) -> Vec<&'static str> {
        self.violations.lock().unwrap().clone()
    }

    /// How many calls were checked, and what was wrong with them.
    pub(super) fn checked(&self) -> (usize, Vec<&'static str>) {
        (self.checks.load(Ordering::SeqCst), self.violations())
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

    /// A destroy is sent under its own committed record, which names the provider and the
    /// incarnation the environment has, after the sessions of that incarnation were closed.
    /// An orphan has no incarnation and no sessions.
    async fn check_destroy(&self, env: &str) {
        self.checks.fetch_add(1, Ordering::SeqCst);
        let Ok(op) = DESTROY_OP.try_with(|op| i64::try_from(*op).unwrap()) else {
            return self.violated("no destroy");
        };
        if self.destroy_baseline.contains(&op) {
            return self.violated("a destroy of before");
        }
        if !self.destroys_used.lock().unwrap().insert(op) {
            return self.violated("a used destroy");
        }
        let db = self.db.clone();
        let name = env.to_owned();
        let row: Option<Option<u32>> = tokio::task::spawn_blocking(move || {
            Connection::open(db)
                .unwrap()
                .query_row(
                    "SELECT d.incarnation FROM cloud_destroy_ops d \
                     WHERE d.op_id=?1 AND d.provider='local' AND d.env_name=?2 \
                     AND d.incarnation IS (SELECT i.incarnation FROM cloud_incarnations i \
                     WHERE i.provider=d.provider AND i.env_name=d.env_name)",
                    (op, name),
                    |row| row.get(0),
                )
                .optional()
                .unwrap()
        })
        .await
        .unwrap();
        let Some(incarnation) = row else {
            return self.violated("no committed row of this call");
        };
        if incarnation.is_some_and(|incarnation| {
            !self
                .retired
                .calls()
                .contains(&(env.to_owned(), incarnation))
        }) {
            self.violated("sessions still open");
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
        self.check_destroy(env.as_str()).await;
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

// T11 and T31, R7
// Given: two lanes that own environments, the destroy of one failing before it reaches the
// provider
// When: both are closed and every destroy passes the probe
// Then: each is made under its own committed record, with the sessions closed before it
#[tokio::test(flavor = "multi_thread")]
async fn each_destroy_call_has_its_own_new_record() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    fixture.own(2).await;
    let probe = Probe::new(&fixture);
    let control = fixture.spawn_with(probe.clone(), 8);
    control.reconcile().await.unwrap();
    fixture.provider.inject(
        Op::Destroy,
        When::Before,
        CloudError::Unreachable { op: Op::Destroy },
    );

    fixture.close_lane(1);
    fixture.close_lane(2);
    control.reconcile().await.unwrap();
    control.destroys_settled(2).await;

    assert_eq!(probe.violations(), Vec::<&str>::new());
    assert_eq!(probe.checks.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.provider.count(Op::Destroy), 2);
}

// T31, R7
// Given: an open lane and an orphan
// When: a person disposes of both and every destroy passes the probe
// Then: each is made under its own committed record, the lane's with its sessions closed
#[tokio::test(flavor = "multi_thread")]
async fn each_dispose_call_has_its_own_new_record() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let stray = EnvKey {
        provider: CloudProviderKind::Local,
        name: EnvironmentName::new("orphan-1").unwrap(),
    };
    let spec = CreateSpec {
        name: stray.name.clone(),
    };
    fixture.local.create(&spec).await.unwrap();
    let probe = Probe::new(&fixture);
    let control = fixture.spawn_with(probe.clone(), 8);
    let observation = observe(&control).await;

    for picked_env in [env(1), stray] {
        let disposal = picked(&observation, picked_env);
        assert_eq!(
            dispose(&control, disposal).await,
            Ok(DestroyOutcomeTag::Confirmed)
        );
    }

    assert_eq!(probe.violations(), Vec::<&str>::new());
    assert_eq!(probe.checks.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.provider.count(Op::Destroy), 2);
}

/// A human's destroy of the environment of a lane, recorded and never sent.
fn record_destroy(fixture: &Fixture, lane: u32) -> u64 {
    let destroy = NewCloudDestroy {
        target: DestroyTarget::Lane {
            thread_id: thread(lane),
            incarnation: 1,
        },
        origin: DestroyOrigin::Human(WaiverProvenance {
            surface: WaiverSurface::Cli,
            client_id: "client".into(),
        }),
        epoch: fixture.epoch(),
        at_ns: 5,
    };
    let recorded = fixture.store.record_cloud_destroy(destroy).unwrap();
    recorded.unwrap().op_id
}

// T32, R7
// Given: a destroy that was recorded and never sent
// When: calls are made under it, under no record, under a record used already and under the
// record of another environment
// Then: each of the four is a violation
#[tokio::test(flavor = "multi_thread")]
async fn a_surplus_destroy_row_does_not_hide_a_missing_record() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let surplus = record_destroy(&fixture, 1);
    let probe = Probe::new(&fixture);
    fixture.retired.close(&id(1), 1);

    let _ = DESTROY_OP.scope(surplus, probe.destroy(&id(1))).await;
    let _ = probe.destroy(&id(1)).await;
    let new = record_destroy(&fixture, 1);
    let _ = DESTROY_OP.scope(new, probe.destroy(&id(1))).await;
    let _ = DESTROY_OP.scope(new, probe.destroy(&id(1))).await;
    let other = record_destroy(&fixture, 1);
    let _ = DESTROY_OP.scope(other, probe.destroy(&id(2))).await;

    assert_eq!(
        probe.violations(),
        [
            "a destroy of before",
            "no destroy",
            "a used destroy",
            "no committed row of this call"
        ]
    );
}
