//! The Web send path of `HostBackend`. The measurement is `#[ignore]` and asserts nothing about time.
use super::*;
use providers::{ChatResponse, ContentBlock, FinishReason, Message, Role as MessageRole};
use runtime::{AgentInvocationContext, AgentModel, Role, RuntimeError};
use std::time::Instant;
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_host::send_lock::{AfterBusy, SendLockSite, SendLockWait};
use workbench_protocol::{
    commands::{Command, ComposerRole, SendChat},
    namespaces::ConversationCommand,
};
use workspace_state::{SidebarDocument, SidebarStore, ThreadRecord};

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
fn percentile(sorted: &[u128], p: usize) -> u128 {
    sorted[(sorted.len() * p).div_ceil(100).clamp(1, sorted.len()) - 1]
}

/// A core over a sidebar of project `p` with `threads` saved threads.
pub(super) async fn open(threads: usize) -> (test_socket_dir::SplitDir, BootstrappedHost) {
    let dir = test_socket_dir::SplitDir::new();
    let store = SidebarStore::new(dir.path().join("sidebar.json"));
    let mut doc = SidebarDocument::default();
    doc.sidebar
        .add_project(workspace_state::ProjectId::new("p"), "p", dir.path())
        .unwrap();
    for i in 0..threads {
        doc.sidebar.threads.push(ThreadRecord::new(
            workspace_state::ThreadId::new(format!("t-{i:05}")),
            workspace_state::ProjectId::new("p"),
            "t",
        ));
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
    (dir, core)
}

pub(super) fn web_session() -> (WebSession, IngressContext) {
    let client = ClientId::new("web-human").unwrap();
    (
        WebSession {
            session_id: SessionId::new("web-session").unwrap(),
            client_id: client.clone(),
        },
        IngressContext::unverified(Provenance::human(Surface::Web, client)),
    )
}

pub(super) fn send(thread: &str, number: usize) -> RequestEnvelope {
    let input = SendChat {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new(thread).unwrap(),
        submission_id: SubmissionId::new(format!("00000000-0000-4000-8000-{number:012}")).unwrap(),
        composer_role: ComposerRole::Worker,
        text: "hello".into(),
        skills: vec![],
        attachments: vec![],
        model_preference: None,
        fork_seed: None,
        thread_review: None,
    };
    RequestEnvelope {
        request_id: RequestId::new(format!("request-{number}")).unwrap(),
        session_id: SessionId::new("web-session").unwrap(),
        body: RequestBody::Command(Command::Conversation(ConversationCommand::SendChat(input))),
    }
}

pub(super) fn run_of(reply: &ReplyEnvelope) -> String {
    match &reply.result {
        ReplyResult::Success(ReplyPayload::Command(reply)) => {
            assert_eq!(
                reply.disposition,
                workbench_protocol::commands::CommandDisposition::Accepted
            );
            reply.run_id.as_ref().unwrap().as_str().to_owned()
        }
        other => panic!("send was not accepted: {other:?}"),
    }
}

/// B-2: one uncontended Web `SendChat` to a new thread through `HostBackend::handle_request`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement"]
async fn measure_uncontended_web_send() {
    let (rounds, warmup, sends) = (
        env("MEASURE_ROUNDS", 5),
        env("MEASURE_WARMUP", 20),
        env("MEASURE_SENDS", 200),
    );
    for round in 0..rounds {
        let (_dir, mut core) = open(env("MEASURE_THREADS", 1000)).await;
        let backend = HostBackend::new(core.host.clone(), "measure".into());
        let (session, context) = web_session();
        let mut events = core.runtime.event_bus().subscribe();
        let mut micros = Vec::new();
        for i in 0..warmup + sends {
            let request = send(&format!("b2-{round}-{i}"), round * 100_000 + i + 1);
            let begin = Instant::now();
            let reply = backend
                .handle_request(&session, request, context.clone())
                .await;
            let took = begin.elapsed().as_micros();
            if i >= warmup {
                micros.push(took);
            }
            let run = run_of(&reply);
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
            "MEASURE_B2 round={round} n={} p50_us={} p95_us={} max_us={}",
            micros.len(),
            percentile(&micros, 50),
            percentile(&micros, 95),
            micros.last().unwrap()
        );
        core.shutdown().await.unwrap();
    }
}

/// Calls `before_attempt` / `after_busy` of a Web send on whatever thread runs the command.
struct Hook {
    before: Box<dyn Fn(SendLockSite) + Send + Sync>,
    busy: Box<dyn Fn(SendLockSite) -> AfterBusy + Send + Sync>,
}
impl SendLockWait for Hook {
    fn before_attempt(&self, site: SendLockSite) {
        (self.before)(site);
    }
    fn after_busy(&self, site: SendLockSite, _: &mut Option<std::time::Instant>) -> AfterBusy {
        (self.busy)(site)
    }
}

// Given: a Web send whose sidebar lock is held, on a runtime that has one thread
// When: the send meets Busy and waits for the holder
// Then: the command runs off the runtime thread, so the test can still await on that thread; once
// the holder lets go, the same send is answered with a run
#[tokio::test]
async fn a_web_send_waits_for_the_lock_off_the_async_worker() {
    let (dir, core) = open(0).await;
    let runtime_thread = std::thread::current().id();
    let store = SidebarStore::new(dir.path().join("sidebar.json"));
    let held = Arc::new(Mutex::new(None));
    let (entered, mut waiting) = tokio::sync::mpsc::unbounded_channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = Mutex::new(released);
    let (held_before, held_busy) = (held.clone(), held.clone());
    core.host
        .lock()
        .unwrap()
        .set_send_lock_wait_for_test(Arc::new(Hook {
            before: Box::new(move |site| {
                assert_ne!(
                    std::thread::current().id(),
                    runtime_thread,
                    "the send waits on the async worker"
                );
                if site == SendLockSite::Register {
                    *held_before.lock().unwrap() = Some(store.lock().unwrap());
                }
            }),
            busy: Box::new(move |_| {
                entered.send(()).unwrap();
                released.lock().unwrap().recv().unwrap();
                held_busy.lock().unwrap().take();
                AfterBusy::Retry
            }),
        }));
    let backend = Arc::new(HostBackend::new(core.host.clone(), "web-wait".into()));
    let (session, context) = web_session();
    let request = send("web-new", 1);
    let mut task = tokio::spawn({
        let backend = backend.clone();
        async move { backend.handle_request(&session, request, context).await }
    });
    tokio::select! {
        _ = waiting.recv() => {}
        ended = &mut task => panic!("the send ended before it met the held lock: {ended:?}"),
    }
    release.send(()).unwrap();
    let reply = task.await.unwrap();
    assert!(!run_of(&reply).is_empty());
}

// Given: a Web upload while the attachment store's lock is held, on a runtime with one thread
// When: the Begin is handled
// Then: it waits off that thread, so the test goes on and lets the lock go; run on the async
// worker it would never be released
#[tokio::test]
async fn a_web_attachment_command_waits_off_the_async_worker() {
    let (_dir, core) = open(0).await;
    let held = core
        .runtime
        .attachment_root()
        .unwrap()
        .lock("store")
        .unwrap();
    let backend = Arc::new(HostBackend::new(core.host.clone(), "web-upload".into()));
    let (session, context) = web_session();
    let begin = RequestEnvelope {
        request_id: RequestId::new("upload").unwrap(),
        session_id: SessionId::new("web-session").unwrap(),
        body: RequestBody::Command(Command::Conversation(
            ConversationCommand::BeginAttachment {
                project: ProjectId::new("p").unwrap(),
                thread: ThreadId::new("web-upload").unwrap(),
                client_upload_id: "draft".into(),
                filename: "clip.mp4".into(),
                media_type_hint: "video/mp4".into(),
                byte_length: 1,
            },
        )),
    };
    let task = tokio::spawn(async move { backend.handle_request(&session, begin, context).await });
    tokio::task::yield_now().await;
    drop(held);
    let reply = task.await.unwrap();
    assert!(
        matches!(reply.result, ReplyResult::Success(_)),
        "{:?}",
        reply.result
    );
}

// Given: a Web send whose command panics on the blocking pool, run as a tracked restart task
// When: the task is joined and the restart drains / Then: the task ended in a panic, and the drain
// fails, as a panic in the command itself always did
#[tokio::test]
async fn a_panic_in_a_web_send_job_is_a_panic_of_the_tracked_task() {
    let (_dir, core) = open(0).await;
    core.host
        .lock()
        .unwrap()
        .set_send_lock_wait_for_test(Arc::new(Hook {
            before: Box::new(|_| panic!("injected failure in the send job")),
            busy: Box::new(|_| AfterBusy::Spent),
        }));
    let backend = Arc::new(HostBackend::new(core.host.clone(), "web-panic".into()));
    let (session, context) = web_session();
    let request = send("web-panic", 2);
    let tasks = workbench_web::RestartTasks::default();
    let joined = tasks
        .spawn(async move { backend.handle_request(&session, request, context).await })
        .unwrap()
        .await;
    assert!(joined.unwrap_err().is_panic());
    assert!(tasks.drain().await.is_err());
}

/// What running a Web send on the blocking pool adds: one `spawn_blocking` round trip with an
/// empty job, on a pool that has already started its threads.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement"]
async fn measure_blocking_dispatch() {
    for _ in 0..1_000 {
        tokio::task::spawn_blocking(|| ()).await.unwrap();
    }
    let mut nanos = Vec::new();
    for _ in 0..10_000 {
        let begin = Instant::now();
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        nanos.push(begin.elapsed().as_nanos());
    }
    nanos.sort_unstable();
    println!(
        "MEASURE_DISPATCH n={} p50_ns={} p99_ns={} max_ns={}",
        nanos.len(),
        percentile(&nanos, 50),
        percentile(&nanos, 99),
        nanos.last().unwrap()
    );
}
