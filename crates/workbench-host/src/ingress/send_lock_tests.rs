//! A user's send waits, within one shared budget, for a sidebar lock another holder keeps, and a
//! real failure is never mistaken for that wait. The holder is a real `flock` on a second file
//! descriptor; the test acts after the send has really met `Busy`, so nothing here depends on time.
use super::*;
use crate::areas::workspace::{NewThread, ReviewCreation};
use crate::attachments::{AttachmentAuthorizer, AttachmentService};
use crate::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use crate::send_lock::{AfterBusy, SendLockSite as Site, SendLockWait};
use providers::{ChatResponse, ContentBlock, FinishReason, Message, Role, ToolSpec};
use runtime::{AgentInvocationContext, AgentModel, RuntimeError};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use workbench_protocol::commands::{ComposerRole, SendChat};
use workbench_protocol::ids::{ProjectId as WireProject, SubmissionId, ThreadId as WireThread};
use workbench_protocol::namespaces::ConversationCommand;
use workspace_state::{SidebarDocument, SidebarLock, SidebarStore, ThreadRecord};

/// Answers at once and keeps what the model was sent.
struct Quick(tokio::sync::mpsc::UnboundedSender<Vec<Message>>);
#[async_trait::async_trait]
impl AgentModel for Quick {
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "local/test".into()
    }
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: runtime::Role,
        messages: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        self.0.send(messages.to_vec()).unwrap();
        Ok(ChatResponse {
            message: Message {
                role: Role::Assistant,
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

/// What the send did at its lock sites, in order.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Call {
    Before(Site),
    Busy(Site),
}

type Script = Box<dyn FnMut(Call, &mut Option<Instant>) -> AfterBusy + Send>;

/// Records every call and answers through a script. The script runs on the sending thread, after
/// the call it reacts to, and may take or release the lock like any other holder.
struct Probe {
    log: Mutex<Vec<Call>>,
    script: Mutex<Script>,
}
impl Probe {
    fn new(
        script: impl FnMut(Call, &mut Option<Instant>) -> AfterBusy + Send + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            log: Mutex::default(),
            script: Mutex::new(Box::new(script)),
        })
    }
    fn calls(&self) -> Vec<Call> {
        self.log.lock().unwrap().clone()
    }
    fn answer(&self, call: Call, deadline: &mut Option<Instant>) -> AfterBusy {
        self.log.lock().unwrap().push(call);
        (self.script.lock().unwrap())(call, deadline)
    }
}
impl SendLockWait for Probe {
    fn before_attempt(&self, site: Site) {
        self.answer(Call::Before(site), &mut None);
    }
    fn after_busy(&self, site: Site, deadline: &mut Option<Instant>) -> AfterBusy {
        self.answer(Call::Busy(site), deadline)
    }
}

/// A holder that takes the lock when the script says so and gives it back when it says so.
struct Holder {
    store: SidebarStore,
    held: Option<SidebarLock>,
}
impl Holder {
    fn new(store: &SidebarStore) -> Self {
        Self {
            store: store.clone(),
            held: None,
        }
    }
    fn take(&mut self) {
        self.held = Some(self.store.lock().expect("the test is the only holder"));
    }
    fn release(&mut self) {
        self.held = None;
    }
}

struct World {
    dir: test_socket_dir::SplitDir,
    core: BootstrappedHost,
    sent_to_model: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Vec<Message>>>,
}
impl World {
    /// Project `p` with the thread `old` saved; no retention worker is running.
    async fn new() -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let store = SidebarStore::new(dir.path().join("sidebar.json"));
        let mut doc = SidebarDocument::default();
        doc.sidebar
            .add_project(workspace_state::ProjectId::new("p"), "p", dir.path())
            .unwrap();
        doc.sidebar.threads.push(ThreadRecord::new(
            workspace_state::ThreadId::new("old"),
            workspace_state::ProjectId::new("p"),
            "old",
        ));
        doc.sidebar.refresh_derived();
        store.write(&store.lock().unwrap(), &doc).unwrap();
        let (to_world, sent_to_model) = tokio::sync::mpsc::unbounded_channel();
        let core = BootstrappedHost::open_with_test_seams(
            BootstrapOptions {
                config_dir: dir.path().into(),
                project_root: dir.path().into(),
                ownership_root: dir.sockets().into(),
            },
            TestSeams {
                model: Arc::new(Quick(to_world)),
                sandbox: Arc::new(Direct),
            },
        )
        .await
        .unwrap();
        Self {
            dir,
            core,
            sent_to_model: sent_to_model.into(),
        }
    }
    fn store(&self) -> SidebarStore {
        SidebarStore::new(self.dir.path().join("sidebar.json"))
    }
    fn wait_with(&self, probe: &Arc<Probe>) {
        self.core
            .host
            .lock()
            .unwrap()
            .set_send_lock_wait_for_test(probe.clone());
    }
    fn chat(thread: &str, attachments: Vec<workbench_protocol::ids::AttachmentId>) -> SendChat {
        SendChat {
            project: WireProject::new("p").unwrap(),
            thread: WireThread::new(thread).unwrap(),
            submission_id: SubmissionId::new(format!("submission-{thread}")).unwrap(),
            composer_role: ComposerRole::Worker,
            text: "hello".into(),
            skills: vec![],
            attachments,
            model_preference: None,
            fork_seed: None,
            thread_review: None,
        }
    }
    /// One command through `handle_command` on the blocking pool, as a send reaches the host.
    async fn command(&self, command: Command) -> Result<CommandReply, WorkbenchError> {
        let host = self.core.host.clone();
        tokio::task::spawn_blocking(move || {
            host.lock()
                .unwrap()
                .handle_command(command, crate::provenance::local_desktop())
        })
        .await
        .unwrap()
    }
    async fn send(&self, send: SendChat) -> Result<CommandReply, WorkbenchError> {
        self.command(Command::Conversation(ConversationCommand::SendChat(send)))
            .await
    }
    fn upload(&self, thread: &str) -> workbench_protocol::ids::AttachmentId {
        AttachmentService::new(self.core.runtime.attachment_root().unwrap())
            .upload_bytes(
                WireProject::new("p").unwrap(),
                WireThread::new(thread).unwrap(),
                "draft".into(),
                "note.txt".into(),
                "text/plain".into(),
                b"attached",
            )
            .unwrap()
            .id
    }
    fn saved_threads(&self) -> Vec<String> {
        let store = self.store();
        let lock = store.lock().unwrap();
        store
            .read(&lock)
            .unwrap()
            .sidebar
            .threads
            .iter()
            .map(|t| t.id.to_string())
            .collect()
    }
}

fn accepted(reply: Result<CommandReply, WorkbenchError>) {
    let reply = reply.expect("the send is accepted");
    assert_eq!(reply.disposition, CommandDisposition::Accepted, "{reply:?}");
    assert!(reply.run_id.is_some(), "{reply:?}");
}

/// Waits for the model's first request and returns the attachment file it was told of.
async fn attachment_the_model_received(world: &World) -> Vec<u8> {
    let sent = world.sent_to_model.lock().await.recv().await.unwrap();
    let user = sent.iter().rfind(|m| m.role == Role::User).unwrap();
    let [ContentBlock::Text { text }] = user.content.as_slice() else {
        panic!("{user:?}")
    };
    let path: String = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    std::fs::read(path).unwrap()
}

/// Takes the lock before the first attempt of `site` and gives it back at the first `Busy`, which
/// the send really met; every other call lets the send go on.
fn held_until_first_busy(store: &SidebarStore, site: Site) -> Arc<Probe> {
    let mut holder = Holder::new(store);
    Probe::new(move |call, _| {
        match call {
            Call::Before(s) if s == site => holder.take(),
            Call::Busy(s) if s == site => holder.release(),
            _ => {}
        }
        AfterBusy::Retry
    })
}

// Given: another holder has the sidebar lock when a new thread's first send registers it
// When: it gives the lock back after the send met Busy
// Then: the same send is accepted with a run, and the thread is saved
#[tokio::test(flavor = "multi_thread")]
async fn a_send_registering_a_thread_waits_for_a_briefly_held_lock() {
    let world = World::new().await;
    let probe = held_until_first_busy(&world.store(), Site::Register);
    world.wait_with(&probe);
    accepted(world.send(World::chat("new-1", vec![])).await);
    assert_eq!(
        probe.calls(),
        [
            Call::Before(Site::Register),
            Call::Busy(Site::Register),
            Call::Before(Site::ModelChoice)
        ]
    );
    assert!(world.saved_threads().contains(&"new-1".to_owned()));
}

// Given: the same, sent as `CreateExecution` / Then: the same answer
#[tokio::test(flavor = "multi_thread")]
async fn create_execution_waits_for_a_briefly_held_lock_too() {
    let world = World::new().await;
    let probe = held_until_first_busy(&world.store(), Site::Register);
    world.wait_with(&probe);
    accepted(
        world
            .command(Command::Conversation(ConversationCommand::CreateExecution(
                World::chat("new-2", vec![]),
            )))
            .await,
    );
    assert_eq!(
        probe.calls(),
        [
            Call::Before(Site::Register),
            Call::Busy(Site::Register),
            Call::Before(Site::ModelChoice)
        ]
    );
}

// Given: a saved thread, and the lock held when the model for the send is chosen
// When: it is given back after the send met Busy / Then: the send is accepted
#[tokio::test(flavor = "multi_thread")]
async fn a_send_choosing_its_model_waits_for_a_briefly_held_lock() {
    let world = World::new().await;
    let probe = held_until_first_busy(&world.store(), Site::ModelChoice);
    world.wait_with(&probe);
    accepted(world.send(World::chat("old", vec![])).await);
    assert_eq!(
        probe.calls(),
        [
            Call::Before(Site::Register),
            Call::Before(Site::ModelChoice),
            Call::Busy(Site::ModelChoice)
        ]
    );
}

// Given: a send with an uploaded attachment, and the lock held at the archive check
// When: it is given back after the send met Busy / Then: the send is accepted and the file is sent
#[tokio::test(flavor = "multi_thread")]
async fn an_attachment_send_waits_at_the_archive_check() {
    let world = World::new().await;
    let id = world.upload("old");
    let probe = held_until_first_busy(&world.store(), Site::AttachmentArchive);
    world.wait_with(&probe);
    accepted(world.send(World::chat("old", vec![id])).await);
    assert_eq!(attachment_the_model_received(&world).await, b"attached");
    assert_eq!(
        probe.calls(),
        [
            Call::Before(Site::Register),
            Call::Before(Site::ModelChoice),
            Call::Before(Site::AttachmentArchive),
            Call::Busy(Site::AttachmentArchive),
            Call::Before(Site::AttachmentWorkspace)
        ]
    );
}

// Given: the same send, with the lock held at the workspace's attachment check / Then: accepted
#[tokio::test(flavor = "multi_thread")]
async fn an_attachment_send_waits_at_the_workspace_check() {
    let world = World::new().await;
    let id = world.upload("old");
    let probe = held_until_first_busy(&world.store(), Site::AttachmentWorkspace);
    world.wait_with(&probe);
    accepted(world.send(World::chat("old", vec![id])).await);
    assert_eq!(attachment_the_model_received(&world).await, b"attached");
    assert_eq!(
        probe.calls(),
        [
            Call::Before(Site::Register),
            Call::Before(Site::ModelChoice),
            Call::Before(Site::AttachmentArchive),
            Call::Before(Site::AttachmentWorkspace),
            Call::Busy(Site::AttachmentWorkspace)
        ]
    );
}

// Given: a send that waited at the registration, then meets the lock again at the model choice
// When: the first wait left a deadline / Then: the second site sees that deadline and, once told
// the budget is spent, the send ends in Busy asking for the same request
#[tokio::test(flavor = "multi_thread")]
async fn the_sites_of_one_send_share_one_deadline() {
    let world = World::new().await;
    let store = world.store();
    let mut holder = Holder::new(&store);
    let deadline = Instant::now();
    let seen = Arc::new(Mutex::new(None));
    let seen_by_script = seen.clone();
    let probe = Probe::new(move |call, at| match call {
        Call::Before(Site::Register | Site::ModelChoice) => {
            holder.take();
            AfterBusy::Retry
        }
        Call::Busy(Site::Register) => {
            *at = Some(deadline);
            holder.release();
            AfterBusy::Retry
        }
        Call::Busy(Site::ModelChoice) => {
            *seen_by_script.lock().unwrap() = Some(*at);
            holder.release();
            AfterBusy::Spent
        }
        _ => AfterBusy::Retry,
    });
    world.wait_with(&probe);
    let error = world.send(World::chat("new-3", vec![])).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Busy);
    assert_eq!(error.retry, RetryAdvice::SameRequest);
    assert_eq!(
        error.message,
        "the shared sidebar is being saved; send again"
    );
    assert_eq!(*seen.lock().unwrap(), Some(Some(deadline)));
}

// Given: the budget is spent at each site in turn
// When: the send meets Busy there / Then: it is Busy with SameRequest, and nothing was half done
#[tokio::test(flavor = "multi_thread")]
async fn a_spent_budget_asks_for_the_same_request_at_every_site() {
    let cases = [
        (
            Site::Register,
            "new-4",
            false,
            "the shared sidebar is being saved; send again",
        ),
        (
            Site::ModelChoice,
            "old",
            false,
            "the shared sidebar is being saved; send again",
        ),
        (
            Site::AttachmentArchive,
            "old",
            true,
            "attachment sidebar is busy; retry",
        ),
        (
            Site::AttachmentWorkspace,
            "old",
            true,
            "the shared sidebar is being saved; read it again",
        ),
    ];
    for (site, thread, attachment, message) in cases {
        let world = World::new().await;
        let store = world.store();
        let mut holder = Holder::new(&store);
        let probe = Probe::new(move |call, _| match call {
            Call::Before(s) if s == site => {
                holder.take();
                AfterBusy::Retry
            }
            Call::Busy(s) if s == site => {
                holder.release();
                AfterBusy::Spent
            }
            _ => AfterBusy::Retry,
        });
        world.wait_with(&probe);
        let attachments = if attachment {
            vec![world.upload("old")]
        } else {
            vec![]
        };
        let error = world
            .send(World::chat(thread, attachments))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Busy, "{site:?}");
        assert_eq!(error.retry, RetryAdvice::SameRequest, "{site:?}");
        assert_eq!(error.message, message, "{site:?}");
        if site == Site::Register {
            assert!(!world.saved_threads().contains(&thread.to_owned()));
        }
    }
}

// Given: the sidebar file turns out unreadable once the send registers its thread
// When: the send takes the lock (which is free) / Then: the failure is StorageUnavailable at once;
// the wait is never asked to retry
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_sidebar_is_a_storage_failure_not_a_busy_lock() {
    let world = World::new().await;
    let path = world.dir.path().join("sidebar.json");
    let probe = Probe::new(move |call, _| {
        if call == Call::Before(Site::Register) {
            std::fs::write(&path, b"{ not json").unwrap();
        }
        AfterBusy::Retry
    });
    world.wait_with(&probe);
    let error = world.send(World::chat("new-5", vec![])).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::StorageUnavailable);
    assert_eq!(error.retry, RetryAdvice::SameRequest);
    assert!(
        error.message.starts_with("workspace: "),
        "{}",
        error.message
    );
    assert_eq!(probe.calls(), [Call::Before(Site::Register)]);
}

// Given: the lock file of the attachment check cannot be opened
// When: the check runs for a user's send and for a caller without a wait
// Then: the send is told storage is unavailable, without a retry; the other caller still gets the
// Busy it always got, and never touches the wait
#[tokio::test(flavor = "multi_thread")]
async fn an_attachment_check_that_cannot_lock_is_unavailable_only_for_a_send() {
    let world = World::new().await;
    let authorizer = AttachmentAuthorizer {
        runtime: world.core.runtime.clone(),
        sidebar: Some(world.dir.path().join("missing").join("sidebar.json")),
    };
    let probe = Probe::new(|_, _| AfterBusy::Retry);
    let budget = crate::send_lock::SendLockBudget::new(probe.as_ref());
    let error = authorizer
        .check_uploaded_send("old", Some(&budget))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::StorageUnavailable);
    assert_eq!(probe.calls(), [Call::Before(Site::AttachmentArchive)]);
    let error = authorizer.check_uploaded_send("old", None).unwrap_err();
    assert_eq!(error.code, ErrorCode::Busy);
    assert_eq!(error.retry, RetryAdvice::Never);
    assert_eq!(error.message, "attachment sidebar is busy; retry");
    assert_eq!(probe.calls().len(), 1, "no wait without a budget");
}

// Given: the sidebar lock is held and no send is involved
// When: the callers that never get a budget ask for it
// Then: each is Busy at once and none consults the wait
#[tokio::test(flavor = "multi_thread")]
async fn callers_other_than_a_user_send_are_still_turned_away_at_once() {
    let world = World::new().await;
    let probe = Probe::new(|_, _| AfterBusy::Retry);
    world.wait_with(&probe);
    let held = world.store().lock().unwrap();
    let send = World::chat("new-6", vec![]);
    let host = world.core.host.lock().unwrap();
    let error = host.reserve_new_chat_thread(&send).unwrap_err();
    assert_eq!(
        (error.code, error.retry),
        (ErrorCode::Busy, RetryAdvice::SameRequest)
    );
    let wire_project = WireProject::new("p").unwrap();
    let wire_thread = WireThread::new("new-7").unwrap();
    let error = host
        .areas
        .workspace
        .register_thread(&NewThread {
            project: &wire_project,
            thread: &wire_thread,
            title_hint: "new",
            title_by_model: false,
            project_root: None,
            orchestrator: false,
            fork: None,
            review: ReviewCreation::ProjectDefault,
            begun: false,
            lock_budget: None,
        })
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Busy);
    let error = host
        .areas
        .workspace
        .query(&workbench_protocol::namespaces::WorkspaceQuery::ListFamilies(Default::default()))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Busy);
    drop(host);
    let authorizer = AttachmentAuthorizer {
        runtime: world.core.runtime.clone(),
        sidebar: Some(world.dir.path().join("sidebar.json")),
    };
    let error = authorizer.check("old").unwrap_err();
    assert_eq!(error.code, ErrorCode::Busy);
    assert_eq!(error.retry, RetryAdvice::Never);
    assert_eq!(probe.calls(), [], "none of them consulted the wait");
    drop(held);
}

// Given: a local (in-process) send with an uploaded attachment, which carries no budget
// When: the sidebar lock is held at its attachment check
// Then: it is rejected as unavailable, as it always was, not as Busy
#[tokio::test(flavor = "multi_thread")]
async fn a_send_without_a_budget_keeps_the_old_attachment_answer() {
    let world = World::new().await;
    let id = world.upload("old");
    let input = {
        let mut host = world.core.host.lock().unwrap();
        host.chat_input(&World::chat("old", vec![id])).unwrap()
    };
    let held = world.store().lock().unwrap();
    let events = {
        let mut host = world.core.host.lock().unwrap();
        host.submit_local(
            HostCommand::SendChat(input),
            &crate::provenance::local_desktop(),
        )
    };
    drop(held);
    assert!(
        matches!(
            events.as_slice(),
            [HostEvent::ChatRejected {
                kind: RejectKind::Unavailable,
                ..
            }]
        ),
        "{events:?}"
    );
}
