//! The core is the writer of the workspace (PR 09), through the production
//! `BootstrappedHost`: a conversation the core creates is listed in the sidebar
//! and can be renamed, pinned and archived; a registered or renamed project is
//! listed under the saved name and can start conversations; what a user granted
//! survives a restart. Only the model is scripted.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolSpec};
use runtime::{AgentInvocationContext, AgentModel, Role, RuntimeError};
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_host::provenance::local_desktop;
use workbench_protocol::commands::{Command, CommandResult, ComposerRole, SendChat, ThreadTarget};
use workbench_protocol::ids::{ProjectId, SessionId, SubmissionId, ThreadId};
use workbench_protocol::namespaces::workspace::*;
use workbench_protocol::namespaces::{
    ConversationCommand, WorkspaceCommand, WorkspaceQuery, WorkspaceReply,
};
use workbench_protocol::queries::{PageRequest, Query, QueryReply};
use workspace_state::{
    ProjectId as StateProject, SidebarDocument, SidebarStore, ThreadId as StateThread, ThreadRecord,
};

struct Idle;

#[async_trait::async_trait]
impl AgentModel for Idle {
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        Ok(ChatResponse {
            usage_reported: true,
            message: Message {
                role: providers::Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "idle".into(),
                }],
            },
            usage: Default::default(),
            finish_reason: FinishReason::Stop,
        })
    }
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "core-workspace".into()
    }
}

struct Unisolated;

impl runtime::SandboxFactory for Unisolated {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        _: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

struct World {
    dir: test_socket_dir::SplitDir,
    root: PathBuf,
    core: BootstrappedHost,
}

fn options(root: &Path, sockets: &Path) -> BootstrapOptions {
    BootstrapOptions {
        config_dir: root.join("config"),
        project_root: root.join("repo"),
        ownership_root: sockets.to_path_buf(),
    }
}

async fn open(root: &Path, sockets: &Path) -> BootstrappedHost {
    open_with(root, sockets, Arc::new(Idle)).await
}

async fn open_with(root: &Path, sockets: &Path, model: Arc<dyn AgentModel>) -> BootstrappedHost {
    BootstrappedHost::open_with_test_seams(
        options(root, sockets),
        TestSeams {
            model,
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap()
}

/// A sidebar that lists project `p` at `repo`, with the threads named.
async fn world(threads: &[&str]) -> World {
    world_with(threads, Arc::new(Idle)).await
}

/// [`world`] with another model.
async fn world_with(threads: &[&str], model: Arc<dyn AgentModel>) -> World {
    world_marked(threads, &[], model).await
}

/// [`world_with`] where the named threads are saved as placeholders.
async fn world_placeholders(placeholders: &[&str], model: Arc<dyn AgentModel>) -> World {
    world_marked(&[], placeholders, model).await
}

async fn world_marked(
    threads: &[&str],
    placeholders: &[&str],
    model: Arc<dyn AgentModel>,
) -> World {
    let dir = test_socket_dir::SplitDir::new();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("repo")).unwrap();
    std::fs::create_dir_all(root.join("config")).unwrap();
    let repo = root.join("repo");
    let store = SidebarStore::new(root.join("config/sidebar.json"));
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(StateProject::new("p"), "Saved repo", &repo)
        .unwrap();
    for id in threads.iter().chain(placeholders) {
        let mut record = ThreadRecord::new(StateThread::new(*id), StateProject::new("p"), *id);
        record.title_is_placeholder = placeholders.contains(id);
        document.sidebar.threads.push(record);
    }
    document.sidebar.refresh_derived();
    {
        let lock = store.lock().unwrap();
        store.write(&lock, &document).unwrap();
    }
    let core = open_with(&root, dir.sockets(), model).await;
    World { dir, root, core }
}

impl World {
    fn command(&self, command: WorkspaceCommand) -> WorkspaceResult {
        let reply = self
            .core
            .host
            .lock()
            .unwrap()
            .handle_command(Command::Workspace(command), local_desktop())
            .unwrap();
        match *reply.result.unwrap() {
            CommandResult::Workspace(result) => result,
            other => panic!("{other:?}"),
        }
    }

    fn applied(&self, command: WorkspaceCommand) -> Applied {
        match self.command(command) {
            WorkspaceResult::Applied(applied) => applied,
            WorkspaceResult::Rejected(rejection) => panic!("rejected: {rejection:?}"),
        }
    }

    fn query(&self, query: WorkspaceQuery) -> WorkspaceReply {
        match self
            .core
            .host
            .lock()
            .unwrap()
            .handle_query(
                &SessionId::new("test").unwrap(),
                &Query::Workspace(query),
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap()
        {
            QueryReply::Workspace(reply) => reply,
            other => panic!("{other:?}"),
        }
    }

    fn detail(&self, thread: &str) -> ThreadDetail {
        match self.query(WorkspaceQuery::GetThreadDetail(ThreadTarget {
            thread: ThreadId::new(thread).unwrap(),
        })) {
            WorkspaceReply::ThreadDetail(detail) => *detail,
            other => panic!("{other:?}"),
        }
    }

    fn families(&self) -> Vec<FamilyView> {
        match self.query(WorkspaceQuery::ListFamilies(PageRequest::default())) {
            WorkspaceReply::Families(page) => page.items,
            other => panic!("{other:?}"),
        }
    }

    fn projects(&self) -> Vec<(String, String)> {
        match self.query(WorkspaceQuery::ListProjects(PageRequest::default())) {
            WorkspaceReply::Projects(page) => page
                .items
                .into_iter()
                .map(|p| (p.id.as_str().to_owned(), p.display_name))
                .collect(),
            other => panic!("{other:?}"),
        }
    }

    fn start_conversation(&self, project: &str, thread: &str, text: &str) {
        self.send_chat(project, thread, ComposerRole::Worker, text);
    }

    fn send_chat(
        &self,
        project: &str,
        thread: &str,
        role: ComposerRole,
        text: &str,
    ) -> runtime::RunId {
        let send = SendChat {
            project: ProjectId::new(project).unwrap(),
            thread: ThreadId::new(thread).unwrap(),
            submission_id: SubmissionId::new(format!("sub-{thread}-{}", text.len())).unwrap(),
            composer_role: role,
            text: text.into(),
            skills: vec![],
            attachments: vec![],
            model_preference: None,
            fork_seed: None,
            thread_review: None,
        };
        let mut host = self.core.host.lock().unwrap();
        host.reserve_new_chat_thread(&send).unwrap();
        host.handle_command(
            Command::Conversation(ConversationCommand::SendChat(send)),
            local_desktop(),
        )
        .unwrap()
        .run_id
        .unwrap()
        .as_str()
        .parse()
        .unwrap()
    }

    fn saved(&self) -> SidebarDocument {
        SidebarStore::new(self.root.join("config/sidebar.json"))
            .read_unlocked()
            .unwrap()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_the_core_creates_can_be_renamed_pinned_and_archived() {
    let mut w = world(&[]).await;
    w.start_conversation("p", "fresh", "Plan the release\nwith details");

    // Listed in the file the other clients read, under the first line.
    assert!(
        w.saved()
            .sidebar
            .threads
            .iter()
            .any(|t| t.id.to_string() == "fresh" && t.title == "Plan the release")
    );
    let detail = w.detail("fresh");
    assert_eq!(detail.title, "Plan the release");
    let family = w
        .families()
        .into_iter()
        .find(|f| f.key.as_str() == "fresh")
        .expect("the new conversation is a family");

    w.applied(WorkspaceCommand::RenameThread(RenameThread {
        thread: ThreadId::new("fresh").unwrap(),
        title: "Release plan".into(),
        expected_revision: detail.revision,
    }));
    w.applied(WorkspaceCommand::SetFamilyPinned(SetFamilyPinned {
        thread: ThreadId::new("fresh").unwrap(),
        pinned: true,
        expected_family: FamilyIdentity {
            key: family.key.clone(),
            membership_epoch: family.membership_epoch,
        },
        expected_revision: family.pin_revision,
    }));
    w.applied(WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
        thread: ThreadId::new("fresh").unwrap(),
        archived: true,
        expected_family: FamilyIdentity {
            key: family.key.clone(),
            membership_epoch: family.membership_epoch,
        },
        expected_revision: family.archive_revision,
    }));
    let detail = w.detail("fresh");
    assert_eq!(detail.title, "Release plan");
    // Archiving the pinned conversation dropped its pin: the two exclude each other.
    assert!(detail.archived && !detail.pinned);

    // A follow-up message does not list the thread twice.
    w.start_conversation("p", "fresh", "and more");
    assert_eq!(
        w.saved()
            .sidebar
            .threads
            .iter()
            .filter(|t| t.id.to_string() == "fresh")
            .count(),
        1
    );
    w.core.shutdown().await.unwrap();
    drop(w.dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_registered_project_is_listed_under_its_saved_name_and_starts_conversations() {
    let mut w = world(&[]).await;
    let second = w.root.join("second");
    std::fs::create_dir_all(&second).unwrap();
    let done = w.applied(WorkspaceCommand::RegisterProject(RegisterProject {
        name: "Second project".into(),
        path: second.to_string_lossy().into_owned(),
    }));
    let project = done.project.expect("the registration names the project");

    // Listed, under the saved name rather than the id.
    let projects = w.projects();
    assert!(
        projects.contains(&(project.as_str().to_owned(), "Second project".to_owned())),
        "{projects:?}"
    );
    assert!(projects.contains(&("p".to_owned(), "Saved repo".to_owned())));

    // A conversation can start in it at once, and is listed under it.
    w.start_conversation(project.as_str(), "in-second", "hello");
    assert_eq!(w.detail("in-second").project, project);

    // A rename reaches the project list.
    let access = match w.query(WorkspaceQuery::GetProjectAccess(ProjectTarget {
        project: project.clone(),
    })) {
        WorkspaceReply::ProjectAccess(view) => *view,
        other => panic!("{other:?}"),
    };
    w.applied(WorkspaceCommand::RenameProject(RenameProject {
        project: project.clone(),
        name: "Renamed".into(),
        expected_revision: access.revision,
    }));
    assert!(
        w.projects()
            .contains(&(project.as_str().to_owned(), "Renamed".to_owned()))
    );
    w.core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_user_granted_is_declared_again_after_the_core_restarts() {
    let mut w = world(&["t1"]).await;
    let extra = w.root.join("reference");
    std::fs::create_dir_all(&extra).unwrap();
    let detail = w.detail("t1");
    w.applied(WorkspaceCommand::SetThreadExtraReadDirs(
        SetThreadExtraReadDirs {
            thread: ThreadId::new("t1").unwrap(),
            dirs: vec![extra.to_string_lossy().into_owned()],
            expected_revision: detail.revision,
        },
    ));
    assert_eq!(
        w.core.runtime.thread_read_only_directories("t1"),
        vec![extra.canonicalize().unwrap()]
    );
    w.core.shutdown().await.unwrap();
    drop(w.core);

    let mut again = open(&w.root, w.dir.sockets()).await;
    assert_eq!(
        again.runtime.thread_read_only_directories("t1"),
        vec![extra.canonicalize().unwrap()],
        "the saved read-only directory is declared before any run starts"
    );
    again.shutdown().await.unwrap();
}

/// Answers a title request with `answer` and any other request with "idle",
/// remembering both so a test can see what each was asked. It defines the
/// `quick` category when `configured`; a title request waits for `release`
/// when a test holds it back, after saying it `entered`.
struct Titler {
    answer: &'static str,
    configured: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    release: Option<tokio::sync::Notify>,
    titles: std::sync::Mutex<Vec<(Option<String>, bool, String)>>,
    title_runs: std::sync::Mutex<Vec<String>>,
    conversations: std::sync::Mutex<Vec<String>>,
}

impl Titler {
    fn new(answer: &'static str, configured: bool, held: bool) -> Arc<Self> {
        Arc::new(Self {
            answer,
            configured: configured.into(),
            entered: Default::default(),
            release: held.then(Default::default),
            titles: Default::default(),
            title_runs: Default::default(),
            conversations: Default::default(),
        })
    }
}

fn text_of(messages: &[Message]) -> String {
    format!("{messages:?}")
}

#[async_trait::async_trait]
impl AgentModel for Titler {
    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        let answer = if invocation.purpose == event_bus::RequestPurpose::Title {
            self.titles.lock().unwrap().push((
                invocation.category.clone(),
                matches!(role, Role::Worker),
                text_of(messages),
            ));
            self.title_runs
                .lock()
                .unwrap()
                .push(invocation.run_id.clone());
            self.entered.notify_one();
            if let Some(release) = &self.release {
                release.notified().await;
            }
            self.answer
        } else {
            self.conversations.lock().unwrap().push(text_of(messages));
            "idle"
        };
        Ok(ChatResponse {
            usage_reported: true,
            message: Message {
                role: providers::Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: answer.into(),
                }],
            },
            usage: Default::default(),
            finish_reason: FinishReason::Stop,
        })
    }
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "core-workspace-titler".into()
    }
    fn category_configured(&self, role: Role, category: &str) -> bool {
        self.configured.load(std::sync::atomic::Ordering::SeqCst)
            && matches!(role, Role::Worker)
            && category == "quick"
    }
}

fn thread_record(w: &World, thread: &str) -> ThreadRecord {
    w.saved()
        .sidebar
        .threads
        .into_iter()
        .find(|t| t.id.to_string() == thread)
        .unwrap()
}

// Given: a core whose applied model defines `quick`, and a new conversation
// When: its first message is accepted, then a follow-up is sent
// Then: the quick Worker is asked once, in a request of its own, and its title
//       replaces the first line; the conversation never carried the request
#[tokio::test(flavor = "multi_thread")]
async fn the_quick_model_titles_a_new_conversation_after_its_first_message() {
    let titler = Titler::new("Release planning", true, true);
    let mut w = world_with(&[], titler.clone()).await;
    let mut events = w
        .core
        .host
        .lock()
        .unwrap()
        .projection()
        .subscribe_with_snapshot(&workbench_protocol::events::Subscribe {
            scope: workbench_protocol::events::SubscriptionScope::All,
            after: None,
        })
        .unwrap();

    w.start_conversation("p", "fresh", "Plan the release\nwith details");
    titler.entered.notified().await;
    assert!(thread_record(&w, "fresh").title_is_placeholder);
    titler.release.as_ref().unwrap().notify_one();
    loop {
        let envelope = events.recv().await.expect("the subscription is open");
        if matches!(
            envelope.event,
            workbench_protocol::events::UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged { .. })
        ) && thread_record(&w, "fresh").title == "Release planning"
        {
            break;
        }
    }
    assert!(!thread_record(&w, "fresh").title_is_placeholder);

    w.start_conversation("p", "fresh", "and more");
    w.core.shutdown().await.unwrap();

    let titles = titler.titles.lock().unwrap();
    assert_eq!(titles.len(), 1, "{titles:?}");
    let (category, worker, request) = &titles[0];
    assert_eq!(category.as_deref(), Some("quick"));
    assert!(worker);
    assert!(request.contains("Plan the release"));
    assert!(
        titler
            .conversations
            .lock()
            .unwrap()
            .iter()
            .all(|sent| !sent.contains("concise thread title")),
        "the title request must not reach the conversation"
    );
}

// Given: a title request that is still waiting for its answer
// When: the user renames the thread, and only then is the answer given
// Then: the rename stands
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_made_while_the_title_is_generated_is_kept() {
    let titler = Titler::new("Generated title", true, true);
    let mut w = world_with(&[], titler.clone()).await;
    let work = w.core.area_work_notify();

    w.start_conversation("p", "fresh", "Plan the release");
    titler.entered.notified().await;
    let detail = w.detail("fresh");
    w.applied(WorkspaceCommand::RenameThread(RenameThread {
        thread: ThreadId::new("fresh").unwrap(),
        title: "My own name".into(),
        expected_revision: detail.revision,
    }));
    titler.release.as_ref().unwrap().notify_one();
    work.notified().await;

    let record = thread_record(&w, "fresh");
    assert_eq!(
        (record.title.as_str(), record.title_is_placeholder),
        ("My own name", false)
    );
    w.core.shutdown().await.unwrap();
}

// Given: a thread saved as a placeholder, as after a first message that was
//        refused and a core that restarted
// When: a message of it is accepted
// Then: it is titled, though this core never registered it
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_placeholder_is_titled_by_the_next_accepted_message() {
    let titler = Titler::new("Release planning", true, true);
    let mut w = world_placeholders(&["fresh"], titler.clone()).await;
    let work = w.core.area_work_notify();

    w.start_conversation("p", "fresh", "Plan the release");
    titler.entered.notified().await;
    titler.release.as_ref().unwrap().notify_one();
    work.notified().await;

    assert_eq!(thread_record(&w, "fresh").title, "Release planning");
    w.core.shutdown().await.unwrap();
}

// Given: an applied model without the `quick` category
// When: a conversation starts
// Then: no model is ever asked for a title and the first line stays
#[tokio::test(flavor = "multi_thread")]
async fn without_a_quick_category_the_first_line_stays_the_title() {
    let titler = Titler::new("Never used", false, false);
    let mut w = world_with(&[], titler.clone()).await;

    w.start_conversation("p", "fresh", "Plan the release");

    assert_eq!(thread_record(&w, "fresh").title, "Plan the release");
    assert!(titler.titles.lock().unwrap().is_empty());
    w.core.shutdown().await.unwrap();
}

// Given: a thread reserved while the applied model had no `quick`, its first
//        message refused, and `quick` defined by the time a message is accepted
// When: that message is accepted
// Then: it is the first, and titles the thread
#[tokio::test(flavor = "multi_thread")]
async fn a_message_accepted_after_quick_appears_titles_a_reserved_thread() {
    let titler = Titler::new("Release planning", false, true);
    let mut w = world_placeholders(&["fresh"], titler.clone()).await;
    let work = w.core.area_work_notify();
    titler
        .configured
        .store(true, std::sync::atomic::Ordering::SeqCst);

    w.start_conversation("p", "fresh", "Plan the release");
    titler.entered.notified().await;
    titler.release.as_ref().unwrap().notify_one();
    work.notified().await;

    assert_eq!(thread_record(&w, "fresh").title, "Release planning");
    w.core.shutdown().await.unwrap();
}

// Given: a conversation whose first message was accepted while its title was
//        still being generated, and a core that stopped then
// When: the core restarts and the conversation continues
// Then: the follow-up begins nothing: no title is asked for, the first line stays
#[tokio::test(flavor = "multi_thread")]
async fn a_follow_up_after_a_restart_does_not_title_the_conversation() {
    let first = Titler::new("Release planning", true, true);
    let w = world_with(&[], first.clone()).await;
    let mut runs = w.core.runtime.event_bus().subscribe();
    w.start_conversation("p", "fresh", "Plan the release");
    first.entered.notified().await;
    loop {
        let event = runs.recv().await.unwrap();
        if matches!(
            event.kind,
            event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                to: event_bus::AgentRunPhase::Waiting,
                ..
            })
        ) {
            break;
        }
    }
    let World {
        dir,
        root,
        mut core,
    } = w;
    core.shutdown().await.unwrap();
    drop(core);

    let second = Titler::new("From the follow-up", true, false);
    let core = open_with(&root, dir.sockets(), second.clone()).await;
    let mut w = World { dir, root, core };
    let mut runs = w.core.runtime.event_bus().subscribe();
    w.start_conversation("p", "fresh", "and more");
    // The follow-up is answered before the core stops, so a title task it wrongly
    // started has been given the chance to ask.
    loop {
        let event = runs.recv().await.unwrap();
        if matches!(
            event.kind,
            event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                to: event_bus::AgentRunPhase::Waiting,
                ..
            })
        ) {
            break;
        }
    }
    w.core.shutdown().await.unwrap();

    assert!(second.titles.lock().unwrap().is_empty());
    assert_eq!(thread_record(&w, "fresh").title, "Plan the release");
}

const LANE_OBJECTIVE: &str = "Make the lane list readable by summarizing the long objective of \
    every lane that a lead opens, so the sidebar tree never has to cut it\n\
    Keep the first line until the answer arrives";

fn lane_brief(objective: &str) -> event_bus::LaneBrief {
    serde_json::from_value(serde_json::json!({
        "objective": objective, "inputs": [], "deliverables": ["patch"],
        "acceptance_criteria": ["review"], "constraints": [], "workspace": {},
        "report_policy": "attached"
    }))
    .unwrap()
}

async fn until_waiting(events: &mut event_bus::EventReceiver, run: runtime::RunId) {
    loop {
        let event = events.recv().await.unwrap();
        if matches!(
            event.kind,
            event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                run_id,
                to: event_bus::AgentRunPhase::Waiting,
                ..
            }) if run_id == run.to_string()
        ) {
            break;
        }
    }
}

/// A lead that is idle. Its own message was accepted while `quick` was not defined, so that
/// only its lanes are titled; `quick` is defined from here on when `quick` says so.
async fn idle_lead(w: &World, titler: &Titler, quick: bool) -> runtime::RunId {
    let mut events = w.core.runtime.event_bus().subscribe();
    let lead = w.send_chat("p", "lead", ComposerRole::Orchestrator, "Lead the work");
    until_waiting(&mut events, lead).await;
    titler
        .configured
        .store(quick, std::sync::atomic::Ordering::SeqCst);
    lead
}

// Given: an idle lead of a project whose applied model defines `quick`
// When: it opens a lane, and the title is answered after the lane itself is idle
// Then: the quick Worker is asked once about the objective, and its title reaches
//       the sidebar and the subscribers without any further input
#[tokio::test(flavor = "multi_thread")]
async fn the_quick_model_titles_a_lane_from_its_objective() {
    let titler = Titler::new("Readable lane titles", false, true);
    let mut w = world_with(&[], titler.clone()).await;
    let lead = idle_lead(&w, &titler, true).await;
    let mut runs = w.core.runtime.event_bus().subscribe();
    let mut events = w
        .core
        .host
        .lock()
        .unwrap()
        .projection()
        .subscribe_with_snapshot(&workbench_protocol::events::Subscribe {
            scope: workbench_protocol::events::SubscriptionScope::All,
            after: None,
        })
        .unwrap();

    let lane = w
        .core
        .runtime
        .open_lane(lead, "title-lane", lane_brief(LANE_OBJECTIVE))
        .unwrap();
    titler.entered.notified().await;
    w.families();
    let record = thread_record(&w, &lane.thread_id);
    assert_eq!(
        (record.title, record.title_is_placeholder),
        (runtime::thread_title::fallback_title(LANE_OBJECTIVE), true)
    );
    until_waiting(&mut runs, lane.root_run_id).await;
    titler.release.as_ref().unwrap().notify_one();
    loop {
        let envelope = events.recv().await.expect("the subscription is open");
        if matches!(
            &envelope.event,
            workbench_protocol::events::UiEvent::Workspace(WorkspaceEvent::ThreadChanged {
                thread,
            }) if thread.id.as_str() == lane.thread_id && thread.title == "Readable lane titles"
        ) {
            break;
        }
    }
    let record = thread_record(&w, &lane.thread_id);
    assert_eq!(
        (record.title.as_str(), record.title_is_placeholder),
        ("Readable lane titles", false)
    );
    w.core.shutdown().await.unwrap();

    let titles = titler.titles.lock().unwrap();
    assert_eq!(titles.len(), 1, "{titles:?}");
    let (category, worker, request) = &titles[0];
    assert_eq!(category.as_deref(), Some("quick"));
    assert!(worker);
    assert!(request.contains("Keep the first line until the answer arrives"));
    assert_eq!(
        *titler.title_runs.lock().unwrap(),
        [format!("auto-title:{}", lane.thread_id)]
    );
    assert!(
        titler
            .conversations
            .lock()
            .unwrap()
            .iter()
            .all(|sent| !sent.contains("concise thread title")),
        "the title request must not reach a conversation"
    );
}

// Given: a lane title request that is still waiting for its answer
// When: the user renames the lane, and only then is the answer given
// Then: the rename stands
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_made_while_a_lane_title_is_generated_is_kept() {
    let titler = Titler::new("Generated title", false, true);
    let mut w = world_with(&[], titler.clone()).await;
    let lead = idle_lead(&w, &titler, true).await;
    let work = w.core.area_work_notify();

    let lane = w
        .core
        .runtime
        .open_lane(lead, "title-lane", lane_brief(LANE_OBJECTIVE))
        .unwrap();
    titler.entered.notified().await;
    let detail = w.detail(&lane.thread_id);
    w.applied(WorkspaceCommand::RenameThread(RenameThread {
        thread: ThreadId::new(&lane.thread_id).unwrap(),
        title: "My own name".into(),
        expected_revision: detail.revision,
    }));
    titler.release.as_ref().unwrap().notify_one();
    work.notified().await;

    let record = thread_record(&w, &lane.thread_id);
    assert_eq!(
        (record.title.as_str(), record.title_is_placeholder),
        ("My own name", false)
    );
    w.core.shutdown().await.unwrap();
}

// Given: an applied model without the `quick` category
// When: a lane is opened
// Then: no model is asked for a title and the first line stays
#[tokio::test(flavor = "multi_thread")]
async fn without_a_quick_category_a_lane_keeps_its_first_line_title() {
    let titler = Titler::new("Never used", false, false);
    let mut w = world_with(&[], titler.clone()).await;
    let lead = idle_lead(&w, &titler, false).await;
    let work = w.core.area_work_notify();

    let lane = w
        .core
        .runtime
        .open_lane(lead, "title-lane", lane_brief(LANE_OBJECTIVE))
        .unwrap();
    work.notified().await;
    w.families();

    assert_eq!(
        thread_record(&w, &lane.thread_id).title,
        runtime::thread_title::fallback_title(LANE_OBJECTIVE)
    );
    w.core.shutdown().await.unwrap();
    assert!(titler.titles.lock().unwrap().is_empty());
}

// Given: a quick model that answers with two lines
// When: a lane is opened
// Then: the first line of the objective stays and the title is settled
#[tokio::test(flavor = "multi_thread")]
async fn an_unusable_lane_title_answer_keeps_the_first_line() {
    let titler = Titler::new("two\nlines", false, false);
    let mut w = world_with(&[], titler.clone()).await;
    let lead = idle_lead(&w, &titler, true).await;
    let work = w.core.area_work_notify();

    let lane = w
        .core
        .runtime
        .open_lane(lead, "title-lane", lane_brief(LANE_OBJECTIVE))
        .unwrap();
    work.notified().await;

    let record = thread_record(&w, &lane.thread_id);
    assert_eq!(
        (record.title, record.title_is_placeholder),
        (runtime::thread_title::fallback_title(LANE_OBJECTIVE), false)
    );
    assert_eq!(titler.titles.lock().unwrap().len(), 1);
    w.core.shutdown().await.unwrap();
}

// Given: a titled lane that the user renamed afterwards
// When: the lead opens it again with the same creation key
// Then: it is the same lane, nothing more is asked and the rename stands
#[tokio::test(flavor = "multi_thread")]
async fn a_creation_key_retry_keeps_the_lane_title_and_asks_nothing() {
    let titler = Titler::new("Readable lane titles", false, true);
    let mut w = world_with(&[], titler.clone()).await;
    let lead = idle_lead(&w, &titler, true).await;
    let work = w.core.area_work_notify();

    let lane = w
        .core
        .runtime
        .open_lane(lead, "title-lane", lane_brief(LANE_OBJECTIVE))
        .unwrap();
    titler.entered.notified().await;
    titler.release.as_ref().unwrap().notify_one();
    work.notified().await;
    let detail = w.detail(&lane.thread_id);
    assert_eq!(detail.title, "Readable lane titles");
    w.applied(WorkspaceCommand::RenameThread(RenameThread {
        thread: ThreadId::new(&lane.thread_id).unwrap(),
        title: "My own name".into(),
        expected_revision: detail.revision,
    }));

    let retried = w
        .core
        .runtime
        .open_lane(lead, "title-lane", lane_brief(LANE_OBJECTIVE))
        .unwrap();
    assert!(!retried.created);
    assert_eq!(retried.thread_id, lane.thread_id);
    w.core.shutdown().await.unwrap();

    assert_eq!(titler.titles.lock().unwrap().len(), 1);
    assert_eq!(thread_record(&w, &lane.thread_id).title, "My own name");
}

impl World {
    fn layout(&self) -> ProjectLayoutView {
        match self.query(WorkspaceQuery::GetProjectLayout {}) {
            WorkspaceReply::ProjectLayout(view) => *view,
            other => panic!("{other:?}"),
        }
    }

    async fn restart(self) -> World {
        let World {
            dir,
            root,
            mut core,
        } = self;
        core.shutdown().await.unwrap();
        drop(core);
        let core = open(&root, dir.sockets()).await;
        World { dir, root, core }
    }
}

fn listed_ids(ids: &[ProjectId]) -> Vec<&str> {
    ids.iter().map(ProjectId::as_str).collect()
}

// E2E-1
// Given: a core launched in a directory the sidebar does not list, so its project is
//        only known to the core
// When: that project is moved into a category, and the core restarts in the same directory
// Then: it is still in the category, and was never registered
#[tokio::test(flavor = "multi_thread")]
async fn a_launch_project_moved_into_a_category_stays_there_after_a_restart() {
    let w = world(&[]).await;
    // The world lists its own project at the launch directory; move the sidebar's
    // project elsewhere, so that the launch directory has no project of its own.
    let other = w.root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let store = SidebarStore::new(w.root.join("config/sidebar.json"));
    let mut document = w.saved();
    document.sidebar.projects[0].repo_root = other.canonicalize().unwrap();
    store.write(&store.lock().unwrap(), &document).unwrap();
    let World {
        dir,
        root,
        mut core,
    } = w;
    core.shutdown().await.unwrap();
    drop(core);
    let core = open(&root, dir.sockets()).await;
    let w = World { dir, root, core };

    let launch = w
        .projects()
        .into_iter()
        .map(|(id, _)| id)
        .find(|id| id.starts_with("core-"))
        .expect("the launch project is listed");
    let seen = w.layout();
    assert!(listed_ids(&seen.uncategorized).contains(&launch.as_str()));
    w.applied(WorkspaceCommand::SetProjectLayout(SetProjectLayout {
        uncategorized: vec![ProjectId::new("p").unwrap()],
        categories: vec![ProjectCategoryInput {
            id: None,
            name: "Work".into(),
            projects: vec![ProjectId::new(&launch).unwrap()],
        }],
        expected_revision: seen.revision,
    }));

    let mut w = w.restart().await;
    let view = w.layout();
    assert_eq!(listed_ids(&view.uncategorized), ["p"]);
    assert_eq!(view.categories.len(), 1);
    assert_eq!(view.categories[0].name, "Work");
    assert_eq!(listed_ids(&view.categories[0].projects), [launch.as_str()]);
    assert!(
        w.saved()
            .sidebar
            .projects
            .iter()
            .all(|project| project.id.to_string() != launch),
        "placing a project does not register it"
    );
    w.core.shutdown().await.unwrap();
}

// E2E-2
// Given: projects that were never ordered by hand
// When: a project that sorts first by name is registered, and the core restarts
// Then: it is listed last, before and after the restart
#[tokio::test(flavor = "multi_thread")]
async fn a_project_registered_before_any_manual_edit_stays_last_after_a_restart() {
    let w = world(&[]).await;
    let second = w.root.join("Alpha");
    std::fs::create_dir_all(&second).unwrap();
    let done = w.applied(WorkspaceCommand::RegisterProject(RegisterProject {
        name: "Alpha".into(),
        path: second.to_string_lossy().into_owned(),
    }));
    let alpha = done.project.expect("the registration names the project");
    // The existing project is saved as "Saved repo".
    assert_eq!(listed_ids(&w.layout().uncategorized), ["p", alpha.as_str()]);

    let mut w = w.restart().await;
    assert_eq!(listed_ids(&w.layout().uncategorized), ["p", alpha.as_str()]);
    w.core.shutdown().await.unwrap();
}
