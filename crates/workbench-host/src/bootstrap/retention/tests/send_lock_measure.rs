//! Measurement only: every test here is `#[ignore]` and asserts nothing about time.
//!
//! M-1 measures how long the background holders keep `sidebar.json.lock` (run the test binary under
//! `strace -f --seccomp-bpf -ttt -y -e trace=flock`; each holder is measured on its own thread, whose
//! tid is printed as `MEASURE_TID`). B-1 measures the cost of one uncontended `SendChat`.
//! Sizes come from `MEASURE_THREADS`, `MEASURE_TRIALS`, `MEASURE_WARMUP`, `MEASURE_ROUNDS`,
//! `MEASURE_SENDS`.
use super::{close_lane_in, open_lane_in};
use crate::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use crate::thread_retention::{AutoArchiveCoordinator, RetentionReport};
use providers::{ChatResponse, ContentBlock, FinishReason, Message, Role as MessageRole};
use runtime::{AgentInvocationContext, AgentModel, Role, RuntimeError};
use std::sync::{Arc, mpsc};
use std::time::Instant;
use workbench_protocol::{commands::*, namespaces::ConversationCommand};
use workspace_state::{ProjectId, SidebarDocument, SidebarStore, ThreadId, ThreadRecord};

struct Quick;
#[async_trait::async_trait]
impl AgentModel for Quick {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "local/test".into()
    }
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[providers::ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        Ok(ChatResponse {
            message: Message {
                role: MessageRole::Assistant,
                content: vec![ContentBlock::Text {
                    text: "done".into(),
                }],
            },
            usage: Default::default(),
            usage_reported: true,
            finish_reason: FinishReason::Stop,
        })
    }
}
struct Direct;
impl runtime::SandboxFactory for Direct {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        _: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

fn env(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .map(|v| v.parse().expect("a number"))
        .unwrap_or(default)
}
fn tid() -> String {
    // The link reads "<pid>/task/<tid>".
    let link = std::fs::read_link("/proc/thread-self").unwrap();
    link.file_name().unwrap().to_string_lossy().into_owned()
}
fn percentile(sorted: &[u128], p: usize) -> u128 {
    sorted[(sorted.len() * p).div_ceil(100).clamp(1, sorted.len()) - 1]
}

struct Fx {
    dir: test_socket_dir::SplitDir,
    core: BootstrappedHost,
}
impl Fx {
    /// `threads` saved threads, a tenth of them archived families whose grace is long over.
    async fn open(threads: usize) -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let store = SidebarStore::new(dir.path().join("sidebar.json"));
        let mut doc = SidebarDocument::default();
        doc.sidebar
            .add_project(ProjectId::new("p"), "p", dir.path())
            .unwrap();
        let ids: Vec<_> = (0..threads)
            .map(|i| format!("t-{i:05}"))
            .chain(["lead".to_owned()])
            .collect();
        for id in &ids {
            doc.sidebar.threads.push(ThreadRecord::new(
                ThreadId::new(id),
                ProjectId::new("p"),
                "t",
            ));
        }
        doc.sidebar.refresh_derived();
        for id in ids.iter().take(threads).step_by(10) {
            doc.sidebar
                .set_family_archived(&ThreadId::new(id), true, 0)
                .unwrap();
        }
        doc.sidebar.refresh_derived();
        store.write(&store.lock().unwrap(), &doc).unwrap();
        let core = BootstrappedHost::open_with_test_seams(
            BootstrapOptions {
                config_dir: dir.path().into(),
                project_root: dir.path().into(),
                ownership_root: dir.sockets().into(),
            },
            TestSeams {
                model: Arc::new(Quick),
                sandbox: Arc::new(Direct),
            },
        )
        .await
        .unwrap();
        Self { dir, core }
    }
    fn db(&self) -> storage::Database {
        storage::Database::open(self.core.storage_config()).unwrap()
    }
}
const NOW_NS: i64 = 8_000_000_000_000_000_000;

/// Runs `measured(i)` on one thread after `setup(i)` on the caller, for `warmup` trials and then
/// `trials`. The thread announces its tid before the first measured trial, so the strace sections
/// before that line are the warm-up. Each trial's wall time is only a reference upper bound.
fn run_trials(
    scenario: &str,
    warmup: usize,
    trials: usize,
    mut setup: impl FnMut(usize),
    mut measured: impl FnMut(usize) -> String + Send,
) {
    let (go, started) = mpsc::channel::<Option<usize>>();
    let (done, finished) = mpsc::channel::<(String, u128)>();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            while let Ok(Some(i)) = started.recv() {
                if i == warmup {
                    println!("MEASURE_TID {scenario} {}", tid());
                    // A traced marker: the sections this tid holds after it are the measured ones.
                    let mark_dir = tempfile::tempdir().unwrap();
                    std::fs::File::create(mark_dir.path().join("measure-mark"))
                        .unwrap()
                        .lock_shared()
                        .unwrap();
                }
                let begin = Instant::now();
                let outcome = measured(i);
                done.send((outcome, begin.elapsed().as_nanos())).unwrap();
            }
        });
        for i in 0..warmup + trials {
            setup(i);
            go.send(Some(i)).unwrap();
            let (outcome, wall) = finished.recv().unwrap();
            if i >= warmup {
                println!("MEASURE_WALL {scenario} {} {wall} {outcome}", i - warmup);
            }
        }
        go.send(None).unwrap();
    });
}

fn summary(report: &RetentionReport) -> String {
    format!(
        "holds={:?} failures={}",
        report.holds,
        report.failures.len()
    )
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement"]
async fn measure_cleanup_hold() {
    let fx = Fx::open(env("MEASURE_THREADS", 1000)).await;
    let db = fx.db();
    let workspace = fx
        .core
        .host
        .lock()
        .unwrap()
        .areas
        .workspace
        .close_projection_source();
    let mut state = AutoArchiveCoordinator::new(
        fx.core.storage_config().clone(),
        fx.dir.sockets().into(),
        storage::thread_retention::AutoArchivePolicy { after_days: 0 },
    );
    run_trials(
        "cleanup",
        env("MEASURE_WARMUP", 3),
        env("MEASURE_TRIALS", 30),
        |_| {},
        move |_| {
            let mut report = RetentionReport::default();
            workspace.archive_cleanup_tick(&mut state, &db, NOW_NS, &mut report, true);
            summary(&report)
        },
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement"]
async fn measure_snapshot_hold_steady() {
    let fx = Fx::open(env("MEASURE_THREADS", 1000)).await;
    let source = fx
        .core
        .host
        .lock()
        .unwrap()
        .areas
        .workspace
        .online_retention_source()
        .unwrap();
    let root = fx.dir.sockets().to_path_buf();
    run_trials(
        "snapshot_steady",
        env("MEASURE_WARMUP", 3),
        env("MEASURE_TRIALS", 30),
        |_| {},
        move |_| match source.snapshot(None, &root, NOW_NS) {
            Ok(s) => format!("threads={}", s.input.threads.len()),
            Err(e) => format!("error={e}"),
        },
    );
}

/// A lane closed in the ledger whose close projection is still pending.
fn pending_close(fx: &Fx, i: usize) -> String {
    let lane = format!("lane-{i:04}");
    close_lane_in(
        fx.core.storage_writer(),
        fx.dir.path().to_string_lossy().into_owned(),
        (
            &lane,
            &format!("lane-thread-{i:04}"),
            &format!("key-{i:04}"),
        ),
        1_000 + i as i64,
    );
    assert!(
        fx.db()
            .pending_close_projection_after(None)
            .unwrap()
            .is_some()
    );
    lane
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement"]
async fn measure_snapshot_hold_pending() {
    let fx = Fx::open(env("MEASURE_THREADS", 1000)).await;
    let source = fx
        .core
        .host
        .lock()
        .unwrap()
        .areas
        .workspace
        .online_retention_source()
        .unwrap();
    let root = fx.dir.sockets().to_path_buf();
    run_trials(
        "snapshot_pending",
        env("MEASURE_WARMUP", 3),
        env("MEASURE_TRIALS", 30),
        |i| {
            open_lane_in(
                fx.core.storage_writer(),
                fx.dir.path().to_string_lossy().into_owned(),
                (
                    &format!("live-{i:04}"),
                    &format!("live-thread-{i:04}"),
                    &format!("live-key-{i:04}"),
                ),
            );
        },
        move |_| match source.snapshot(None, &root, NOW_NS) {
            Ok(s) => format!("threads={}", s.input.threads.len()),
            Err(e) => format!("error={e}"),
        },
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement"]
async fn measure_close_projection_hold() {
    let fx = Fx::open(env("MEASURE_THREADS", 1000)).await;
    let db = fx.db();
    let workspace = fx
        .core
        .host
        .lock()
        .unwrap()
        .areas
        .workspace
        .close_projection_source();
    let lane = std::sync::Mutex::new(String::new());
    let lane_ref = &lane;
    run_trials(
        "close_projection",
        env("MEASURE_WARMUP", 3),
        env("MEASURE_TRIALS", 30),
        |i| *lane.lock().unwrap() = pending_close(&fx, i),
        move |_| {
            let lane = lane_ref.lock().unwrap().clone();
            format!("{:?}", workspace.project_pending_close(&db, &lane, false))
        },
    );
    assert!(
        fx.db()
            .pending_close_projection_after(None)
            .unwrap()
            .is_none()
    );
}

/// B-1: one uncontended `SendChat` to a new thread through `handle_command`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement"]
async fn measure_uncontended_send() {
    use workbench_protocol::ids as wire;
    let (rounds, warmup, sends) = (
        env("MEASURE_ROUNDS", 5),
        env("MEASURE_WARMUP", 20),
        env("MEASURE_SENDS", 200),
    );
    for round in 0..rounds {
        let mut fx = Fx::open(env("MEASURE_THREADS", 1000)).await;
        let mut events = fx.core.runtime.event_bus().subscribe();
        let mut micros = Vec::new();
        for i in 0..warmup + sends {
            let input = SendChat {
                project: wire::ProjectId::new("p").unwrap(),
                thread: wire::ThreadId::new(format!("b1-{round}-{i}")).unwrap(),
                submission_id: wire::SubmissionId::new(format!(
                    "00000000-0000-4000-8000-{:012}",
                    round * 100_000 + i
                ))
                .unwrap(),
                composer_role: ComposerRole::Worker,
                text: "hello".into(),
                skills: vec![],
                attachments: vec![],
                model_preference: None,
                fork_seed: None,
                thread_review: None,
            };
            let begin = Instant::now();
            let reply = fx
                .core
                .host
                .lock()
                .unwrap()
                .handle_command(
                    Command::Conversation(ConversationCommand::SendChat(input)),
                    crate::provenance::local_desktop(),
                )
                .unwrap();
            let took = begin.elapsed().as_micros();
            if i >= warmup {
                micros.push(took);
            }
            let run = reply.run_id.unwrap().as_str().to_owned();
            loop {
                let event = events.recv().await.unwrap();
                if matches!(event.kind, event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::TurnCompleted { run_id, .. }) if run_id == run)
                {
                    break;
                }
            }
        }
        micros.sort_unstable();
        println!(
            "MEASURE_B1 round={round} n={} p50_us={} p95_us={} max_us={}",
            micros.len(),
            percentile(&micros, 50),
            percentile(&micros, 95),
            micros.last().unwrap()
        );
        fx.core.shutdown().await.unwrap();
    }
}

/// The production wait, with the time of the first `Busy` and of the end of the wait recorded.
struct Timed {
    first: std::sync::Mutex<Option<Instant>>,
    spent: std::sync::Mutex<Option<Instant>>,
    started: mpsc::Sender<Seen>,
}
/// What the measuring thread waits for: the first `Busy` of the send, or the end of the send.
enum Seen {
    FirstBusy,
    SendFinished,
}
impl crate::send_lock::SendLockWait for Timed {
    fn after_busy(
        &self,
        site: crate::send_lock::SendLockSite,
        deadline: &mut Option<Instant>,
    ) -> crate::send_lock::AfterBusy {
        let mut first = self.first.lock().unwrap();
        if first.is_none() {
            *first = Some(Instant::now());
            self.started.send(Seen::FirstBusy).unwrap();
        }
        drop(first);
        let next = crate::send_lock::Sleep.after_busy(site, deadline);
        if next == crate::send_lock::AfterBusy::Spent {
            *self.spent.lock().unwrap() = Some(Instant::now());
        }
        next
    }
}

/// M-3: a send that meets a lock held for longer than its budget, and a second host command that
/// has to wait for the host mutex meanwhile.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement"]
async fn measure_contended_send() {
    use workbench_protocol::ids as wire;
    let fx = Fx::open(env("MEASURE_THREADS", 1000)).await;
    let store = SidebarStore::new(fx.dir.path().join("sidebar.json"));
    let trials = env("MEASURE_TRIALS", 20);
    let (mut skipped, mut sidebar_wait, mut mutex_wait) = (0, Vec::new(), Vec::new());
    for i in 0..trials {
        let (started, first_busy) = mpsc::channel();
        let timed = Arc::new(Timed {
            first: Default::default(),
            spent: Default::default(),
            started,
        });
        fx.core
            .host
            .lock()
            .unwrap()
            .set_send_lock_wait_for_test(timed.clone());
        let input = SendChat {
            project: wire::ProjectId::new("p").unwrap(),
            thread: wire::ThreadId::new(format!("m3-{i}")).unwrap(),
            submission_id: wire::SubmissionId::new(format!("00000000-0000-4000-8000-{i:012}"))
                .unwrap(),
            composer_role: ComposerRole::Worker,
            text: "hello".into(),
            skills: vec![],
            attachments: vec![],
            model_preference: None,
            fork_seed: None,
            thread_review: None,
        };
        let held = store.lock().unwrap();
        let host = fx.core.host.clone();
        let finished = timed.started.clone();
        let sender = std::thread::spawn(move || {
            let answer = host.lock().unwrap().handle_command(
                Command::Conversation(ConversationCommand::SendChat(input)),
                crate::provenance::local_desktop(),
            );
            finished.send(Seen::SendFinished).unwrap();
            answer
        });
        assert!(
            matches!(first_busy.recv().unwrap(), Seen::FirstBusy),
            "the send finished without meeting the held lock"
        );
        // The sender holds the host mutex from here until it answers.
        if fx.core.host.try_lock().is_ok() {
            skipped += 1;
        } else {
            let begin = Instant::now();
            drop(fx.core.host.lock().unwrap());
            mutex_wait.push(begin.elapsed().as_micros());
        }
        let answer = sender.join().unwrap();
        drop(held);
        assert!(answer.is_err(), "the held lock outlasts the budget");
        let (first, spent) = (
            timed.first.lock().unwrap().unwrap(),
            timed.spent.lock().unwrap().unwrap(),
        );
        sidebar_wait.push(spent.duration_since(first).as_micros());
    }
    sidebar_wait.sort_unstable();
    mutex_wait.sort_unstable();
    println!(
        "MEASURE_M3 trials={trials} contended_not_confirmed={skipped} sidebar_wait_us(min/p50/max)={}/{}/{} other_command_wait_us(min/p50/max)={}/{}/{}",
        sidebar_wait[0],
        percentile(&sidebar_wait, 50),
        sidebar_wait.last().unwrap(),
        mutex_wait.first().copied().unwrap_or(0),
        percentile(&mutex_wait, 50),
        mutex_wait.last().copied().unwrap_or(0),
    );
}

/// The cost of the lock helper itself when nobody holds the lock: a bare `lock()`, the helper
/// without a budget, and the helper with the production wait, alternated.
#[test]
#[ignore = "measurement"]
fn measure_lock_helper_overhead() {
    let dir = tempfile::tempdir().unwrap();
    let store = SidebarStore::new(dir.path().join("sidebar.json"));
    let wait = crate::send_lock::Sleep;
    let budget = crate::send_lock::SendLockBudget::new(&wait);
    let site = crate::send_lock::SendLockSite::Register;
    let (mut bare, mut without, mut with) = (Vec::new(), Vec::new(), Vec::new());
    for round in 0..10_000 + 100 {
        let begin = Instant::now();
        drop(store.lock().unwrap());
        let a = begin.elapsed().as_nanos();
        let begin = Instant::now();
        drop(crate::send_lock::acquire(&store, None, site).unwrap());
        let b = begin.elapsed().as_nanos();
        let begin = Instant::now();
        drop(crate::send_lock::acquire(&store, Some(&budget), site).unwrap());
        let c = begin.elapsed().as_nanos();
        if round >= 100 {
            bare.push(a);
            without.push(b);
            with.push(c);
        }
    }
    for (name, mut v) in [
        ("lock", bare),
        ("acquire_none", without),
        ("acquire_some", with),
    ] {
        v.sort_unstable();
        println!(
            "MEASURE_HELPER {name} n={} p50_ns={} p99_ns={}",
            v.len(),
            percentile(&v, 50),
            percentile(&v, 99)
        );
    }
}
