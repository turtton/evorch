//! The core is the writer of the shared sidebar (PR 09): stale revisions,
//! tombstones, concurrent clients, a lock held by another process, a desktop
//! that still saves the file, a failed save and a thread that must not come
//! back. The entry is `WorkspaceArea::with_store`, over an explicit file.

use crate::common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::TempDir;
use workbench_host::areas::workspace::WorkspaceArea;
use workbench_host::provenance::local_desktop;
use workbench_protocol::commands::{CommandReply, CommandResult, ThreadTarget};
use workbench_protocol::envelope::Provenance;
use workbench_protocol::events::{Subscribe, SubscriptionScope, UiEvent};
use workbench_protocol::ids::{ProjectId as WireProject, RunId, ThreadId as WireThread};
use workbench_protocol::namespaces::workspace::*;
use workbench_protocol::namespaces::{WorkspaceEvent, WorkspaceQuery, WorkspaceReply};
use workbench_protocol::queries::PageRequest;
use workbench_protocol::wire::Revision;
use workspace_state::{
    ForkPoint, LineageKind, ProjectId, SidebarDocument, SidebarStore, ThreadId, ThreadLineage,
    ThreadRecord,
};

struct Fixture {
    _base: TempDir,
    root: PathBuf,
    config: PathBuf,
    store: SidebarStore,
    deleted: Arc<std::sync::Mutex<Vec<String>>>,
    area: WorkspaceArea,
}

fn thread(id: &str) -> ThreadRecord {
    ThreadRecord::new(ThreadId::new(id), ProjectId::new("p1"), id)
}

fn fork_of(id: &str, parent: &str) -> ThreadRecord {
    let mut record = thread(id);
    record.parent_thread_id = Some(ThreadId::new(parent));
    record.lineage = Some(ThreadLineage {
        kind: LineageKind::Fork,
        point: Some(ForkPoint {
            run_id: "run-1".into(),
            context_len: 2,
        }),
    });
    record
}

fn fixture(threads: Vec<ThreadRecord>) -> Fixture {
    let base = tempfile::tempdir().unwrap();
    let root = base.path().join("repo");
    let config = base.path().join("config");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    let root = root.canonicalize().unwrap();
    let config = config.canonicalize().unwrap();
    let store = SidebarStore::new(config.join("sidebar.json"));
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(ProjectId::new("p1"), "repo", &root)
        .unwrap();
    document.sidebar.threads.extend(threads);
    document.sidebar.refresh_derived();
    {
        let lock = store.lock().unwrap();
        store.write(&lock, &document).unwrap();
    }
    let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = deleted.clone();
    let area = WorkspaceArea::with_store(
        SidebarStore::new(config.join("sidebar.json")),
        None,
        vec![config.clone()],
        None,
        move |id| seen.lock().unwrap().iter().any(|d| d == id),
    );
    Fixture {
        _base: base,
        root,
        config,
        store,
        deleted,
        area,
    }
}

fn identity(key: &str, epoch: u64) -> FamilyIdentity {
    FamilyIdentity {
        key: wire_thread(key),
        membership_epoch: epoch,
    }
}

fn identity_of(family: &FamilyView) -> FamilyIdentity {
    FamilyIdentity {
        key: family.key.clone(),
        membership_epoch: family.membership_epoch,
    }
}

fn wire_thread(id: &str) -> WireThread {
    WireThread::new(id).unwrap()
}

fn wire_project() -> WireProject {
    WireProject::new("p1").unwrap()
}

fn agent() -> Provenance {
    Provenance::agent(RunId::new("run-agent").unwrap())
}

fn result_of(reply: CommandReply) -> WorkspaceResult {
    match *reply.result.expect("a workspace command carries a result") {
        CommandResult::Workspace(result) => result,
        other => panic!("not a workspace result: {other:?}"),
    }
}

impl Fixture {
    fn send(&self, command: WorkspaceCommand) -> WorkspaceResult {
        self.send_as(command, &local_desktop())
    }

    fn send_as(&self, command: WorkspaceCommand, who: &Provenance) -> WorkspaceResult {
        result_of(self.area.command(command, who).unwrap())
    }

    fn detail(&self, id: &str) -> ThreadDetail {
        match self
            .area
            .query(&WorkspaceQuery::GetThreadDetail(ThreadTarget {
                thread: wire_thread(id),
            }))
            .unwrap()
        {
            WorkspaceReply::ThreadDetail(detail) => *detail,
            other => panic!("{other:?}"),
        }
    }

    fn access(&self) -> ProjectAccessView {
        match self
            .area
            .query(&WorkspaceQuery::GetProjectAccess(ProjectTarget {
                project: wire_project(),
            }))
            .unwrap()
        {
            WorkspaceReply::ProjectAccess(view) => *view,
            other => panic!("{other:?}"),
        }
    }

    fn families(&self) -> Vec<FamilyView> {
        match self
            .area
            .query(&WorkspaceQuery::ListFamilies(PageRequest::default()))
            .unwrap()
        {
            WorkspaceReply::Families(page) => page.items,
            other => panic!("{other:?}"),
        }
    }

    fn rename(&self, id: &str, title: &str, expected: Revision) -> WorkspaceResult {
        self.send(WorkspaceCommand::RenameThread(RenameThread {
            thread: wire_thread(id),
            title: title.into(),
            expected_revision: expected,
        }))
    }

    fn on_disk(&self) -> SidebarDocument {
        self.store.read_unlocked().unwrap()
    }

    fn delete(&self, id: &str) {
        self.deleted.lock().unwrap().push(id.to_owned());
    }
}

fn applied(result: WorkspaceResult) -> Applied {
    match result {
        WorkspaceResult::Applied(applied) => applied,
        WorkspaceResult::Rejected(rejection) => panic!("rejected: {rejection:?}"),
    }
}

fn rejected(result: WorkspaceResult) -> WorkspaceRejection {
    match result {
        WorkspaceResult::Rejected(rejection) => rejection,
        WorkspaceResult::Applied(applied) => panic!("applied: {applied:?}"),
    }
}

fn title_on_disk(fixture: &Fixture, id: &str) -> Option<String> {
    fixture
        .on_disk()
        .sidebar
        .threads
        .iter()
        .find(|t| t.id.to_string() == id)
        .map(|t| t.title.clone())
}

#[test]
fn renaming_a_thread_refreshes_the_projection_and_emits_thread_changed() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let base = tempfile::tempdir().unwrap();
    let root = base.path().join("repo");
    let config = base.path().join("config");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    let root = root.canonicalize().unwrap();
    let (runtime, storage) = common::runtime_with_store(base.path());
    let host = common::host_with_project(&rt, runtime.clone(), &root);
    let projection = host.projection();
    storage
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "t1".into(),
            project_id: Some(common::project().to_string()),
            project_root: Some(root.to_string_lossy().into_owned()),
            title: Some("before".into()),
            ..Default::default()
        }])
        .unwrap();

    let sidebar = SidebarStore::new(config.join("sidebar.json"));
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(ProjectId::new("project-1"), "repo", &root)
        .unwrap();
    document.sidebar.threads.push(ThreadRecord::new(
        ThreadId::new("t1"),
        ProjectId::new("project-1"),
        "before",
    ));
    document.sidebar.refresh_derived();
    {
        let lock = sidebar.lock().unwrap();
        sidebar.write(&lock, &document).unwrap();
    }

    let mut subscription = projection
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .unwrap();
    let area = WorkspaceArea::with_store(
        sidebar,
        Some(runtime),
        vec![],
        Some(projection.source("workspace").unwrap()),
        |_| false,
    )
    .with_mirror(storage.handle());
    let WorkspaceReply::ThreadDetail(before) = area
        .query(&WorkspaceQuery::GetThreadDetail(ThreadTarget {
            thread: wire_thread("t1"),
        }))
        .unwrap()
    else {
        panic!("thread detail")
    };

    let applied = applied(result_of(
        area.command(
            WorkspaceCommand::RenameThread(RenameThread {
                thread: wire_thread("t1"),
                title: "after".into(),
                expected_revision: before.revision,
            }),
            &local_desktop(),
        )
        .unwrap(),
    ));
    assert!(applied.changed);

    let event = rt
        .block_on(subscription.recv())
        .expect("thread update event");
    let UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread }) = event.event else {
        panic!("expected ThreadChanged before the workspace refresh notice, got {event:?}")
    };
    assert_eq!(thread.id.as_str(), "t1");
    assert_eq!(thread.title, "after");
}

#[derive(Default)]
struct ChoiceModel {
    seen: std::sync::Mutex<Vec<Option<runtime::ModelPreference>>>,
    reached: tokio::sync::Notify,
    answer: bool,
}

#[async_trait::async_trait]
impl runtime::AgentModel for ChoiceModel {
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "known/chat".into()
    }
    fn validate_model_preference(
        &self,
        p: &runtime::ModelPreference,
    ) -> Result<(), runtime::RuntimeError> {
        if p.profile == "known" && p.model.as_deref().is_none_or(|m| m == "chat") {
            Ok(())
        } else {
            Err(runtime::RuntimeError::Model {
                reason: "invalid explicit selection".into(),
            })
        }
    }
    async fn complete(
        &self,
        invocation: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        self.seen
            .lock()
            .unwrap()
            .push(invocation.model_preference.clone());
        self.reached.notify_one();
        if self.answer {
            return Ok(providers::ChatResponse {
                message: providers::Message {
                    role: providers::Role::Assistant,
                    content: vec![providers::ContentBlock::Text {
                        text: "done".into(),
                    }],
                },
                finish_reason: providers::FinishReason::Stop,
                usage_reported: true,
                usage: Default::default(),
            });
        }
        std::future::pending().await
    }
}

#[test]
fn model_choice_is_shared_revisioned_and_preserves_arbitrary_effort() {
    use workbench_protocol::commands::{ModelChoice, ModelPreference};
    let mut f = fixture(vec![thread("t1")]);
    let bus = Arc::new(event_bus::EventBus::new(64));
    let runtime = runtime::AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        Arc::new(ChoiceModel::default()),
    );
    f.area = WorkspaceArea::with_store(
        SidebarStore::new(f.store.path()),
        Some(runtime),
        vec![f.config.clone()],
        None,
        |_| false,
    );
    let update = |choice, expected_revision| {
        WorkspaceCommand::SetThreadModelChoice(SetThreadModelChoice {
            thread: wire_thread("t1"),
            choice,
            expected_revision,
        })
    };
    let first = f.detail("t1");
    let chosen = ModelChoice::Explicit(ModelPreference {
        profile: "known".into(),
        model: None,
        reasoning_effort: Some("custom-effort".into()),
        daybreak: Default::default(),
        speed: Default::default(),
    });
    let saved = applied(f.send(update(chosen.clone(), first.revision)));
    assert!(saved.changed);
    assert_ne!(saved.revision, first.revision);
    assert!(!applied(f.send(update(chosen.clone(), saved.revision))).changed);
    assert!(matches!(
        rejected(f.send(update(ModelChoice::RoleDefault, first.revision))),
        WorkspaceRejection::Conflict { .. }
    ));
    // A fresh client reads the file, not the first client's in-memory selection.
    let second = WorkspaceArea::with_store(
        SidebarStore::new(f.store.path()),
        None,
        vec![],
        None,
        |_| false,
    );
    let WorkspaceReply::ThreadDetail(read) = second
        .query(&WorkspaceQuery::GetThreadDetail(ThreadTarget {
            thread: wire_thread("t1"),
        }))
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(read.model_choice, chosen);
    assert_eq!(read.revision, saved.revision);
    assert!(f.on_disk().sidebar.threads[0].extra_read_dirs.is_empty());
    let invalid = ModelChoice::Explicit(ModelPreference {
        profile: "removed".into(),
        model: Some("non-chat".into()),
        reasoning_effort: None,
        daybreak: Default::default(),
        speed: Default::default(),
    });
    assert!(matches!(
        rejected(f.send(update(invalid, saved.revision))),
        WorkspaceRejection::Invalid { .. }
    ));
    assert_eq!(f.detail("t1").model_choice, chosen);
    applied(f.send(update(ModelChoice::RoleDefault, saved.revision)));
    assert!(f.on_disk().sidebar.threads[0].model_preference.is_none());
}

#[test]
fn unknown_saved_choice_is_visible_and_can_be_cleared_without_fallback() {
    use workbench_protocol::commands::ModelChoice;
    let mut record = thread("t1");
    record.model_preference = Some(workspace_state::ModelPreference {
        profile: "deleted-profile".into(),
        model: Some("deleted-model".into()),
        reasoning_effort: None,
        daybreak: Default::default(),
        speed: Default::default(),
    });
    let f = fixture(vec![record]);
    let first = f.detail("t1");
    assert!(
        matches!(&first.model_choice, ModelChoice::Explicit(p) if p.profile == "deleted-profile")
    );
    applied(f.send(WorkspaceCommand::SetThreadModelChoice(
        SetThreadModelChoice {
            thread: wire_thread("t1"),
            expected_revision: first.revision,
            choice: ModelChoice::RoleDefault,
        },
    )));
    assert_eq!(f.detail("t1").model_choice, ModelChoice::RoleDefault);
}

#[test]
fn send_receipts_use_the_original_choice_and_duplicates_never_roll_back_saved_selection() {
    use workbench_host::{
        CommandHost, areas::Areas, commands::CommandService, projects::StaticProjects,
    };
    use workbench_protocol::{
        commands::{Command, CommandDisposition, ModelChoice, ModelPreference},
        namespaces::ConversationCommand,
    };
    let mut legacy = thread("t2");
    legacy.model_preference = Some(workspace_state::ModelPreference {
        profile: "known".into(),
        model: None,
        reasoning_effort: Some("saved-but-not-applied".into()),
        daybreak: Default::default(),
        speed: Default::default(),
    });
    let f = fixture(vec![thread("t1"), legacy]);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let config = storage::StorageConfig {
        db_path: f.config.join("runtime.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let bus = Arc::new(event_bus::EventBus::new(64));
    let model = Arc::new(ChoiceModel::default());
    let runtime = runtime::AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        model.clone(),
    )
    .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
    let mut projects = StaticProjects::default();
    projects.insert(&wire_project(), f.root.clone());
    let area = WorkspaceArea::with_store(
        SidebarStore::new(f.store.path()),
        Some(runtime.clone()),
        vec![f.config.clone()],
        None,
        |_| false,
    );
    let mut host = CommandHost::new(CommandService::new(runtime.clone(), rt.handle().clone()))
        .with_projects(projects)
        .with_areas(Areas {
            workspace: area,
            ..Default::default()
        });
    let preference = ModelPreference {
        profile: "known".into(),
        model: None,
        reasoning_effort: Some("first".into()),
        daybreak: Default::default(),
        speed: Default::default(),
    };
    let mut send = common::send("t1", "explicit", "original");
    send.project = wire_project();
    send.model_preference = Some(preference.clone());
    let original = Command::Conversation(ConversationCommand::SendChat(send.clone()));
    let run = host
        .handle_command(original.clone(), local_desktop())
        .unwrap()
        .run_id
        .unwrap();
    rt.block_on(model.reached.notified());
    assert_eq!(
        model.seen.lock().unwrap()[0]
            .as_ref()
            .unwrap()
            .reasoning_effort
            .as_deref(),
        Some("first")
    );
    let next = ModelChoice::Explicit(ModelPreference {
        reasoning_effort: Some("second".into()),
        ..preference
    });
    let set = |choice, expected_revision| {
        Command::Workspace(WorkspaceCommand::SetThreadModelChoice(
            SetThreadModelChoice {
                thread: wire_thread("t1"),
                expected_revision,
                choice,
            },
        ))
    };
    host.handle_command(set(next.clone(), f.detail("t1").revision), local_desktop())
        .unwrap();
    assert_eq!(
        host.handle_command(original, local_desktop())
            .unwrap()
            .disposition,
        CommandDisposition::AlreadyApplied
    );
    assert_eq!(f.detail("t1").model_choice, next);
    send.submission_id = workbench_protocol::ids::SubmissionId::new("saved-choice").unwrap();
    send.text = "resolve the current saved choice".into();
    send.model_preference = None;
    let saved = Command::Conversation(ConversationCommand::SendChat(send));
    host.handle_command(saved.clone(), local_desktop()).unwrap();
    host.handle_command(
        set(ModelChoice::RoleDefault, f.detail("t1").revision),
        local_desktop(),
    )
    .unwrap();
    assert_eq!(
        host.handle_command(saved, local_desktop())
            .unwrap()
            .disposition,
        CommandDisposition::AlreadyApplied
    );
    assert_eq!(f.detail("t1").model_choice, ModelChoice::RoleDefault);
    use workbench_host::commands::{ChatInput, HostCommand, HostEvent};
    let local = ChatInput {
        submission_id: "legacy".into(),
        project_root: Some(f.root.clone()),
        composer_role: workbench_host::commands::ComposerRole::Worker,
        thread_id: "t2".into(),
        text: "old GUI automatic".into(),
        skills: vec![],
        attachments: vec![],
        model_preference: runtime::ModelPreferenceUpdate::RoleDefault,
        fork_seed: None,
        thread_review: None,
    };
    let local_events = host.submit_local(HostCommand::SendChat(local), &local_desktop());
    let local_run = local_events
        .iter()
        .find_map(|e| match e {
            HostEvent::ChatAccepted { run_id, .. } => Some(run_id.parse().unwrap()),
            _ => None,
        })
        .unwrap();
    rt.block_on(model.reached.notified());
    assert_eq!(model.seen.lock().unwrap()[1], None);
    assert!(matches!(
        f.detail("t2").model_choice,
        ModelChoice::Explicit(_)
    ));
    runtime.cancel(local_run).unwrap();
    rt.block_on(runtime.wait(local_run)).unwrap();
    let run = run.as_str().parse().unwrap();
    runtime.cancel(run).unwrap();
    rt.block_on(runtime.wait(run)).unwrap();
}

#[test]
fn a_saved_only_change_reaches_the_next_wire_send_not_an_internal_wake() {
    use workbench_host::{
        CommandHost,
        areas::Areas,
        commands::{ChatInput, CommandService, ComposerRole, HostCommand},
        projects::StaticProjects,
    };
    use workbench_protocol::{
        commands::{Command, ModelChoice, ModelPreference},
        namespaces::ConversationCommand,
    };
    let f = fixture(vec![thread("t1")]);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let config = storage::StorageConfig {
        db_path: f.config.join("runtime.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let bus = Arc::new(event_bus::EventBus::new(64));
    let model = Arc::new(ChoiceModel {
        answer: true,
        ..Default::default()
    });
    let runtime = runtime::AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        model.clone(),
    )
    .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
    let mut projects = StaticProjects::default();
    projects.insert(&wire_project(), f.root.clone());
    let area = WorkspaceArea::with_store(
        SidebarStore::new(f.store.path()),
        Some(runtime.clone()),
        vec![f.config.clone()],
        None,
        |_| false,
    );
    let mut host = CommandHost::new(CommandService::new(runtime, rt.handle().clone()))
        .with_projects(projects)
        .with_areas(Areas {
            workspace: area,
            ..Default::default()
        });
    let effort = |effort: &str| ModelPreference {
        profile: "known".into(),
        model: None,
        reasoning_effort: Some(effort.into()),
        daybreak: Default::default(),
        speed: Default::default(),
    };
    let wire = |id: &str, preference: Option<ModelPreference>| {
        let mut send = common::send("t1", id, id);
        send.project = wire_project();
        send.model_preference = preference;
        Command::Conversation(ConversationCommand::SendChat(send))
    };
    let seen = |index: usize| {
        model.seen.lock().unwrap()[index]
            .as_ref()
            .and_then(|p| p.reasoning_effort.clone())
    };
    host.handle_command(wire("first", Some(effort("applied"))), local_desktop())
        .unwrap();
    rt.block_on(model.reached.notified());
    assert_eq!(seen(0).as_deref(), Some("applied"));
    // Save a different choice without sending: nothing live is changed.
    host.handle_command(
        Command::Workspace(WorkspaceCommand::SetThreadModelChoice(
            SetThreadModelChoice {
                thread: wire_thread("t1"),
                expected_revision: f.detail("t1").revision,
                choice: ModelChoice::Explicit(effort("saved-only")),
            },
        )),
        local_desktop(),
    )
    .unwrap();
    // An internal input keeps what the run applied and never reads the saved choice.
    let internal = ChatInput {
        submission_id: "internal-wake".into(),
        project_root: Some(f.root.clone()),
        composer_role: ComposerRole::Worker,
        thread_id: "t1".into(),
        text: "internal wake".into(),
        skills: vec![],
        attachments: vec![],
        model_preference: runtime::ModelPreferenceUpdate::Keep,
        fork_seed: None,
        thread_review: None,
    };
    host.submit_local(HostCommand::SendChat(internal), &local_desktop());
    rt.block_on(model.reached.notified());
    assert_eq!(seen(1).as_deref(), Some("applied"));
    // The next ordinary send resolves the saved choice.
    host.handle_command(wire("ordinary", None), local_desktop())
        .unwrap();
    rt.block_on(model.reached.notified());
    assert_eq!(seen(2).as_deref(), Some("saved-only"));
}

#[test]
fn a_stale_revision_is_a_conflict_and_changes_nothing() {
    let f = fixture(vec![thread("t1")]);
    let first = f.detail("t1").revision;
    let renamed = applied(f.rename("t1", "first", first));
    assert!(renamed.changed);
    assert_ne!(renamed.revision, first);
    let before = std::fs::read(f.store.path()).unwrap();

    let stale = rejected(f.rename("t1", "second", first));
    assert_eq!(
        stale,
        WorkspaceRejection::Conflict {
            expected: first,
            actual: renamed.revision
        }
    );
    assert_eq!(std::fs::read(f.store.path()).unwrap(), before);
    assert_eq!(f.detail("t1").title, "first");
    // Read again, decide again: the fresh revision applies.
    applied(f.rename("t1", "second", renamed.revision));
    assert_eq!(f.detail("t1").title, "second");
}

#[test]
fn two_clients_with_the_same_revision_cannot_overwrite_each_other() {
    let f = fixture(vec![thread("t1")]);
    let seen = f.detail("t1").revision;
    // Client A and client B both read `seen`; whichever is first wins.
    applied(f.rename("t1", "from A", seen));
    assert!(matches!(
        rejected(f.rename("t1", "from B", seen)),
        WorkspaceRejection::Conflict { .. }
    ));
    assert_eq!(title_on_disk(&f, "t1").as_deref(), Some("from A"));
}

#[test]
fn simultaneous_commands_from_several_clients_all_land_or_are_told_to_retry() {
    let ids: Vec<String> = (0..8).map(|i| format!("t{i}")).collect();
    let f = fixture(ids.iter().map(|id| thread(id)).collect());
    let revisions: Vec<Revision> = ids.iter().map(|id| f.detail(id).revision).collect();
    let area = &f.area;
    std::thread::scope(|scope| {
        for (id, revision) in ids.iter().zip(&revisions) {
            scope.spawn(move || {
                loop {
                    let result = result_of(
                        area.command(
                            WorkspaceCommand::RenameThread(RenameThread {
                                thread: wire_thread(id),
                                title: format!("renamed {id}"),
                                expected_revision: *revision,
                            }),
                            &local_desktop(),
                        )
                        .unwrap(),
                    );
                    match result {
                        WorkspaceResult::Applied(_) => break,
                        // The lock is held by a sibling: the documented answer
                        // is to resend the same request.
                        WorkspaceResult::Rejected(WorkspaceRejection::Busy) => {
                            std::thread::yield_now();
                        }
                        WorkspaceResult::Rejected(other) => panic!("{other:?}"),
                    }
                }
            });
        }
    });
    for id in &ids {
        assert_eq!(
            title_on_disk(&f, id).as_deref(),
            Some(format!("renamed {id}").as_str()),
            "no rename was lost"
        );
    }
}

#[test]
fn a_lock_held_elsewhere_is_busy_and_the_file_is_untouched() {
    let f = fixture(vec![thread("t1")]);
    let revision = f.detail("t1").revision;
    let before = std::fs::read(f.store.path()).unwrap();
    let held = f.store.lock().unwrap();
    assert_eq!(
        f.rename("t1", "x", revision),
        WorkspaceResult::Rejected(WorkspaceRejection::Busy)
    );
    let error = f
        .area
        .query(&WorkspaceQuery::ListFamilies(PageRequest::default()))
        .unwrap_err();
    assert_eq!(error.code, workbench_protocol::errors::ErrorCode::Busy);
    assert_eq!(
        error.retry,
        workbench_protocol::errors::RetryAdvice::SameRequest
    );
    drop(held);
    assert_eq!(std::fs::read(f.store.path()).unwrap(), before);
    applied(f.rename("t1", "x", revision));
}

#[test]
fn a_deleted_thread_is_tombstoned_and_never_comes_back() {
    let f = fixture(vec![thread("t1"), thread("t2")]);
    let r1 = f.detail("t1").revision;
    let r2 = f.detail("t2").revision;
    f.delete("t1");

    assert_eq!(
        f.rename("t1", "x", r1),
        WorkspaceResult::Rejected(WorkspaceRejection::Tombstoned)
    );
    assert_eq!(
        f.send(WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
            thread: wire_thread("t1"),
            archived: true,
            expected_family: identity("t1", 0),
            expected_revision: Revision(0),
        })),
        WorkspaceResult::Rejected(WorkspaceRejection::Tombstoned)
    );
    // Queries do not show it either.
    assert!(
        f.families()
            .iter()
            .all(|family| family.key.as_str() != "t1")
    );
    assert!(
        f.area
            .query(&WorkspaceQuery::GetThreadDetail(ThreadTarget {
                thread: wire_thread("t1"),
            }))
            .is_err()
    );
    // The next write by anyone removes the saved copy.
    applied(f.rename("t2", "kept", r2));
    let on_disk = f.on_disk();
    assert!(
        on_disk
            .sidebar
            .threads
            .iter()
            .all(|t| t.id.to_string() != "t1")
    );
    assert!(
        on_disk
            .sidebar
            .threads
            .iter()
            .any(|t| t.id.to_string() == "t2")
    );
}

#[test]
fn a_legacy_desktop_save_that_brings_a_deleted_thread_back_is_pruned_by_the_next_write() {
    let f = fixture(vec![thread("t1"), thread("t2")]);
    f.delete("t1");
    // A desktop holding an old in-memory copy saves it, thread t1 included,
    // together with fields only the desktop interprets.
    let mut legacy = f.on_disk();
    legacy.rest.insert(
        "user_messages".into(),
        serde_json::json!([{"id": "m1", "thread_id": "t1"}, {"id": "m2", "thread_id": "t2"}]),
    );
    {
        let lock = f.store.lock().unwrap();
        f.store.write(&lock, &legacy).unwrap();
    }
    let r2 = f.detail("t2").revision;
    applied(f.rename("t2", "kept", r2));
    let on_disk = f.on_disk();
    assert!(
        on_disk
            .sidebar
            .threads
            .iter()
            .all(|t| t.id.to_string() != "t1")
    );
    assert_eq!(
        on_disk.rest["user_messages"],
        serde_json::json!([{"id": "m2", "thread_id": "t2"}]),
        "the tombstoned thread's messages go, the rest survives"
    );
}

#[test]
fn a_command_is_applied_to_what_a_legacy_save_just_wrote() {
    let f = fixture(vec![thread("t1"), thread("t2")]);
    let r1 = f.detail("t1").revision;
    // Between the client's read and its command the desktop saves a rename of
    // another thread. The core re-reads under the lock, so neither is lost.
    let mut legacy = f.on_disk();
    legacy
        .sidebar
        .threads
        .iter_mut()
        .find(|t| t.id.to_string() == "t2")
        .unwrap()
        .title = "desktop rename".into();
    {
        let lock = f.store.lock().unwrap();
        f.store.write(&lock, &legacy).unwrap();
    }
    applied(f.rename("t1", "core rename", r1));
    assert_eq!(title_on_disk(&f, "t1").as_deref(), Some("core rename"));
    assert_eq!(title_on_disk(&f, "t2").as_deref(), Some("desktop rename"));
}

#[test]
fn an_unreadable_sidebar_is_reported_and_left_as_it_was() {
    let f = fixture(vec![thread("t1")]);
    let revision = f.detail("t1").revision;
    std::fs::write(f.store.path(), b"{ not json").unwrap();
    assert!(matches!(
        rejected(f.rename("t1", "x", revision)),
        WorkspaceRejection::StorageFailed { .. }
    ));
    assert_eq!(std::fs::read(f.store.path()).unwrap(), b"{ not json");
}

#[cfg(unix)]
#[test]
fn a_failed_save_changes_nothing_and_publishes_no_new_state() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture(vec![thread("t1")]);
    let revision = f.detail("t1").revision;
    let before = std::fs::read(f.store.path()).unwrap();
    // The lock file exists already; the atomic write needs a new file in the
    // directory, which a read-only directory refuses.
    drop(f.store.lock().unwrap());
    std::fs::set_permissions(&f.config, std::fs::Permissions::from_mode(0o555)).unwrap();
    let probe = f.config.join("probe");
    let writable = std::fs::File::create(&probe).is_ok();
    let result = f.rename("t1", "lost", revision);
    std::fs::set_permissions(&f.config, std::fs::Permissions::from_mode(0o755)).unwrap();
    if writable {
        // Running with privileges that ignore permissions: nothing to assert.
        let _ = std::fs::remove_file(&probe);
        return;
    }
    assert!(matches!(
        rejected(result),
        WorkspaceRejection::StorageFailed { .. }
    ));
    assert_eq!(std::fs::read(f.store.path()).unwrap(), before);
    assert_eq!(f.detail("t1").title, "t1");
    applied(f.rename("t1", "after", revision));
}

#[test]
fn only_a_human_may_change_trust_or_reachable_directories() {
    let f = fixture(vec![thread("t1")]);
    let revision = f.access().revision;
    let command = WorkspaceCommand::SetProjectTrust(SetProjectTrust {
        project: wire_project(),
        trust: TrustLevel::Approved,
        expected_revision: revision,
    });
    assert!(matches!(
        rejected(f.send_as(command.clone(), &agent())),
        WorkspaceRejection::PermissionDenied { .. }
    ));
    assert_eq!(f.access().trust, TrustLevel::Unapproved);
    let result = applied(f.send_as(command, &local_desktop()));
    assert!(result.changed);
    assert_eq!(f.access().trust, TrustLevel::Approved);
    // Setting the same value again reports no change.
    let again = applied(f.send(WorkspaceCommand::SetProjectTrust(SetProjectTrust {
        project: wire_project(),
        trust: TrustLevel::Approved,
        expected_revision: result.revision,
    })));
    assert!(!again.changed);
}

fn add_directory(f: &Fixture, path: &Path) -> WorkspaceResult {
    f.send(WorkspaceCommand::UpdateAllowedDirectory(
        UpdateAllowedDirectory {
            project: wire_project(),
            action: AllowedDirectoryAction::Add {
                path: path.to_string_lossy().into_owned(),
                trust: TrustLevel::Approved,
            },
            expected_revision: f.access().revision,
        },
    ))
}

#[test]
fn directories_are_validated_by_the_core() {
    let f = fixture(vec![thread("t1")]);
    let extra = f.root.parent().unwrap().join("shared");
    std::fs::create_dir_all(&extra).unwrap();
    // Relative, missing, and the core's own configuration are refused.
    assert!(matches!(
        rejected(add_directory(&f, Path::new("relative/dir"))),
        WorkspaceRejection::InvalidPath { .. }
    ));
    assert!(matches!(
        rejected(add_directory(&f, &f.root.parent().unwrap().join("missing"))),
        WorkspaceRejection::InvalidPath { .. }
    ));
    assert!(matches!(
        rejected(add_directory(&f, &f.config)),
        WorkspaceRejection::InvalidPath { .. }
    ));
    // A symlink to the configuration is judged by where it leads.
    #[cfg(unix)]
    {
        let link = f.root.parent().unwrap().join("link");
        std::os::unix::fs::symlink(&f.config, &link).unwrap();
        assert!(matches!(
            rejected(add_directory(&f, &link)),
            WorkspaceRejection::InvalidPath { .. }
        ));
    }
    assert!(f.access().allowed_directories.is_empty());
    // A real directory is accepted and is live.
    assert!(applied(add_directory(&f, &extra)).changed);
    let view = f.access();
    assert_eq!(view.allowed_directories.len(), 1);
    assert!(view.allowed_directories[0].live);
    // Once it disappears it stays declared but is not a live permission.
    std::fs::remove_dir_all(&extra).unwrap();
    assert!(!f.access().allowed_directories[0].live);
}

#[test]
fn extra_read_directories_are_validated_and_conflict_checked() {
    let f = fixture(vec![thread("t1")]);
    let revision = f.detail("t1").revision;
    let set = |dirs: Vec<String>, expected| {
        f.send(WorkspaceCommand::SetThreadExtraReadDirs(
            SetThreadExtraReadDirs {
                thread: wire_thread("t1"),
                dirs,
                expected_revision: expected,
            },
        ))
    };
    assert!(matches!(
        rejected(set(vec![f.config.to_string_lossy().into_owned()], revision)),
        WorkspaceRejection::InvalidPath { .. }
    ));
    let extra = f.root.parent().unwrap().join("notes");
    std::fs::create_dir_all(&extra).unwrap();
    let done = applied(set(vec![extra.to_string_lossy().into_owned()], revision));
    assert!(matches!(
        rejected(set(Vec::new(), revision)),
        WorkspaceRejection::Conflict { .. }
    ));
    assert_eq!(f.detail("t1").extra_read_dirs.len(), 1);
    assert_eq!(f.detail("t1").revision, done.revision);
}

#[test]
fn archive_and_pin_apply_to_the_whole_family_and_are_conflict_checked() {
    let f = fixture(vec![
        thread("root"),
        fork_of("fork", "root"),
        thread("other"),
    ]);
    let families = f.families();
    let family = families
        .iter()
        .find(|family| family.members == 2)
        .expect("root and its fork form one family");
    let archived = applied(
        f.send(WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
            thread: wire_thread("fork"),
            archived: true,
            expected_family: identity_of(family),
            expected_revision: family.archive_revision,
        })),
    );
    assert!(archived.changed);
    assert!(f.detail("root").archived && f.detail("fork").archived);
    assert!(!f.detail("other").archived);
    // The same counter again is stale.
    assert!(matches!(
        rejected(
            f.send(WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
                thread: wire_thread("root"),
                archived: false,
                expected_family: identity_of(family),
                expected_revision: family.archive_revision,
            }))
        ),
        WorkspaceRejection::Conflict { .. }
    ));
    let pinned = applied(f.send(WorkspaceCommand::SetFamilyPinned(SetFamilyPinned {
        thread: wire_thread("root"),
        pinned: true,
        expected_family: identity_of(family),
        expected_revision: family.pin_revision,
    })));
    assert!(pinned.changed);
    assert!(f.detail("root").pinned && f.detail("fork").pinned);
    assert!(f.on_disk().sidebar.threads.len() == 3);
}

#[test]
fn a_registered_project_is_canonical_and_a_duplicate_is_refused() {
    let f = fixture(Vec::new());
    let other = f.root.parent().unwrap().join("second");
    std::fs::create_dir_all(&other).unwrap();
    let register = |path: &Path| {
        f.send(WorkspaceCommand::RegisterProject(RegisterProject {
            name: "second".into(),
            path: path.to_string_lossy().into_owned(),
        }))
    };
    let done = applied(register(&other));
    assert!(done.project.is_some());
    assert!(matches!(
        rejected(register(&other)),
        WorkspaceRejection::Invalid { .. }
    ));
    assert!(matches!(
        rejected(register(&f.config)),
        WorkspaceRejection::InvalidPath { .. }
    ));
    assert!(matches!(
        rejected(register(Path::new("relative"))),
        WorkspaceRejection::InvalidPath { .. }
    ));
    let saved = f.on_disk();
    assert_eq!(saved.sidebar.projects.len(), 2);
}

#[test]
fn a_command_that_changes_nothing_leaves_the_file_byte_identical() {
    let f = fixture(vec![thread("t1")]);
    let revision = f.detail("t1").revision;
    let before = std::fs::read(f.store.path()).unwrap();
    let same = applied(f.rename("t1", "t1", revision));
    assert!(!same.changed);
    assert_eq!(std::fs::read(f.store.path()).unwrap(), before);
}

#[test]
fn archive_and_pin_of_a_family_exclude_each_other_in_the_threads_table() {
    let mut f = fixture(vec![
        thread("root"),
        fork_of("fork", "root"),
        thread("other"),
    ]);
    let db_path = f.config.join("host.db");
    let storage = storage::Storage::open(storage::StorageConfig {
        db_path: db_path.clone(),
        ..storage::StorageConfig::default()
    })
    .unwrap();
    f.area = WorkspaceArea::with_store(
        SidebarStore::new(f.config.join("sidebar.json")),
        None,
        vec![f.config.clone()],
        None,
        |_| false,
    )
    .with_mirror(storage.handle());
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let row = |id: &str| -> Option<(bool, bool)> {
        conn.query_row(
            "SELECT archived, pinned FROM threads WHERE thread_id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok()
    };
    let family = || {
        f.families()
            .into_iter()
            .find(|family| family.members == 2)
            .unwrap()
    };
    let pin = |pinned: bool| {
        let family = family();
        applied(f.send(WorkspaceCommand::SetFamilyPinned(SetFamilyPinned {
            thread: wire_thread("root"),
            pinned,
            expected_family: identity_of(&family),
            expected_revision: family.pin_revision,
        })))
    };
    let archive = |archived: bool| {
        let family = family();
        applied(
            f.send(WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
                thread: wire_thread("fork"),
                archived,
                expected_family: identity_of(&family),
                expected_revision: family.archive_revision,
            })),
        )
    };

    pin(true);
    assert_eq!(
        (row("root"), row("fork")),
        (Some((false, true)), Some((false, true)))
    );
    // Archiving the pinned family drops its pin.
    archive(true);
    assert_eq!(
        (row("root"), row("fork")),
        (Some((true, false)), Some((true, false)))
    );
    // Pinning the archived family restores it.
    pin(true);
    assert_eq!(
        (row("root"), row("fork")),
        (Some((false, true)), Some((false, true)))
    );
    assert_eq!(
        row("other"),
        Some((false, false)),
        "a thread outside the family is untouched"
    );
    storage.close();
}

#[test]
fn a_failed_database_projection_converges_after_restart_without_an_edit() {
    let mut f = fixture(vec![thread("root"), fork_of("fork", "root")]);
    let db_path = f.config.join("host.db");
    let storage = storage::Storage::open(storage::StorageConfig {
        db_path: db_path.clone(),
        ..Default::default()
    })
    .unwrap();
    f.area = WorkspaceArea::with_store(
        SidebarStore::new(f.config.join("sidebar.json")),
        None,
        vec![f.config.clone()],
        None,
        |_| false,
    )
    .with_mirror(storage.handle());
    let family = f.families().remove(0);
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    // Fail the actual writer transaction, not a stub of the workspace service.
    conn.execute_batch(
        "CREATE TRIGGER fail_workspace_projection BEFORE INSERT ON threads
        BEGIN SELECT RAISE(FAIL, 'injected workspace projection failure'); END;",
    )
    .unwrap();
    applied(
        f.send(WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
            thread: wire_thread("root"),
            archived: true,
            expected_family: identity_of(&family),
            expected_revision: family.archive_revision,
        })),
    );
    applied(f.send(WorkspaceCommand::SetFamilyPinned(SetFamilyPinned {
        thread: wire_thread("root"),
        pinned: true,
        expected_family: identity_of(&family),
        expected_revision: family.pin_revision,
    })));
    let saved = f.store.read_unlocked().unwrap();
    for id in ["root", "fork"] {
        let state = saved.sidebar.resolve_states()[&ThreadId::new(id)].clone();
        assert!(
            !state.archived && state.pinned,
            "sidebar remains authoritative for {id}"
        );
    }
    let count: i64 = conn
        .query_row("SELECT count(*) FROM threads", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 2);
    for id in ["root", "fork"] {
        let flags: (bool, bool) = conn
            .query_row(
                "SELECT archived, pinned FROM threads WHERE thread_id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            flags,
            (false, false),
            "the failure prevented projection of the edit"
        );
    }
    let bytes = std::fs::read(f.store.path()).unwrap();
    conn.execute_batch("DROP TRIGGER fail_workspace_projection;")
        .unwrap();
    // Lose the service and its retry flag, close/reopen the actual writer, and
    // use the same startup entry point as bootstrap. No read/edit triggers it.
    drop(f.area);
    storage.close();
    let storage = storage::Storage::open(storage::StorageConfig {
        db_path: db_path.clone(),
        ..Default::default()
    })
    .unwrap();
    f.area = WorkspaceArea::with_store(
        SidebarStore::new(f.config.join("sidebar.json")),
        None,
        vec![f.config.clone()],
        None,
        |_| false,
    )
    .with_mirror(storage.handle());
    f.area.declare_saved().unwrap();
    for id in ["root", "fork"] {
        let state: (bool, bool) = conn
            .query_row(
                "SELECT archived, pinned FROM threads WHERE thread_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, (false, true));
    }
    assert_eq!(
        std::fs::read(f.store.path()).unwrap(),
        bytes,
        "repair is not a sidebar mutation"
    );
    storage.close();
}

/// The ledger says a lane is detached while the saved sidebar still holds it
/// under its lead: a pin must be applied to the repaired family, and a pin
/// decided for the old family must be refused.
fn attached_lane_fixture() -> (Fixture, storage::Storage, storage::lanes::LaneRecord) {
    use storage::lanes::{LaneBrief, LanePolicy, NewLane};
    let mut f = fixture(vec![thread("lead"), thread("lane-thread")]);
    let storage = storage::Storage::open(storage::StorageConfig {
        db_path: f.config.join("host.db"),
        ..storage::StorageConfig::default()
    })
    .unwrap();
    let handle = storage.handle();
    handle
        .upsert_run_context(&storage::RunContextRecord {
            run_id: "run-1".into(),
            role: "Orchestrator".into(),
            name: "chat:Orchestrator:lead".into(),
            parent_run_id: None,
            config_json: "{}".into(),
            messages_json: "[]".into(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Done".into(),
            restorable: true,
            updated_at_ns: 1,
            host_inputs_json: "[]".into(),
        })
        .unwrap();
    handle
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "lead".into(),
            project_id: Some("p1".into()),
            project_root: Some(f.root.to_string_lossy().into_owned()),
            root_run_id: Some("run-1".into()),
            chat_role: Some("Orchestrator".into()),
            ..Default::default()
        }])
        .unwrap();
    let lane = handle
        .create_lane(NewLane {
            lane_id: "lane".into(),
            thread_id: "lane-thread".into(),
            origin_thread_id: "lead".into(),
            origin_run_id: "run-1".into(),
            creation_key: "open".into(),
            brief: LaneBrief {
                verification_requirements: Default::default(),
                objective: "implement".into(),
                inputs: vec![],
                deliverables: vec!["patch".into()],
                acceptance_criteria: vec!["tests".into()],
                constraints: vec![],
                workspace: Default::default(),
                report_policy: LanePolicy::Attached,
            },
            start_seed: "seed".into(),
            project_id: None,
            project_root: Some(f.root.to_string_lossy().into_owned()),
            title: Some("lane".into()),
            at_ns: 1,
        })
        .unwrap()
        .lane;
    f.area = WorkspaceArea::with_store(
        SidebarStore::new(f.config.join("sidebar.json")),
        None,
        vec![f.config.clone()],
        None,
        |_| false,
    )
    .with_mirror(handle.clone());
    // The lane is attached under its lead in the saved file.
    {
        let mut document = f.on_disk();
        document
            .sidebar
            .set_lane_link(
                &ThreadId::new("lane-thread"),
                workspace_state::LaneLink {
                    lane_id: lane.lane_id.clone(),
                    origin_thread_id: ThreadId::new("lead"),
                    lead_thread_id: Some(ThreadId::new("lead")),
                    policy: workspace_state::LanePolicy::Attached,
                    management_revision: lane.management_revision,
                    detached_since_management_revision: None,
                    close_archive: None,
                },
            )
            .unwrap();
        document.sidebar.refresh_derived();
        let lock = f.store.lock().unwrap();
        f.store.write(&lock, &document).unwrap();
    }
    (f, storage, lane)
}

#[test]
fn a_pin_after_a_detach_is_applied_to_the_repaired_family_only() {
    use storage::lane_management::{
        LaneManagementAction, LaneManagementActor, LaneManagementRequest,
    };
    let (f, storage, lane) = attached_lane_fixture();
    let handle = storage.handle();
    let before = f
        .families()
        .into_iter()
        .find(|family| family.members == 2)
        .expect("the lane is one family with its lead");
    // The ledger detaches the lane; the file is not told.
    handle
        .apply_lane_management_transition(
            LaneManagementRequest {
                operation_id: "detach-1".into(),
                lane_id: "lane".into(),
                expected_management_revision: lane.management_revision,
                action: LaneManagementAction::Detach,
            },
            LaneManagementActor::User,
            None,
            20,
        )
        .unwrap();
    // A pin decided for the old family is refused, nothing is written.
    let saved = std::fs::read(f.store.path()).unwrap();
    assert!(matches!(
        rejected(f.send(WorkspaceCommand::SetFamilyPinned(SetFamilyPinned {
            thread: wire_thread("lane-thread"),
            pinned: true,
            expected_family: identity_of(&before),
            expected_revision: before.pin_revision,
        }))),
        WorkspaceRejection::FamilyChanged { .. }
    ));
    assert_eq!(std::fs::read(f.store.path()).unwrap(), saved);
    assert_eq!(
        handle
            .pending_lane_management_projections(20)
            .unwrap()
            .len(),
        1
    );
    // Submit directly before any read can repair/ACK it. Detach raised the SQL
    // floor to 1; repairing the new period raises both sidebar series to 2.
    let detached = identity("lane-thread", 2);
    applied(f.send(WorkspaceCommand::SetFamilyPinned(SetFamilyPinned {
        thread: wire_thread("lane-thread"),
        pinned: true,
        expected_family: detached.clone(),
        expected_revision: Revision(2),
    })));
    assert!(
        handle
            .pending_lane_management_projections(20)
            .unwrap()
            .is_empty()
    );
    assert!(f.detail("lane-thread").pinned);
    assert!(!f.detail("lead").pinned);
    applied(
        f.send(WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
            thread: wire_thread("lane-thread"),
            archived: true,
            expected_family: detached,
            expected_revision: Revision(2),
        })),
    );
    // Archiving dropped the pin: the lane is archived and unpinned in one edit.
    assert!(f.detail("lane-thread").archived && !f.detail("lane-thread").pinned);
    assert!(
        handle
            .pending_lane_management_projections(20)
            .unwrap()
            .is_empty()
    );
    let saved = f.on_disk();
    storage.close();
    assert_detached_retention_deletes_only_the_lane(&f, &saved);
}

fn assert_detached_retention_deletes_only_the_lane(f: &Fixture, saved: &SidebarDocument) {
    use storage::thread_retention::*;
    let db_path = f.config.join("host.db");
    let owners = f.config.join("owners");
    let exclusive = storage::try_exclusive(&db_path, &owners).unwrap().unwrap();
    let db = storage::Database::open(&storage::StorageConfig {
        db_path: db_path.clone(),
        ..Default::default()
    })
    .unwrap();
    let states = saved.sidebar.resolve_states();
    let threads: Vec<_> = saved
        .sidebar
        .threads
        .iter()
        .map(|t| {
            let state = &states[&t.id];
            SidebarThread {
                thread_id: t.id.to_string(),
                archived: state.archived,
                archived_at_s: state.archived_at,
                pinned: state.pinned,
                updated_at_s: t.last_activity(),
                created_at_s: t.created_at,
                archive_revision: Some(state.archive_revision),
                pin_revision: Some(state.pin_revision),
            }
        })
        .collect();
    // Fixture time is relative to the saved archive/activity, never a deadline.
    let latest = threads
        .iter()
        .map(|t| t.updated_at_s.max(t.archived_at_s.unwrap_or(0)))
        .max()
        .unwrap();
    let input = RetentionInput {
        threads,
        sidebar_path: f.store.path().to_string_lossy().into_owned(),
        ownership_root: owners.to_string_lossy().into_owned(),
        now_ns: latest.saturating_mul(1_000_000_000) + 30 * NANOS_PER_DAY,
    };
    let policy = ThreadRetentionPolicy {
        archived_delete_after_days: 1,
        ..Default::default()
    };
    let settled = loop {
        let result = db
            .retention_explore(&input, &policy, ExploreBudget { max_edges: 128 })
            .unwrap();
        if result
            .iter()
            .all(|(_, s)| !matches!(s, FamilyState::Exploring { .. }))
        {
            break result;
        }
    };
    let (key, _) = settled
        .iter()
        .find(|(_, state)| {
            matches!(state,
                FamilyState::Explored { threads, .. } if threads == &["lane-thread".to_owned()]
            )
        })
        .unwrap_or_else(|| panic!("ACK must release retention: {settled:?}"));
    let result = db
        .retention_finalize(
            key,
            &input,
            &policy,
            &Default::default(),
            &BindingInput {
                sidebar_path: input.sidebar_path.clone(),
                ownership_root: input.ownership_root.clone(),
            },
            FinalizeBudget { max_edges: 1024 },
        )
        .unwrap();
    assert!(
        matches!(result, FinalizeOutcome::Confirmed(_)),
        "{result:?}"
    );
    assert!(db.tombstones().unwrap().contains_thread("lane-thread"));
    assert!(!db.tombstones().unwrap().contains_thread("lead"));
    drop(db);
    drop(exclusive);
    let storage = storage::Storage::open(storage::StorageConfig {
        db_path,
        ..Default::default()
    })
    .unwrap();
    loop {
        let p = storage
            .handle()
            .reclaim_step(ReclaimBudget::default())
            .unwrap();
        assert_eq!(p.last_error, None);
        if p.jobs_db_pending == 0 {
            break;
        }
    }
    storage.close();
    let sql = rusqlite::Connection::open(f.config.join("host.db")).unwrap();
    let exists = |id: &str| {
        sql.query_row(
            "SELECT count(*) FROM threads WHERE thread_id=?1",
            [id],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(exists("lane-thread"), 0);
    assert_eq!(exists("lead"), 1);
}

fn projection_rows(document: &SidebarDocument) -> Vec<storage::threads::ThreadUpsert> {
    let states = document.sidebar.resolve_states();
    document
        .sidebar
        .threads
        .iter()
        .map(|t| {
            let state = &states[&t.id];
            storage::threads::ThreadUpsert {
                thread_id: t.id.to_string(),
                title: Some(t.title.clone()),
                archived: Some(state.archived),
                pinned: Some(state.pinned),
                archived_at_ns: state.archived_at.map(|s| s * 1_000_000_000),
                archive_revision: state.archive_revision,
                pin_revision: state.pin_revision,
                ..Default::default()
            }
        })
        .collect()
}

#[test]
fn a_delayed_core_sidebar_mirror_cannot_ack_old_membership_or_roll_back_edits() {
    use storage::lane_management::{
        LaneManagementAction, LaneManagementActor, LaneManagementRequest,
    };
    let (f, storage, lane) = attached_lane_fixture();
    let handle = storage.handle();
    let old = f.on_disk();
    let old_snapshot = handle
        .sidebar_projection_snapshot(vec!["lead".into(), "lane-thread".into()])
        .unwrap();
    let mut old_rows = projection_rows(&old);
    for row in &mut old_rows {
        row.pin_revision = 999;
        row.archive_revision = 999;
    }
    handle
        .apply_lane_management_transition(
            LaneManagementRequest {
                operation_id: "detach-concurrent".into(),
                lane_id: lane.lane_id,
                expected_management_revision: lane.management_revision,
                action: LaneManagementAction::Detach,
            },
            LaneManagementActor::User,
            None,
            20,
        )
        .unwrap();
    assert!(matches!(
        handle.project_sidebar_threads(old_rows.clone(), old_snapshot.fence.clone(), true),
        Err(storage::StorageError::LaneManagement(
            storage::lane_management::LaneManagementError::StaleManagementRevision
        ))
    ));
    assert_eq!(
        handle
            .pending_lane_management_projections(20)
            .unwrap()
            .len(),
        1,
        "a stale sidebar snapshot cannot ACK the new membership"
    );
    let detached = identity("lane-thread", 2);
    applied(f.send(WorkspaceCommand::SetFamilyPinned(SetFamilyPinned {
        thread: wire_thread("lane-thread"),
        pinned: true,
        expected_family: detached.clone(),
        expected_revision: Revision(0),
    })));
    assert!(matches!(
        handle.project_sidebar_threads(old_rows, old_snapshot.fence, true),
        Err(storage::StorageError::LaneManagement(
            storage::lane_management::LaneManagementError::StaleManagementRevision
        ))
    ));
    assert!(f.detail("lane-thread").pinned);

    let store = f.store.clone();
    let mirror = handle.clone();
    let (saved_tx, saved_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let service = scope.spawn(move || {
            let lock = store.lock().unwrap();
            let mut document = store.read(&lock).unwrap();
            document
                .sidebar
                .threads
                .iter_mut()
                .find(|t| t.id == ThreadId::new("lane-thread"))
                .unwrap()
                .title = "core rename".into();
            // The core service checks membership under the same file lock before saving.
            let snapshot = mirror
                .sidebar_projection_snapshot(
                    document
                        .sidebar
                        .threads
                        .iter()
                        .map(|t| t.id.to_string())
                        .collect(),
                )
                .unwrap();
            assert!(
                snapshot
                    .lanes
                    .iter()
                    .all(|l| document.sidebar.threads.iter().any(|t| {
                        t.id.to_string() == l.thread_id
                            && t.lane.as_ref().is_some_and(|link| {
                                link.management_revision == l.management_revision
                            })
                    }))
            );
            store.write(&lock, &document).unwrap();
            drop(lock);
            let rows = projection_rows(&document);
            saved_tx.send(()).unwrap();
            // Core edits land between the core service's durable save and its SQL mirror.
            resume_rx.recv().unwrap();
            mirror
                .project_sidebar_threads(rows.clone(), snapshot.fence.clone(), true)
                .unwrap();
            mirror
                .project_sidebar_threads(rows, snapshot.fence, true)
                .unwrap();
        });
        saved_rx.recv().unwrap();
        applied(
            f.send(WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
                thread: wire_thread("lane-thread"),
                archived: true,
                expected_family: detached,
                expected_revision: Revision(0),
            })),
        );
        resume_tx.send(()).unwrap();
        service.join().unwrap();
    });
    assert!(
        handle
            .pending_lane_management_projections(20)
            .unwrap()
            .is_empty()
    );
    let sql = rusqlite::Connection::open(f.config.join("host.db")).unwrap();
    let row: (String, bool, bool, u64, u64) = sql.query_row(
        "SELECT title,archived,pinned,archive_revision,pin_revision FROM threads WHERE thread_id='lane-thread'", [],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)),
    ).unwrap();
    assert_eq!(row, ("core rename".into(), true, false, 1, 2));
    let revision: u64 = sql
        .query_row(
            "SELECT management_revision FROM lanes WHERE lane_id='lane'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        revision, 2,
        "mirror/ACK must not replay the management transition"
    );
    let detail = f.detail("lane-thread");
    assert!(detail.archived && !detail.pinned);
    storage.close();
}

#[test]
fn archive_removal_failure_is_retryable_and_restore_never_erases_active_attachments() {
    use rustix::fs::OFlags;
    use std::{io::Write, os::unix::fs::PermissionsExt};
    let mut f = fixture(vec![thread("root")]);
    let runtime = common::runtime();
    runtime.set_thread_scratch(Arc::new(runtime::scratch::ThreadScratch::at(
        f._base.path().join("scratch"),
    )));
    let root = runtime.attachment_root().unwrap();
    let files = root.files("root").unwrap();
    files
        .file("old.txt", OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY)
        .unwrap()
        .write_all(b"old")
        .unwrap();
    f.area = WorkspaceArea::with_store(
        SidebarStore::new(f.config.join("sidebar.json")),
        Some(runtime.clone()),
        vec![f.config.clone()],
        None,
        |_| false,
    );
    let archive = |f: &Fixture, archived| {
        let family = f
            .families()
            .into_iter()
            .find(|family| family.key == wire_thread("root"))
            .unwrap();
        f.send(WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
            thread: wire_thread("root"),
            archived,
            expected_family: identity_of(&family),
            expected_revision: family.archive_revision,
        }))
    };
    std::fs::set_permissions(files.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
    assert!(matches!(
        rejected(archive(&f, true)),
        WorkspaceRejection::StorageFailed { .. }
    ));
    assert!(f.detail("root").archived);
    std::fs::set_permissions(files.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    applied(archive(&f, true));
    assert!(!files.path().exists());
    applied(archive(&f, false));
    assert!(
        !files.path().exists(),
        "restore does not resurrect deleted bytes"
    );
    let fresh = root.files("root").unwrap();
    let path = fresh.path().join("new.txt");
    fresh
        .file("new.txt", OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY)
        .unwrap()
        .write_all(b"new")
        .unwrap();
    // An idempotent or stale restore must not delete the newly sent file.
    applied(archive(&f, false));
    assert_eq!(std::fs::read(path).unwrap(), b"new");
    runtime.remove_thread_attachments("root").unwrap();
}

/// A runtime lane (`open_lane`) exists in the ledger only. Leave it out of the saved file.
fn unlisted_lane_fixture() -> (Fixture, storage::Storage) {
    let (f, storage, _) = attached_lane_fixture();
    let mut document = f.on_disk();
    document
        .sidebar
        .threads
        .retain(|t| t.id != ThreadId::new("lane-thread"));
    document.sidebar.refresh_derived();
    let lock = f.store.lock().unwrap();
    f.store.write(&lock, &document).unwrap();
    drop(lock);
    (f, storage)
}

fn detail_query(
    f: &Fixture,
    id: &str,
) -> Result<WorkspaceReply, workbench_protocol::errors::WorkbenchError> {
    f.area.query(&WorkspaceQuery::GetThreadDetail(ThreadTarget {
        thread: wire_thread(id),
    }))
}

#[test]
fn a_lane_thread_only_the_ledger_holds_is_listed_with_its_lead_and_not_rewritten() {
    let (f, storage) = unlisted_lane_fixture();
    assert!(
        f.on_disk()
            .sidebar
            .threads
            .iter()
            .all(|t| t.id != ThreadId::new("lane-thread")),
        "the lane starts out unlisted"
    );

    let detail = f.detail("lane-thread");
    assert_eq!(detail.title, "lane");
    assert_eq!(detail.chat_role.as_deref(), Some("orchestrator"));
    assert_eq!(
        detail.family,
        Some(wire_thread("lead")),
        "the lane joins its lead's family"
    );
    let path = f.config.join("sidebar.json");
    let listed = std::fs::read(&path).unwrap();
    let saved_at = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert!(
        f.on_disk()
            .sidebar
            .threads
            .iter()
            .any(|t| t.id == ThreadId::new("lane-thread"))
    );

    // Listed already: reading again neither changes nor rewrites the file.
    assert_eq!(f.detail("lane-thread"), detail);
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        saved_at
    );
    assert_eq!(
        std::fs::read(f.config.join("sidebar.json")).unwrap(),
        listed
    );
    storage.close();
}

#[test]
fn a_deleted_lane_thread_is_not_listed_again() {
    let (mut f, storage) = unlisted_lane_fixture();
    f.area = WorkspaceArea::with_store(
        SidebarStore::new(f.config.join("sidebar.json")),
        None,
        vec![f.config.clone()],
        None,
        |id| id == "lane-thread",
    )
    .with_mirror(storage.handle());
    let before = std::fs::read(f.config.join("sidebar.json")).unwrap();
    assert!(detail_query(&f, "lane-thread").is_err());
    assert!(
        f.on_disk()
            .sidebar
            .threads
            .iter()
            .all(|t| t.id != ThreadId::new("lane-thread"))
    );
    assert_eq!(
        std::fs::read(f.config.join("sidebar.json")).unwrap(),
        before
    );
    storage.close();
}

fn pin_family_of(f: &Fixture, thread: &str, pinned: bool) -> WorkspaceResult {
    let family = f
        .families()
        .into_iter()
        .find(|family| family.members == 2)
        .unwrap();
    f.send(WorkspaceCommand::SetFamilyPinned(SetFamilyPinned {
        thread: wire_thread(thread),
        pinned,
        expected_family: identity_of(&family),
        expected_revision: family.pin_revision,
    }))
}

fn archive_family_of(f: &Fixture, thread: &str) -> WorkspaceResult {
    let family = f
        .families()
        .into_iter()
        .find(|family| family.members == 2)
        .unwrap();
    f.send(WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
        thread: wire_thread(thread),
        archived: true,
        expected_family: identity_of(&family),
        expected_revision: family.archive_revision,
    }))
}

#[test]
fn a_pinned_family_with_an_open_lane_is_not_archived_and_a_closed_lane_does_not_carry_the_pin() {
    use storage::lane_control::{CloseLane, LaneCloseKind, LaneCloser};
    let (f, storage, lane) = attached_lane_fixture();
    let handle = storage.handle();
    let sql = rusqlite::Connection::open(f.config.join("host.db")).unwrap();
    let row = |id: &str| -> (bool, bool) {
        sql.query_row(
            "SELECT archived, pinned FROM threads WHERE thread_id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    };
    applied(pin_family_of(&f, "lead", true));
    assert!(f.detail("lead").pinned && f.detail("lane-thread").pinned);

    // Given a pinned family whose lane no close has ended, archiving it is refused and
    // nothing is written.
    let saved = std::fs::read(f.store.path()).unwrap();
    assert!(matches!(
        rejected(archive_family_of(&f, "lead")),
        WorkspaceRejection::Invalid { .. }
    ));
    assert_eq!(std::fs::read(f.store.path()).unwrap(), saved);
    assert!(f.detail("lead").pinned && !f.detail("lead").archived);
    assert!(!f.detail("lane-thread").archived);

    // When a human closes the lane, which starts its grace, and the grace ends
    let context = handle.lane_close_context(lane.lane_id.clone()).unwrap();
    handle
        .close_lane(CloseLane {
            closer: LaneCloser::Human {
                surface: "web".into(),
                client_id: None,
            },
            kind: LaneCloseKind::Discarded,
            lane_id: lane.lane_id.clone(),
            ready_seq: None,
            expected_management_revision: context.management_revision,
            expected_request_revision: context.request_revision,
            note: "ending this lane".into(),
            verification_id: None,
            at_ns: 30_000_000_000,
        })
        .unwrap();
    assert!(
        !f.detail("lane-thread").archived,
        "a close archives nothing until its grace ends"
    );
    assert_eq!(
        handle
            .archive_due_lane_close(30_000_000_000, 31_000_000_000)
            .unwrap()
            .as_deref(),
        Some(lane.lane_id.as_str())
    );

    // Then the lane is archived without the lead's pin, in the view and in the
    // threads table, while the lead keeps its pin
    let lane_detail = f.detail("lane-thread");
    assert!(lane_detail.archived && !lane_detail.pinned);
    let lead = f.detail("lead");
    assert!(lead.pinned && !lead.archived);
    assert_eq!(row("lane-thread"), (true, false));
    assert_eq!(row("lead"), (false, true));

    // And once no lane is open the pinned family may be archived, which drops its pin
    applied(archive_family_of(&f, "lead"));
    for id in ["lead", "lane-thread"] {
        let detail = f.detail(id);
        assert!(detail.archived && !detail.pinned, "{id}");
        assert_eq!(row(id), (true, false), "{id}");
    }
    storage.close();
}

#[test]
fn a_family_saved_both_archived_and_pinned_loads_restored_and_pinned() {
    let f = fixture(vec![thread("root"), fork_of("fork", "root")]);
    let mut document = f.on_disk();
    document
        .sidebar
        .set_family_archived(&ThreadId::new("root"), true, 500)
        .unwrap();
    document.sidebar.families[0].pinned = true;
    document.sidebar.families[0].pin_revision = 3;
    {
        let lock = f.store.lock().unwrap();
        f.store.write(&lock, &document).unwrap();
    }

    for id in ["root", "fork"] {
        let detail = f.detail(id);
        assert!(detail.pinned && !detail.archived, "{id}");
    }
    let family = f.families().remove(0);
    assert_eq!(family.pin_revision, Revision(3));
    assert_eq!(family.archive_revision, Revision(2));
}

#[test]
fn a_stale_pin_of_an_archived_family_is_refused_before_any_attachment_is_removed() {
    use rustix::fs::OFlags;
    use std::{io::Write, os::unix::fs::PermissionsExt};
    let mut f = fixture(vec![thread("root")]);
    let runtime = common::runtime();
    runtime.set_thread_scratch(Arc::new(runtime::scratch::ThreadScratch::at(
        f._base.path().join("scratch"),
    )));
    let root = runtime.attachment_root().unwrap();
    let files = root.files("root").unwrap();
    files
        .file("old.txt", OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY)
        .unwrap()
        .write_all(b"old")
        .unwrap();
    f.area = WorkspaceArea::with_store(
        SidebarStore::new(f.config.join("sidebar.json")),
        Some(runtime.clone()),
        vec![f.config.clone()],
        None,
        |_| false,
    );
    let family = || {
        f.families()
            .into_iter()
            .find(|family| family.key == wire_thread("root"))
            .unwrap()
    };
    let pin = |expected: Revision| {
        let family = family();
        f.send(WorkspaceCommand::SetFamilyPinned(SetFamilyPinned {
            thread: wire_thread("root"),
            pinned: true,
            expected_family: identity_of(&family),
            expected_revision: expected,
        }))
    };
    // Given an archived family whose archive removal did not finish
    let archive = family();
    std::fs::set_permissions(files.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
    assert!(matches!(
        rejected(
            f.send(WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
                thread: wire_thread("root"),
                archived: true,
                expected_family: identity_of(&archive),
                expected_revision: archive.archive_revision,
            }))
        ),
        WorkspaceRejection::StorageFailed { .. }
    ));
    std::fs::set_permissions(files.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(f.detail("root").archived && files.path().exists());

    // When a pin decided on an older pin revision arrives
    let current = family().pin_revision;
    let stale = Revision(current.0 + 5);
    assert!(matches!(
        rejected(pin(stale)),
        WorkspaceRejection::Conflict { .. }
    ));

    // Then it is refused, and the attachments and the archive are as they were
    assert!(files.path().exists(), "a refused request removes nothing");
    assert!(f.detail("root").archived && !f.detail("root").pinned);

    // And the current request restores the family, pinned, and finishes the removal
    applied(pin(current));
    assert!(!f.detail("root").archived && f.detail("root").pinned);
    assert!(!files.path().exists());
    runtime.remove_thread_attachments("root").unwrap();
}

fn review_feature(
    mode: workbench_protocol::namespaces::settings::SandboxEscalationMode,
    ask: bool,
) -> workbench_protocol::namespaces::settings::SandboxEscalationFeature {
    workbench_protocol::namespaces::settings::SandboxEscalationFeature {
        mode,
        escalate_to_user_on_deny: ask,
    }
}

fn set_review(
    f: &Fixture,
    thread: &str,
    expected: Revision,
    value: Option<workbench_protocol::namespaces::settings::SandboxEscalationFeature>,
    who: &Provenance,
) -> WorkspaceResult {
    f.send_as(
        WorkspaceCommand::SetThreadSandboxReview(SetThreadSandboxReview {
            thread: wire_thread(thread),
            expected_revision: expected,
            value,
        }),
        who,
    )
}

fn new_thread_default(
    f: &Fixture,
) -> Option<workbench_protocol::namespaces::settings::SandboxEscalationFeature> {
    match f
        .area
        .query(&WorkspaceQuery::GetNewThreadDefaults(ProjectTarget {
            project: wire_project(),
        }))
        .unwrap()
    {
        WorkspaceReply::NewThreadDefaults(defaults) => defaults.sandbox_review,
        other => panic!("{other:?}"),
    }
}

// Given: a thread that follows the global setting
// When: a person pins it, resets it, and an agent tries the same
// Then: only the person changes the thread and the project's next default; every refusal leaves
// the file byte-identical
#[test]
fn only_a_human_may_pin_or_reset_a_threads_review_setting() {
    use workbench_protocol::namespaces::settings::SandboxEscalationMode::{Off, Yolo};
    let f = fixture(vec![thread("t1"), thread("t2")]);
    let first = f.detail("t1");
    assert_eq!(first.sandbox_review, None);
    let yolo = review_feature(Yolo, false);

    let before = std::fs::read(f.store.path()).unwrap();
    assert!(matches!(
        rejected(set_review(&f, "t1", first.revision, Some(yolo), &agent())),
        WorkspaceRejection::PermissionDenied { .. }
    ));
    assert!(matches!(
        rejected(set_review(&f, "t1", first.revision, None, &agent())),
        WorkspaceRejection::PermissionDenied { .. }
    ));
    assert_eq!(std::fs::read(f.store.path()).unwrap(), before);

    let pinned = applied(set_review(
        &f,
        "t1",
        first.revision,
        Some(yolo),
        &local_desktop(),
    ));
    assert!(pinned.changed);
    let detail = f.detail("t1");
    let review = detail.sandbox_review.expect("pinned");
    assert_eq!(review.value, yolo);
    assert_eq!(review.origin, ThreadReviewOrigin::Explicit);
    assert_eq!(detail.revision, pinned.revision);
    assert_eq!(new_thread_default(&f), Some(yolo));
    assert_eq!(f.detail("t2").sandbox_review, None);

    // The same value again changes nothing; a different one replaces the default.
    let again = applied(set_review(
        &f,
        "t1",
        pinned.revision,
        Some(yolo),
        &local_desktop(),
    ));
    assert!(!again.changed);
    let off = review_feature(Off, true);
    let second = applied(set_review(
        &f,
        "t1",
        again.revision,
        Some(off),
        &local_desktop(),
    ));
    assert!(second.changed);
    assert_eq!(new_thread_default(&f), Some(off));

    // Reset clears the thread and the default, and leaves other threads' settings alone.
    let other = f.detail("t2");
    let other_pinned = applied(set_review(
        &f,
        "t2",
        other.revision,
        Some(yolo),
        &local_desktop(),
    ));
    assert!(other_pinned.changed);
    let reset = applied(set_review(
        &f,
        "t1",
        second.revision,
        None,
        &local_desktop(),
    ));
    assert!(reset.changed);
    assert_eq!(f.detail("t1").sandbox_review, None);
    assert_eq!(new_thread_default(&f), None);
    assert_eq!(f.detail("t2").sandbox_review.unwrap().value, yolo);
}

// Given: a stale revision, a deleted thread, a failed save
// Then: each is refused and the thread and the project default stay as they were
#[test]
fn a_refused_review_change_leaves_the_thread_and_the_default_alone() {
    use workbench_protocol::namespaces::settings::SandboxEscalationMode::Yolo;
    let f = fixture(vec![thread("t1")]);
    let yolo = review_feature(Yolo, false);
    let first = f.detail("t1");
    applied(f.rename("t1", "renamed", first.revision));
    let before = std::fs::read(f.store.path()).unwrap();
    assert!(matches!(
        rejected(set_review(
            &f,
            "t1",
            first.revision,
            Some(yolo),
            &local_desktop()
        )),
        WorkspaceRejection::Conflict { .. }
    ));
    assert_eq!(std::fs::read(f.store.path()).unwrap(), before);

    let current = f.detail("t1");
    f.delete("t1");
    assert!(matches!(
        rejected(set_review(
            &f,
            "t1",
            current.revision,
            Some(yolo),
            &local_desktop()
        )),
        WorkspaceRejection::Tombstoned
    ));
    assert_eq!(new_thread_default(&f), None);
}

// Given: a sidebar saved before the setting existed
// Then: it loads with no setting and no default
#[test]
fn a_sidebar_saved_before_the_review_setting_existed_loads_without_one() {
    let f = fixture(vec![thread("t1")]);
    let text = std::fs::read_to_string(f.store.path()).unwrap();
    assert!(!text.contains("sandbox_review"));
    assert_eq!(f.detail("t1").sandbox_review, None);
    assert_eq!(new_thread_default(&f), None);
}

// Given: a project the shared sidebar does not list (the core's own, before its first thread)
// When: the default of its next thread is asked for
// Then: the answer is "none" (the creation of its first thread starts without one) and not an
//       error that would keep a new conversation from ever being sent
#[test]
fn a_project_the_sidebar_does_not_list_has_no_next_thread_default() {
    let f = fixture(vec![thread("t1")]);
    match f
        .area
        .query(&WorkspaceQuery::GetNewThreadDefaults(ProjectTarget {
            project: workbench_protocol::ids::ProjectId::new("core-own-project").unwrap(),
        }))
        .unwrap()
    {
        WorkspaceReply::NewThreadDefaults(defaults) => assert_eq!(defaults.sandbox_review, None),
        other => panic!("{other:?}"),
    }
}
