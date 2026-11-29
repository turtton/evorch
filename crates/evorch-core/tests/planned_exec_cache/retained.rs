use super::*;
use workbench_client::restart::{
    confirmation::confirm,
    intent::{TargetSelector, plan_restart, request_restart},
    session::RestartAdmin,
};
use workbench_protocol::{
    handshake::LocalSurface,
    namespaces::{ExecutionCommand, lifecycle::AdminId},
};

pub(super) fn fixture_database(root: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(root.join("config/evorch-events.db")).unwrap()
}

pub(super) fn save_unarchived_without_publication(root: &Path) {
    let store = workspace_state::SidebarStore::new(root.join("config/sidebar.json"));
    let lease = store.lock().unwrap();
    let mut document = store.read(&lease).unwrap();
    let thread = workspace_state::ThreadId::new("cache-thread");
    // Seed the observable result of exhausting Workspace's binding reads,
    // without modifying the product scheduler or its budgets.
    assert!(
        document
            .sidebar
            .set_family_archived(&thread, false, 0)
            .unwrap()
    );
    store.write(&lease, &document).unwrap();
    let revision = document.sidebar.resolve_states()[&thread].archive_revision;
    assert_eq!(fixture_database(root).execute(
        "UPDATE threads SET archived=0, archived_at_ns=NULL, archive_revision=?1 WHERE thread_id='cache-thread'",
        [revision],
    ).unwrap(), 1);
}

pub(super) async fn retained_binding_follows_saved_archive_not_cleanup_reply(
    client: &WorkbenchClient,
    attachments: &Path,
    fail_cleanup: bool,
) {
    use workbench_client::ClientError;
    use workbench_protocol::{
        ErrorCode,
        namespaces::workspace::{WorkspaceRejection, WorkspaceResult},
    };
    let stale = archive_request(client, true, true).await;
    assert!(matches!(stale, WorkspaceResult::Rejected(_)), "{stale:?}");
    // A stale save must leave the current binding: Continue reaches the
    // injected writer rejection, not a missing-binding or archived refusal.
    assert!(matches!(
        client.command(continue_chat()).await,
        Err(ClientError::Server(error)) if error.code == ErrorCode::StorageUnavailable
    ));
    if fail_cleanup {
        let root = sandbox::attachments::AttachmentRoot::at(attachments.into());
        let files = root.files("cache-thread").unwrap();
        // One entry beyond the bounded remover's budget is deterministic even
        // when the test process has permission to remove every file.
        for n in 0..4097 {
            std::fs::File::create(files.path().join(n.to_string())).unwrap();
        }
    }
    let saved = archive_request(client, true, false).await;
    assert!(
        matches!(
            (fail_cleanup, &saved),
            (
                true,
                WorkspaceResult::Rejected(WorkspaceRejection::StorageFailed { .. })
            ) | (false, WorkspaceResult::Applied(_))
        ),
        "{saved:?}"
    );
    // A request that starts on an archived B0 is fenced. A stale B1 would
    // instead reach the delivery revalidation and return a retryable Busy.
    let refused = client.command(continue_chat()).await.unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("retained conversation is archived"),
        "{refused:?}"
    );
    if fail_cleanup {
        let root = sandbox::attachments::AttachmentRoot::at(attachments.into());
        let _lease = root.try_lock_thread("cache-thread").unwrap();
        root.remove_thread("cache-thread").unwrap();
    }
}

pub(super) fn provider_requests(mock: &StreamingMockOpenAi) -> Vec<Value> {
    mock.recorded_requests()
        .into_iter()
        .filter(|r| r.path == "/v1/chat/completions")
        .map(|r| r.body)
        .collect()
}

pub(super) fn continue_chat() -> Command {
    Command::Conversation(ConversationCommand::ContinueChat(ContinueChat {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new("cache-thread").unwrap(),
        composer_role: ComposerRole::Worker,
        model_preference: None,
    }))
}

pub(super) async fn stop_chat(client: &WorkbenchClient) {
    client
        .command(Command::Execution(ExecutionCommand::StopChat(
            ThreadTarget {
                thread: ThreadId::new("cache-thread").unwrap(),
            },
        )))
        .await
        .unwrap();
}

pub(super) async fn connect_local(
    socket: &Path,
    name: &str,
    surface: LocalSurface,
) -> WorkbenchClient {
    let mut config = ClientConfig::new(
        ClientId::new(name).unwrap(),
        BuildInfo {
            name: name.into(),
            version: "1".into(),
            revision: None,
        },
    );
    config.local_surface = Some(surface);
    WorkbenchClient::connect(UnixTransport::connect(socket).await.unwrap(), config)
        .await
        .unwrap()
}

pub(super) async fn request_successor(socket: &Path) -> WorkbenchClient {
    let cli = connect_local(socket, "pending-restart", LocalSurface::Cli).await;
    let admin = RestartAdmin::new(&cli);
    let target = TargetSelector::parse("successor").unwrap();
    let binding = plan_restart(
        &admin.targets().await.unwrap(),
        &target,
        AdminId::new("pending-child-restart").unwrap(),
    )
    .unwrap();
    admin
        .send(request_restart(
            binding,
            confirm(false, true, false).unwrap(),
        ))
        .await
        .unwrap();
    cli
}
