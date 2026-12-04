//! The core machine's CPU, memory and data-directory disk usage, pushed to the
//! subscriptions of scope `all_with_system_stats` (the GUI footer).
//!
//! One task per host. While no such subscription is registered it holds
//! nothing and reads nothing: it waits for the projection to wake it when one
//! starts. While one exists it reads the machine every [`SAMPLE_INTERVAL`] on a
//! blocking worker and publishes one reading to all of them, however many
//! windows watch. It looks at the subscription table before each reading, so
//! the last subscriber going away stops the next operating-system call; a
//! reading that finishes after that is dropped.
use super::super::AreaTasks;
use crate::projection::ProjectionSource;
use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{sync::Notify, time::Instant};
use workbench_protocol::namespaces::diagnostics::{ByteUsage, MAX_CPU_BASIS_POINTS, SystemStats};

/// The time between two readings: the footer's historical cadence.
pub(super) const SAMPLE_INTERVAL: Duration = Duration::from_secs(3);

/// Reads the machine. Both calls block, so the sampler runs them on a worker.
pub(super) trait SystemReader: Send + 'static {
    /// The first call after the sampler woke: records the baseline a CPU load
    /// is measured against. Nothing is published for it.
    fn prime(&mut self);
    /// One whole reading; a part that cannot be read is absent.
    fn read(&mut self) -> SystemStats;
}

/// How far the sampler has got, for the tests that must wait for a decision
/// rather than for time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    /// No subscription wants a reading; the sampler waits to be woken.
    Idle,
    /// The reader was created and its baseline taken.
    Primed,
    /// A reading was taken; `delivered` is whether any subscription was left.
    Sampled { delivered: bool },
    /// The last subscription went away; the reader was dropped.
    Released,
}

/// Starts the host's one sampler for the file system holding `database`.
pub(super) fn spawn(tasks: &AreaTasks, source: ProjectionSource, database: &Path) {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(injected) = test_support::injected() {
        let interval = injected.interval;
        spawn_readers(tasks, source, interval, move || {
            Box::new(injected.reader()) as Box<dyn SystemReader>
        });
        return;
    }
    spawn_with(tasks, source, database, Arc::new(statfs));
}

pub(super) fn spawn_with(
    tasks: &AreaTasks,
    source: ProjectionSource,
    database: &Path,
    statfs: StatFs,
) {
    let data_dir = data_directory(database);
    spawn_readers(tasks, source, SAMPLE_INTERVAL, move || {
        Box::new(OsReader::new(data_dir.clone(), Arc::clone(&statfs))) as Box<dyn SystemReader>
    });
}

fn spawn_readers(
    tasks: &AreaTasks,
    source: ProjectionSource,
    interval: Duration,
    make_reader: impl FnMut() -> Box<dyn SystemReader> + Send + 'static,
) {
    let started = tasks.spawn("system-stats", move |mut stop| async move {
        let Some(wake) = source.system_stats_wake() else {
            return Ok(());
        };
        run(
            &source,
            &wake,
            make_reader,
            interval,
            async move { stop.stopped().await },
            |_| {},
        )
        .await;
        Ok(())
    });
    if let Err(error) = started {
        tracing::warn!(%error, "system stats are not measured");
    }
}

impl SystemReader for Box<dyn SystemReader> {
    fn prime(&mut self) {
        (**self).prime();
    }

    fn read(&mut self) -> SystemStats {
        (**self).read()
    }
}

/// A substitute reading for end-to-end tests: a host built inside
/// [`test_support::with_readings`] publishes what the function returns, at the
/// given interval, instead of reading the machine.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use super::{Duration, SystemReader, SystemStats};
    use std::{future::Future, sync::Arc};

    tokio::task_local! { static READINGS: Injected; }

    #[derive(Clone)]
    pub(super) struct Injected {
        pub(super) interval: Duration,
        read: Arc<dyn Fn() -> SystemStats + Send + Sync>,
    }

    impl Injected {
        pub(super) fn reader(&self) -> impl SystemReader + use<> {
            Fixed(Arc::clone(&self.read))
        }
    }

    struct Fixed(Arc<dyn Fn() -> SystemStats + Send + Sync>);

    impl SystemReader for Fixed {
        fn prime(&mut self) {}

        fn read(&mut self) -> SystemStats {
            (self.0)()
        }
    }

    /// Construct a host whose sampler reads `read` every `interval`. Captured by
    /// that host only; other hosts on the same thread are unaffected.
    pub async fn with_readings<F: Future>(
        interval: Duration,
        read: Arc<dyn Fn() -> SystemStats + Send + Sync>,
        work: F,
    ) -> F::Output {
        READINGS.scope(Injected { interval, read }, work).await
    }

    pub(super) fn injected() -> Option<Injected> {
        READINGS.try_with(Clone::clone).ok()
    }
}

/// The directory whose file system is measured: the one holding the event database.
fn data_directory(database: &Path) -> PathBuf {
    match database.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

pub(super) async fn run<R: SystemReader>(
    source: &ProjectionSource,
    wake: &Notify,
    mut make_reader: impl FnMut() -> R,
    interval: Duration,
    stop: impl Future<Output = ()>,
    mut progress: impl FnMut(Step),
) {
    tokio::pin!(stop);
    loop {
        if !source.system_stats_wanted() {
            progress(Step::Idle);
            tokio::select! {
                () = &mut stop => return,
                () = wake.notified() => {}
            }
            continue;
        }
        let reader = make_reader();
        let Some(((), mut reader)) = blocking(reader, |reader| reader.prime()).await else {
            if pause(interval, &mut stop).await {
                return;
            }
            continue;
        };
        progress(Step::Primed);
        let mut ticks = tokio::time::interval_at(Instant::now() + interval, interval);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = &mut stop => return,
                _ = ticks.tick() => {}
            }
            if !source.system_stats_wanted() {
                progress(Step::Released);
                break;
            }
            let Some((stats, back)) = blocking(reader, |reader| reader.read()).await else {
                if pause(interval, &mut stop).await {
                    return;
                }
                break;
            };
            reader = back;
            let delivered = source.publish_system_stats(stats);
            progress(Step::Sampled { delivered });
        }
    }
}

/// Runs `work` on a blocking worker and gets the reader back. Always awaited to
/// the end, so one reading in flight completes even while the host stops.
/// `None` when the worker panicked.
async fn blocking<R: SystemReader, T: Send + 'static>(
    mut reader: R,
    work: impl FnOnce(&mut R) -> T + Send + 'static,
) -> Option<(T, R)> {
    let joined = tokio::task::spawn_blocking(move || {
        let value = work(&mut reader);
        (value, reader)
    })
    .await;
    match joined {
        Ok(done) => Some(done),
        Err(error) => {
            tracing::warn!(%error, "reading the machine failed; trying again later");
            None
        }
    }
}

/// Waits `interval`; `true` when the host asked to stop meanwhile.
async fn pause(interval: Duration, stop: &mut (impl Future<Output = ()> + Unpin)) -> bool {
    tokio::select! {
        () = stop => true,
        () = tokio::time::sleep(interval) => false,
    }
}

/// What `statvfs` reports of a file system, in blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FsBlocks {
    pub blocks: u64,
    /// Free blocks an unprivileged writer can use (not the reserved ones).
    pub available_blocks: u64,
    pub block_size: u64,
}

pub(super) type StatFs = Arc<dyn Fn(&Path) -> Result<FsBlocks, String> + Send + Sync>;

#[cfg(unix)]
fn statfs(path: &Path) -> Result<FsBlocks, String> {
    let info = rustix::fs::statvfs(path).map_err(|error| error.to_string())?;
    Ok(FsBlocks {
        blocks: info.f_blocks,
        available_blocks: info.f_bavail,
        block_size: info.f_frsize,
    })
}

#[cfg(not(unix))]
fn statfs(_: &Path) -> Result<FsBlocks, String> {
    Err("file system usage is not read on this platform".to_owned())
}

/// Total is every block, used is what an unprivileged writer cannot use, which
/// counts the reserved blocks as used. `None` for an empty file system or one
/// whose size does not fit in a `u64`.
pub(super) fn disk_usage(fs: FsBlocks) -> Option<ByteUsage> {
    let total = fs.blocks.checked_mul(fs.block_size)?;
    let available = fs.available_blocks.checked_mul(fs.block_size)?;
    (total > 0).then(|| ByteUsage {
        used_bytes: total.saturating_sub(available),
        total_bytes: total,
    })
}

/// A load from sysinfo's percent, in hundredths of a percent; `None` unless finite.
pub(super) fn cpu_basis_points(percent: f32) -> Option<u16> {
    if !percent.is_finite() {
        return None;
    }
    let points = (percent.clamp(0.0, 100.0) * 100.0).round();
    // Clamped to 0..=10_000 above.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some((points as u16).min(MAX_CPU_BASIS_POINTS))
}

fn memory_usage(used: u64, total: u64) -> Option<ByteUsage> {
    (total > 0).then(|| ByteUsage {
        used_bytes: used.min(total),
        total_bytes: total,
    })
}

/// Reads the operating system: CPU and memory of the whole machine through
/// `sysinfo`, the disk through `statvfs` of the data directory.
pub(super) struct OsReader {
    system: sysinfo::System,
    data_dir: PathBuf,
    statfs: StatFs,
    /// Which parts failed on the last reading, so a failure is logged once and
    /// its recovery once, not every interval.
    failing: [bool; 3],
}

impl OsReader {
    pub(super) fn new(data_dir: PathBuf, statfs: StatFs) -> Self {
        Self {
            system: sysinfo::System::new(),
            data_dir,
            statfs,
            failing: [false; 3],
        }
    }

    fn note(&mut self, part: usize, name: &'static str, readable: bool, detail: &str) {
        if self.failing[part] == !readable {
            return;
        }
        self.failing[part] = !readable;
        if readable {
            tracing::info!(part = name, "system stats part readable again");
        } else {
            tracing::warn!(part = name, detail, "system stats part cannot be read");
        }
    }
}

impl SystemReader for OsReader {
    fn prime(&mut self) {
        self.system.refresh_cpu_usage();
    }

    fn read(&mut self) -> SystemStats {
        self.system.refresh_cpu_usage();
        self.system.refresh_memory();
        let cpu = cpu_basis_points(self.system.global_cpu_usage());
        let memory = memory_usage(self.system.used_memory(), self.system.total_memory());
        let disk = match (*self.statfs)(&self.data_dir) {
            Ok(fs) => {
                let usage = disk_usage(fs);
                self.note(
                    2,
                    "disk",
                    usage.is_some(),
                    "an empty or oversized file system",
                );
                usage
            }
            Err(error) => {
                self.note(2, "disk", false, &error);
                None
            }
        };
        self.note(0, "cpu", cpu.is_some(), "not a finite load");
        self.note(1, "memory", memory.is_some(), "no total memory");
        SystemStats {
            cpu_basis_points: cpu,
            memory,
            disk,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projection::Projection;
    use event_bus::EventBus;
    use providers::{ChatResponse, Message, ToolSpec};
    use runtime::{AgentInvocationContext, AgentModel, AgentRuntime, Role, RuntimeError};
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc as std_mpsc,
    };
    use tokio::sync::{mpsc, oneshot};
    use workbench_protocol::{
        events::{Subscribe, SubscriptionScope, UiEvent},
        namespaces::diagnostics::DiagnosticsEvent,
    };

    struct NoModel;

    #[async_trait::async_trait]
    impl AgentModel for NoModel {
        async fn complete(
            &self,
            _: &AgentInvocationContext,
            _: Role,
            _: &[Message],
            _: &[ToolSpec],
        ) -> Result<ChatResponse, RuntimeError> {
            unreachable!("system stats call no model")
        }

        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "unused".into()
        }
    }

    fn projection(limits: crate::subscriptions::SubscriptionLimits) -> Arc<Projection> {
        let bus = Arc::new(EventBus::new(64));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(NoModel),
        );
        Projection::new(runtime, &tokio::runtime::Handle::current(), limits)
    }

    fn scope(scope: SubscriptionScope) -> Subscribe {
        Subscribe { scope, after: None }
    }

    fn watch(p: &Projection) -> crate::subscriptions::Subscription {
        p.subscribe_with_snapshot(&scope(SubscriptionScope::AllWithSystemStats))
            .unwrap()
    }

    #[derive(Default)]
    struct Counters {
        created: AtomicUsize,
        primes: AtomicUsize,
        reads: AtomicUsize,
        dropped: AtomicUsize,
    }

    impl Counters {
        fn counts(&self) -> [usize; 4] {
            [
                self.created.load(Ordering::SeqCst),
                self.primes.load(Ordering::SeqCst),
                self.reads.load(Ordering::SeqCst),
                self.dropped.load(Ordering::SeqCst),
            ]
        }
    }

    /// Holds a reading open: it says it has started, then waits to be released.
    struct Gate {
        entered: mpsc::UnboundedSender<()>,
        release: Mutex<std_mpsc::Receiver<()>>,
    }

    struct Fake {
        counters: Arc<Counters>,
        gate: Option<Arc<Gate>>,
    }

    impl Fake {
        fn new(counters: &Arc<Counters>, gate: Option<&Arc<Gate>>) -> Self {
            counters.created.fetch_add(1, Ordering::SeqCst);
            Self {
                counters: Arc::clone(counters),
                gate: gate.map(Arc::clone),
            }
        }
    }

    impl SystemReader for Fake {
        fn prime(&mut self) {
            self.counters.primes.fetch_add(1, Ordering::SeqCst);
        }

        fn read(&mut self) -> SystemStats {
            let nth = self.counters.reads.fetch_add(1, Ordering::SeqCst) + 1;
            if let Some(gate) = &self.gate {
                let _ = gate.entered.send(());
                let _ = gate.release.lock().unwrap().recv();
            }
            SystemStats {
                cpu_basis_points: Some(u16::try_from(nth).unwrap()),
                memory: None,
                disk: None,
            }
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            self.counters.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct Rig {
        projection: Arc<Projection>,
        counters: Arc<Counters>,
        steps: mpsc::UnboundedReceiver<Step>,
        stop: Option<oneshot::Sender<()>>,
        task: tokio::task::JoinHandle<()>,
    }

    fn start(limits: crate::subscriptions::SubscriptionLimits, gate: Option<Arc<Gate>>) -> Rig {
        let projection = projection(limits);
        let source = projection.source("diagnostics").unwrap();
        let wake = source.system_stats_wake().unwrap();
        let counters = Arc::new(Counters::default());
        let (steps_tx, steps) = mpsc::unbounded_channel();
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn({
            let counters = Arc::clone(&counters);
            async move {
                run(
                    &source,
                    &wake,
                    move || Fake::new(&counters, gate.as_ref()),
                    SAMPLE_INTERVAL,
                    async move {
                        let _ = stopped.await;
                    },
                    move |step| {
                        let _ = steps_tx.send(step);
                    },
                )
                .await;
            }
        });
        Rig {
            projection,
            counters,
            steps,
            stop: Some(stop),
            task,
        }
    }

    impl Rig {
        /// The next step. A repeated `Idle` is skipped: a wake that arrived while
        /// the sampler was busy is spent on one harmless extra look.
        async fn expect(&mut self, wanted: Step) {
            loop {
                let step = self.steps.recv().await.expect("the sampler is running");
                if step == wanted {
                    return;
                }
                assert_eq!(step, Step::Idle, "waiting for {wanted:?}");
            }
        }

        async fn finish(mut self) {
            drop(self.stop.take());
            self.task.await.unwrap();
        }
    }

    fn cpu(event: UiEvent) -> u16 {
        match event {
            UiEvent::Diagnostics(DiagnosticsEvent::SystemStatsChanged { stats }) => {
                stats.cpu_basis_points.unwrap()
            }
            other => panic!("not a reading: {other:?}"),
        }
    }

    // Given: no subscription of the stats scope, then one, two, one and none
    // When: the sampler runs on virtual time
    // Then: nothing is created or read until the first; one period reads once for
    //       both windows; the last going away stops the next call and drops the reader;
    //       a new subscription starts over
    #[tokio::test(start_paused = true)]
    async fn it_reads_only_while_a_stats_subscription_exists_and_once_per_period() {
        let mut rig = start(Default::default(), None);
        rig.expect(Step::Idle).await;
        assert_eq!(rig.counters.counts(), [0, 0, 0, 0]);

        let mut plain = rig
            .projection
            .subscribe_with_snapshot(&scope(SubscriptionScope::All))
            .unwrap();
        let _management = rig
            .projection
            .subscribe_with_snapshot(&scope(SubscriptionScope::Management))
            .unwrap();
        tokio::time::advance(SAMPLE_INTERVAL * 10).await;

        let mut first = watch(&rig.projection);
        rig.expect(Step::Primed).await;
        assert_eq!(
            rig.counters.counts(),
            [1, 1, 0, 0],
            "no reader or call before the first stats subscription"
        );
        tokio::time::advance(SAMPLE_INTERVAL).await;
        rig.expect(Step::Sampled { delivered: true }).await;
        assert_eq!(cpu(first.recv().await.unwrap().event), 1);

        let mut second = watch(&rig.projection);
        tokio::time::advance(SAMPLE_INTERVAL).await;
        rig.expect(Step::Sampled { delivered: true }).await;
        assert_eq!(
            rig.counters.counts()[..3],
            [1, 1, 2],
            "two windows share one reading"
        );
        assert_eq!(cpu(first.recv().await.unwrap().event), 2);
        assert_eq!(cpu(second.recv().await.unwrap().event), 2);

        drop(first);
        tokio::time::advance(SAMPLE_INTERVAL).await;
        rig.expect(Step::Sampled { delivered: true }).await;
        assert_eq!(cpu(second.recv().await.unwrap().event), 3);

        drop(second);
        tokio::time::advance(SAMPLE_INTERVAL).await;
        rig.expect(Step::Released).await;
        rig.expect(Step::Idle).await;
        assert_eq!(
            rig.counters.counts(),
            [1, 1, 3, 1],
            "no reading after the last subscriber, and the reader is gone"
        );

        let mut again = watch(&rig.projection);
        rig.expect(Step::Primed).await;
        assert_eq!(rig.counters.counts(), [2, 2, 3, 1]);
        tokio::time::advance(SAMPLE_INTERVAL).await;
        rig.expect(Step::Sampled { delivered: true }).await;
        assert_eq!(cpu(again.recv().await.unwrap().event), 4);

        use futures_util::FutureExt as _;
        assert!(
            plain.recv().now_or_never().is_none(),
            "a plain subscription never receives a reading"
        );
        rig.finish().await;
    }

    // Given: a subscriber that unsubscribes, and one that does not keep up
    // When: the next period comes / Then: neither is read for
    #[tokio::test(start_paused = true)]
    async fn an_explicit_unsubscribe_and_a_slow_subscriber_both_stop_the_readings() {
        let mut rig = start(Default::default(), None);
        let explicit = watch(&rig.projection);
        rig.expect(Step::Primed).await;
        rig.projection
            .unsubscribe(&explicit.started.subscription_id);
        tokio::time::advance(SAMPLE_INTERVAL).await;
        rig.expect(Step::Released).await;
        assert_eq!(rig.counters.counts()[2], 0);
        rig.finish().await;

        let one_event = crate::subscriptions::SubscriptionLimits {
            queue_events: 1,
            ..Default::default()
        };
        let mut rig = start(one_event, None);
        let _slow = watch(&rig.projection);
        rig.expect(Step::Primed).await;
        for _ in 0..2 {
            tokio::time::advance(SAMPLE_INTERVAL).await;
            rig.expect(Step::Sampled { delivered: true }).await;
        }
        tokio::time::advance(SAMPLE_INTERVAL).await;
        rig.expect(Step::Released).await;
        assert_eq!(
            rig.counters.counts()[2],
            2,
            "the ended subscriber is no demand though it is still held"
        );
        rig.finish().await;
    }

    // Given: a reading in flight when the last subscriber disconnects
    // When: it completes / Then: it is dropped, not published, and nothing follows
    #[tokio::test(start_paused = true)]
    async fn a_reading_finished_after_the_last_disconnect_is_dropped() {
        let (entered, mut started) = mpsc::unbounded_channel();
        let (release, held) = std_mpsc::channel();
        let gate = Arc::new(Gate {
            entered,
            release: Mutex::new(held),
        });
        let mut rig = start(Default::default(), Some(gate));
        let watching = watch(&rig.projection);
        let cursor = watching.started.high_water;
        rig.expect(Step::Primed).await;
        tokio::time::advance(SAMPLE_INTERVAL).await;
        started.recv().await.unwrap();
        drop(watching);
        release.send(()).unwrap();
        rig.expect(Step::Sampled { delivered: false }).await;
        tokio::time::advance(SAMPLE_INTERVAL).await;
        rig.expect(Step::Released).await;
        assert_eq!(rig.counters.counts()[2], 1);
        let after = rig
            .projection
            .subscribe_with_snapshot(&scope(SubscriptionScope::All))
            .unwrap();
        assert_eq!(
            after.started.high_water, cursor,
            "the dropped reading took no cursor"
        );
        rig.finish().await;
    }

    // Given: the host stops while a reading is in flight
    // When: the reading completes / Then: the task ends only after it, with its reader dropped
    #[tokio::test(start_paused = true)]
    async fn stopping_waits_for_the_reading_in_flight_and_then_ends() {
        let (entered, mut started) = mpsc::unbounded_channel();
        let (release, held) = std_mpsc::channel();
        let gate = Arc::new(Gate {
            entered,
            release: Mutex::new(held),
        });
        let mut rig = start(Default::default(), Some(gate));
        let _watching = watch(&rig.projection);
        rig.expect(Step::Primed).await;
        tokio::time::advance(SAMPLE_INTERVAL).await;
        started.recv().await.unwrap();
        drop(rig.stop.take());
        release.send(()).unwrap();
        rig.task.await.unwrap();
        assert_eq!(rig.counters.counts()[2..], [1, 1]);
    }

    // Given: a stop request while nothing is wanted / Then: the idle sampler ends
    #[tokio::test(start_paused = true)]
    async fn an_idle_sampler_ends_on_stop_without_ever_creating_a_reader() {
        let mut rig = start(Default::default(), None);
        rig.expect(Step::Idle).await;
        let counters = Arc::clone(&rig.counters);
        rig.finish().await;
        assert_eq!(counters.counts(), [0, 0, 0, 0]);
    }

    fn fs(blocks: u64, available_blocks: u64, block_size: u64) -> FsBlocks {
        FsBlocks {
            blocks,
            available_blocks,
            block_size,
        }
    }

    // Given: statvfs figures with reserved blocks / Then: used is total minus what a
    // normal user can still use, as the old footer bar computed it
    #[test]
    fn the_disk_counts_reserved_blocks_as_used_and_refuses_impossible_sizes() {
        assert_eq!(
            disk_usage(fs(1000, 300, 4096)),
            Some(ByteUsage {
                used_bytes: 700 * 4096,
                total_bytes: 1000 * 4096
            })
        );
        assert_eq!(
            disk_usage(fs(1000, 1000, 512)),
            Some(ByteUsage {
                used_bytes: 0,
                total_bytes: 1000 * 512
            })
        );
        assert_eq!(
            disk_usage(fs(10, 11, 1)).unwrap().used_bytes,
            0,
            "available above total does not underflow"
        );
        assert_eq!(disk_usage(fs(0, 0, 4096)), None, "no blocks");
        assert_eq!(disk_usage(fs(1000, 1, 0)), None, "no block size");
        assert_eq!(disk_usage(fs(u64::MAX, 1, 2)), None, "total overflows");
        assert_eq!(disk_usage(fs(4, u64::MAX, 2)), None, "available overflows");
    }

    #[test]
    fn a_cpu_load_is_clamped_to_basis_points_and_a_non_finite_one_is_absent() {
        assert_eq!(cpu_basis_points(0.0), Some(0));
        assert_eq!(cpu_basis_points(37.5), Some(3750));
        assert_eq!(cpu_basis_points(100.0), Some(10_000));
        assert_eq!(cpu_basis_points(180.0), Some(10_000));
        assert_eq!(cpu_basis_points(-4.0), Some(0));
        assert_eq!(cpu_basis_points(f32::NAN), None);
        assert_eq!(cpu_basis_points(f32::INFINITY), None);
    }

    // Given: a file system that fails once and then answers
    // When: read twice / Then: only the disk is absent the first time, memory stays
    //       and the disk is back the second time
    #[test]
    fn a_failing_file_system_loses_only_the_disk_and_recovers() {
        let calls = Arc::new(AtomicUsize::new(0));
        let statfs: StatFs = {
            let calls = Arc::clone(&calls);
            Arc::new(move |_| {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err("no such file".to_owned())
                } else {
                    Ok(fs(100, 25, 1024))
                }
            })
        };
        let mut reader = OsReader::new(PathBuf::from("/data"), statfs);
        reader.prime();
        let failed = reader.read();
        assert_eq!(failed.disk, None);
        assert!(failed.memory.is_some(), "memory survives a disk failure");
        assert!(failed.cpu_basis_points.is_some());
        failed.validate().unwrap();
        let recovered = reader.read();
        assert_eq!(
            recovered.disk,
            Some(ByteUsage {
                used_bytes: 75 * 1024,
                total_bytes: 100 * 1024
            })
        );
        recovered.validate().unwrap();
    }

    fn recording_statfs() -> (StatFs, mpsc::UnboundedReceiver<PathBuf>) {
        let (seen, paths) = mpsc::unbounded_channel();
        let statfs: StatFs = Arc::new(move |path| {
            let _ = seen.send(path.to_path_buf());
            Ok(fs(10, 5, 1))
        });
        (statfs, paths)
    }

    // Given: the event database inside a directory, and inside a symlink to one
    // When: the sampler reads / Then: the file system is asked about the database's own
    //       parent, as given, and the OS resolves the link to the same file system
    #[tokio::test(start_paused = true)]
    async fn the_disk_is_the_one_holding_the_database_even_behind_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();
        for parent in [real.clone(), link.clone()] {
            let database = parent.join("evorch-events.db");
            let projection = projection(Default::default());
            let tasks = AreaTasks::new(tokio::runtime::Handle::current());
            let (statfs, mut paths) = recording_statfs();
            spawn_with(
                &tasks,
                projection.source("diagnostics").unwrap(),
                &database,
                statfs,
            );
            let mut watching = watch(&projection);
            assert_eq!(paths.recv().await.unwrap(), parent);
            let event = watching.recv().await.unwrap().event;
            let UiEvent::Diagnostics(DiagnosticsEvent::SystemStatsChanged { stats }) = event else {
                panic!("not a reading");
            };
            assert_eq!(
                stats.disk,
                Some(ByteUsage {
                    used_bytes: 5,
                    total_bytes: 10
                })
            );
            drop(watching);
            tasks.shutdown().await.unwrap();
        }
        #[cfg(unix)]
        {
            let (a, b) = (statfs(&real).unwrap(), statfs(&link).unwrap());
            assert_eq!(a.blocks, b.blocks);
            assert_eq!(a.block_size, b.block_size);
        }
    }

    #[test]
    fn a_bare_database_name_measures_the_working_directory() {
        assert_eq!(
            data_directory(Path::new("evorch-events.db")),
            PathBuf::from(".")
        );
        assert_eq!(
            data_directory(Path::new("/data/evorch-events.db")),
            PathBuf::from("/data")
        );
    }

    /// Measurement, not a correctness check: what one reading of the production
    /// reader costs, started once per `SYSTEM_STATS_BENCH_INTERVAL_MS` (default
    /// the real 3 s) for `SYSTEM_STATS_BENCH_SAMPLES` (default 60) readings.
    /// The wait between readings is the sampling period itself, which the
    /// measurement has to keep; nothing here is asserted against time.
    ///
    /// ```text
    /// cargo test --release -p workbench-host --lib -- --ignored --nocapture measure_one_reading
    /// ```
    #[test]
    #[ignore = "prints measurements; takes samples x interval"]
    #[cfg(target_os = "linux")]
    fn measure_one_reading_of_the_production_reader() {
        fn thread_cpu() -> Duration {
            let now = rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime);
            Duration::new(
                now.tv_sec.cast_unsigned(),
                u32::try_from(now.tv_nsec).unwrap(),
            )
        }
        fn env(name: &str, default: u64) -> u64 {
            std::env::var(name)
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(default)
        }
        fn percentile(sorted: &[f64], p: f64) -> f64 {
            let rank = (p * (sorted.len() - 1) as f64).round() as usize;
            sorted[rank]
        }
        let samples = env("SYSTEM_STATS_BENCH_SAMPLES", 60);
        let interval = Duration::from_millis(env("SYSTEM_STATS_BENCH_INTERVAL_MS", 3000));
        let dir = tempfile::tempdir().unwrap();

        let (cpu0, wall0) = (thread_cpu(), std::time::Instant::now());
        let mut reader = OsReader::new(dir.path().to_path_buf(), Arc::new(statfs));
        reader.prime();
        let init = (thread_cpu() - cpu0, wall0.elapsed());

        let mut cpu_ms = Vec::new();
        let mut wall_ms = Vec::new();
        for _ in 0..samples {
            std::thread::sleep(interval);
            let (cpu0, wall0) = (thread_cpu(), std::time::Instant::now());
            let stats = reader.read();
            cpu_ms.push((thread_cpu() - cpu0).as_secs_f64() * 1e3);
            wall_ms.push(wall0.elapsed().as_secs_f64() * 1e3);
            stats.validate().unwrap();
        }
        cpu_ms.sort_by(f64::total_cmp);
        wall_ms.sort_by(f64::total_cmp);
        let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
        println!(
            "initialisation: cpu {:.3} ms, wall {:.3} ms",
            init.0.as_secs_f64() * 1e3,
            init.1.as_secs_f64() * 1e3
        );
        println!(
            "steady state, {samples} readings every {interval:?}: cpu mean {:.3} ms p50 {:.3} p95 {:.3} max {:.3}; wall p50 {:.3} p95 {:.3} max {:.3}",
            mean(&cpu_ms),
            percentile(&cpu_ms, 0.5),
            percentile(&cpu_ms, 0.95),
            cpu_ms[cpu_ms.len() - 1],
            percentile(&wall_ms, 0.5),
            percentile(&wall_ms, 0.95),
            wall_ms[wall_ms.len() - 1],
        );
    }
}
