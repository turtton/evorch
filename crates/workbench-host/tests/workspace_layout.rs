//! The project layout through the production composition (only the model and the
//! sandbox are replaced): which projects it covers, where a new project goes, what a
//! stale edit gets, what an unusable or oversized layout does, and that all of it
//! survives a restart.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolSpec};
use runtime::{AgentInvocationContext, AgentModel, Role, RuntimeError};
use serde_json::{Value, json};
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_host::provenance::local_desktop;
use workbench_protocol::commands::{Command, CommandResult, ComposerRole, SendChat};
use workbench_protocol::errors::{ErrorCode, WorkbenchError};
use workbench_protocol::ids::{ProjectId, SessionId, SubmissionId, ThreadId};
use workbench_protocol::namespaces::workspace::*;
use workbench_protocol::namespaces::{
    ConversationCommand, WorkspaceCommand, WorkspaceQuery, WorkspaceReply,
};
use workbench_protocol::queries::{PageRequest, Query, QueryReply};
use workbench_protocol::wire::Revision;
use workspace_state::{LayoutSlot, SidebarDocument, SidebarStore};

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
        "workspace-layout".into()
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

/// The sidebar file of a world: registered projects as `(id, saved name, directory)`.
struct Seed<'a> {
    projects: &'a [(&'a str, &'a str, &'a str)],
    layout: Option<Value>,
}

struct World {
    dir: test_socket_dir::SplitDir,
    root: PathBuf,
    core: BootstrappedHost,
}

fn store(root: &Path) -> SidebarStore {
    SidebarStore::new(root.join("config/sidebar.json"))
}

async fn open(root: &Path, sockets: &Path) -> BootstrappedHost {
    BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: root.join("config"),
            project_root: root.join("launch"),
            ownership_root: sockets.to_path_buf(),
        },
        TestSeams {
            model: Arc::new(Idle),
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap()
}

/// A core launched in `<root>/launch`, over a sidebar that registers `seed.projects`
/// (each at `<root>/<directory>`). The launch directory is not registered unless a
/// project names it.
async fn world(seed: Seed<'_>) -> World {
    let dir = test_socket_dir::SplitDir::new();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("config")).unwrap();
    std::fs::create_dir_all(root.join("launch")).unwrap();
    let mut document = SidebarDocument::default();
    for (id, name, directory) in seed.projects {
        std::fs::create_dir_all(root.join(directory)).unwrap();
        document
            .sidebar
            .add_project(
                workspace_state::ProjectId::new(*id),
                *name,
                &root.join(directory),
            )
            .unwrap();
    }
    if let Some(layout) = seed.layout {
        document.sidebar.project_layout = LayoutSlot::from_value(layout);
    }
    let sidebar = store(&root);
    sidebar.write(&sidebar.lock().unwrap(), &document).unwrap();
    let core = open(&root, dir.sockets()).await;
    World { dir, root, core }
}

impl World {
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

    fn try_query(&self, query: WorkspaceQuery) -> Result<WorkspaceReply, WorkbenchError> {
        self.core
            .host
            .lock()
            .unwrap()
            .handle_query(
                &SessionId::new("test").unwrap(),
                &Query::Workspace(query),
                &local_desktop(),
            )
            .map(|reply| match reply {
                QueryReply::Workspace(reply) => reply,
                other => panic!("{other:?}"),
            })
    }

    fn layout(&self) -> ProjectLayoutView {
        match self.try_query(WorkspaceQuery::GetProjectLayout {}).unwrap() {
            WorkspaceReply::ProjectLayout(view) => *view,
            other => panic!("{other:?}"),
        }
    }

    /// `(id, display name)` as `list_projects` lists them.
    fn listed(&self) -> Vec<(String, String)> {
        match self
            .try_query(WorkspaceQuery::ListProjects(PageRequest::default()))
            .unwrap()
        {
            WorkspaceReply::Projects(page) => page
                .items
                .into_iter()
                .map(|p| (p.id.as_str().to_owned(), p.display_name))
                .collect(),
            other => panic!("{other:?}"),
        }
    }

    fn launch_project(&self) -> String {
        self.listed()
            .into_iter()
            .map(|(id, _)| id)
            .find(|id| id.starts_with("core-"))
            .expect("the launch project is listed")
    }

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

    fn register(&self, name: &str) -> String {
        let path = self.root.join(name);
        std::fs::create_dir_all(&path).unwrap();
        self.applied(WorkspaceCommand::RegisterProject(RegisterProject {
            name: name.into(),
            path: path.to_string_lossy().into_owned(),
        }))
        .project
        .expect("the registration names the project")
        .as_str()
        .to_owned()
    }

    fn start_conversation(&self, project: &str, thread: &str) {
        let send = SendChat {
            project: ProjectId::new(project).unwrap(),
            thread: ThreadId::new(thread).unwrap(),
            submission_id: SubmissionId::new(format!("sub-{thread}")).unwrap(),
            composer_role: ComposerRole::Worker,
            text: "hello".into(),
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
        .unwrap();
    }

    fn saved(&self) -> SidebarDocument {
        store(&self.root).read_unlocked().unwrap()
    }

    async fn close(mut self) {
        self.core.shutdown().await.unwrap();
    }
}

fn ids(view: &ProjectLayoutView) -> Vec<String> {
    view.uncategorized
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect()
}

fn category_projects(view: &ProjectLayoutView, name: &str) -> Vec<String> {
    view.categories
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("no category {name}"))
        .projects
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect()
}

fn wire(ids: &[&str]) -> Vec<ProjectId> {
    ids.iter().map(|id| ProjectId::new(*id).unwrap()).collect()
}

fn set(
    uncategorized: &[&str],
    categories: Vec<ProjectCategoryInput>,
    expected: Revision,
) -> WorkspaceCommand {
    WorkspaceCommand::SetProjectLayout(SetProjectLayout {
        uncategorized: wire(uncategorized),
        categories,
        expected_revision: expected,
    })
}

fn category(id: Option<&str>, name: &str, projects: &[&str]) -> ProjectCategoryInput {
    ProjectCategoryInput {
        id: id.map(str::to_owned),
        name: name.into(),
        projects: wire(projects),
    }
}

// H-base
#[tokio::test(flavor = "multi_thread")]
async fn a_launch_project_can_be_placed_without_being_registered_and_stays_after_a_restart() {
    let w = world(Seed {
        projects: &[("beta", "Beta", "beta")],
        layout: None,
    })
    .await;
    let launch = w.launch_project();
    let before = w.layout();
    assert_eq!(ids(&before), ["beta".to_owned(), launch.clone()]);
    let projects = w.saved().sidebar.projects;

    let done = w.applied(set(
        &["beta"],
        vec![category(None, "Work", &[&launch])],
        before.revision,
    ));
    assert!(done.changed);

    // The layout names the launch project; it registered nothing and granted nothing.
    let saved = w.saved();
    assert_eq!(saved.sidebar.projects, projects);
    let w = w.restart().await;
    let view = w.layout();
    assert_eq!(ids(&view), ["beta"]);
    assert_eq!(category_projects(&view, "Work"), [launch]);
    assert_eq!(view.revision, done.revision);
    assert_eq!(w.saved().sidebar.projects, projects);
    w.close().await;
}

// H-reg
#[tokio::test(flavor = "multi_thread")]
async fn a_project_registered_before_any_edit_goes_to_the_end_and_stays_there() {
    // The launch directory is Beta's, so the core lists exactly Beta and Delta.
    let w = world(Seed {
        projects: &[("beta", "Beta", "launch"), ("delta", "Delta", "delta")],
        layout: None,
    })
    .await;
    assert_eq!(ids(&w.layout()), ["beta", "delta"]);

    // "Alpha" sorts first by name, yet it is new.
    let alpha = w.register("Alpha");

    let expected = ["beta".to_owned(), "delta".to_owned(), alpha];
    assert_eq!(ids(&w.layout()), expected);
    let w = w.restart().await;
    assert_eq!(ids(&w.layout()), expected);
    w.close().await;
}

// H-reg-unplaced
#[tokio::test(flavor = "multi_thread")]
async fn registering_keeps_a_launch_project_the_saved_order_never_placed_before_the_new_one() {
    let w = world(Seed {
        projects: &[("beta", "Beta", "beta")],
        layout: Some(json!({"uncategorized": ["beta"]})),
    })
    .await;
    let launch = w.launch_project();
    assert_eq!(ids(&w.layout()), ["beta".to_owned(), launch.clone()]);

    let alpha = w.register("Alpha");

    let expected = ["beta".to_owned(), launch, alpha];
    assert_eq!(ids(&w.layout()), expected);
    let w = w.restart().await;
    assert_eq!(ids(&w.layout()), expected);
    w.close().await;
}

// H-thread-reg-keep
#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_in_a_launch_project_registers_it_without_moving_it() {
    let w = world(Seed {
        projects: &[("beta", "Beta", "beta")],
        layout: Some(json!({"uncategorized": ["beta"]})),
    })
    .await;
    let launch = w.launch_project();
    w.start_conversation(&launch, "first");

    assert!(
        w.saved()
            .sidebar
            .projects
            .iter()
            .any(|p| p.id.to_string() == launch),
        "the conversation registered the project"
    );
    let view = w.layout();
    assert_eq!(ids(&view), ["beta".to_owned(), launch.clone()]);
    let LayoutSlot::Saved(saved) = w.saved().sidebar.project_layout else {
        panic!("saved")
    };
    let saved: Vec<_> = saved.uncategorized.iter().map(|p| p.to_string()).collect();
    assert_eq!(saved, ["beta".to_owned(), launch]);
    w.close().await;

    // Nothing was ever saved: nothing is written now either.
    let w = world(Seed {
        projects: &[("beta", "Beta", "beta")],
        layout: None,
    })
    .await;
    let launch = w.launch_project();
    w.start_conversation(&launch, "first");
    assert_eq!(w.saved().sidebar.project_layout, LayoutSlot::Absent);
    w.close().await;
}

// H-display-name
#[tokio::test(flavor = "multi_thread")]
async fn the_unsaved_order_uses_the_names_list_projects_shows() {
    // `list_projects` cuts a name at 256 bytes, so these two tie there and are ordered
    // by id, while their saved names would order them the other way.
    let long = "b".repeat(300);
    let longer = format!("{}a", "b".repeat(256));
    let w = world(Seed {
        projects: &[("p-1", &long, "launch"), ("p-2", &longer, "second")],
        layout: None,
    })
    .await;
    let listed = w.listed();
    assert_eq!(listed[0].1, listed[1].1, "the display names tie");
    let mut expected = listed.clone();
    expected.sort_by_key(|(id, name)| (name.to_lowercase(), id.clone()));
    let expected: Vec<String> = expected.into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids(&w.layout()), expected);
    assert_eq!(expected, ["p-1", "p-2"]);
    w.close().await;
}

// H-conflict
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_made_before_another_client_registered_a_project_is_a_conflict() {
    let w = world(Seed {
        projects: &[("beta", "Beta", "launch")],
        layout: None,
    })
    .await;
    let seen = w.layout();
    let alpha = w.register("Alpha");
    let before = std::fs::read(store(&w.root).path()).unwrap();

    let stale = w.command(set(&["beta"], vec![], seen.revision));
    let WorkspaceResult::Rejected(WorkspaceRejection::Conflict { expected, actual }) = stale else {
        panic!("{stale:?}")
    };
    assert_eq!(expected, seen.revision);
    assert_eq!(actual, w.layout().revision);
    assert_eq!(std::fs::read(store(&w.root).path()).unwrap(), before);

    let now = w.layout();
    assert_eq!(ids(&now), ["beta".to_owned(), alpha]);
    w.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_is_applied_once_reported_unchanged_when_repeated_and_rejected_when_invalid() {
    let w = world(Seed {
        projects: &[("beta", "Beta", "launch"), ("delta", "Delta", "delta")],
        layout: None,
    })
    .await;
    let seen = w.layout();
    let applied = w.applied(set(
        &["delta"],
        vec![category(None, "Work", &["beta"])],
        seen.revision,
    ));
    assert!(applied.changed);
    let view = w.layout();
    assert_eq!(view.revision, applied.revision);
    assert_eq!(ids(&view), ["delta"]);
    let category_id = view.categories[0].id.clone();
    assert!(category_id.starts_with("cat-"));

    // The same layout again changes nothing.
    let same = || {
        set(
            &["delta"],
            vec![category(Some(&category_id), "Work", &["beta"])],
            applied.revision,
        )
    };
    assert!(!w.applied(same()).changed);

    let invalid = [
        set(&[], vec![category(None, "  ", &[])], applied.revision),
        set(
            &[],
            vec![category(Some("cat-nope"), "A", &[])],
            applied.revision,
        ),
        set(
            &["beta"],
            vec![category(None, "A", &["beta"])],
            applied.revision,
        ),
    ];
    for command in invalid {
        let WorkspaceResult::Rejected(WorkspaceRejection::Invalid { .. }) = w.command(command)
        else {
            panic!("an invalid edit must be rejected")
        };
    }
    assert_eq!(w.layout(), view);
    w.close().await;
}

// W-anom through the host: the rest of the sidebar stays usable.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_layout_is_reported_kept_by_other_writes_and_replaced_by_an_edit() {
    let raw = json!({"uncategorized": [], "surprise": true});
    let w = world(Seed {
        projects: &[("beta", "Beta", "launch"), ("delta", "Delta", "delta")],
        layout: Some(raw.clone()),
    })
    .await;
    let view = w.layout();
    assert!(view.unreadable.is_some());
    assert_eq!(ids(&view), ["beta", "delta"]);
    assert_eq!(w.listed().len(), 2, "the projects are still listed");

    // Registering does not touch what could not be read.
    let alpha = w.register("Alpha");
    let file: Value =
        serde_json::from_slice(&std::fs::read(store(&w.root).path()).unwrap()).unwrap();
    assert_eq!(file["project_layout"], raw);
    let view = w.layout();
    assert!(view.unreadable.is_some());
    assert!(ids(&view).contains(&alpha));

    // An edit replaces it.
    w.applied(set(&["delta", "beta", &alpha], vec![], view.revision));
    let view = w.layout();
    assert_eq!(view.unreadable, None);
    assert_eq!(ids(&view), ["delta".to_owned(), "beta".to_owned(), alpha]);
    w.close().await;
}

// H-limit
#[tokio::test(flavor = "multi_thread")]
async fn a_layout_over_the_limits_is_an_explicit_error_and_nothing_else_stops() {
    let categories: Vec<Value> = (0..=MAX_PROJECT_CATEGORIES)
        .map(|index| json!({"id": format!("cat-{index}"), "name": format!("C{index}")}))
        .collect();
    let w = world(Seed {
        projects: &[("beta", "Beta", "launch")],
        layout: Some(json!({"uncategorized": ["beta"], "categories": categories})),
    })
    .await;
    let before = std::fs::read(store(&w.root).path()).unwrap();
    let error = w
        .try_query(WorkspaceQuery::GetProjectLayout {})
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::LimitExceeded);
    assert_eq!(w.listed().len(), 1, "list_projects is not affected");
    assert_eq!(std::fs::read(store(&w.root).path()).unwrap(), before);
    w.close().await;

    let dir = test_socket_dir::SplitDir::new();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("config")).unwrap();
    std::fs::create_dir_all(root.join("launch")).unwrap();
    let mut document = SidebarDocument::default();
    for index in 0..=MAX_LAYOUT_PROJECTS {
        let directory = root.join(format!("p{index}"));
        std::fs::create_dir_all(&directory).unwrap();
        document
            .sidebar
            .add_project(
                workspace_state::ProjectId::new(format!("p{index}")),
                format!("P{index}"),
                &directory,
            )
            .unwrap();
    }
    let sidebar = store(&root);
    sidebar.write(&sidebar.lock().unwrap(), &document).unwrap();
    let before = std::fs::read(sidebar.path()).unwrap();
    let w = World {
        core: open(&root, dir.sockets()).await,
        dir,
        root,
    };
    let error = w
        .try_query(WorkspaceQuery::GetProjectLayout {})
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::LimitExceeded);
    assert!(!w.listed().is_empty(), "list_projects still answers");
    assert_eq!(std::fs::read(store(&w.root).path()).unwrap(), before);
    w.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_layout_change_is_announced_to_every_client() {
    let w = world(Seed {
        projects: &[("beta", "Beta", "launch")],
        layout: None,
    })
    .await;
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
    let seen = w.layout();
    w.applied(set(
        &["beta"],
        vec![category(None, "Work", &[])],
        seen.revision,
    ));
    loop {
        let envelope = events.recv().await.expect("the subscription is open");
        if matches!(
            envelope.event,
            workbench_protocol::events::UiEvent::Workspace(
                workbench_protocol::namespaces::WorkspaceEvent::WorkspaceChanged { .. }
            )
        ) {
            break;
        }
    }
    w.close().await;
}
