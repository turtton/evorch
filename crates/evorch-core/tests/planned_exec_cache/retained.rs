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

pub(super) fn prepare_competition(root: &Path, host: &workbench_host::bootstrap::BootstrappedHost) {
    use workbench_host::commands::{ComposerRole, ContinueInput, HostEvent, NoticeOutcome};
    save_unarchived_without_publication(root);
    let store = workspace_state::SidebarStore::new(root.join("config/sidebar.json"));
    let lease = store.lock().unwrap();
    let mut document = store.read(&lease).unwrap();
    // A pre-titled thread keeps auxiliary title generation out of the provider
    // script; only its ordinary Send and Continue should reach the mock.
    document
        .sidebar
        .create_thread(
            workspace_state::ThreadId::new("unrelated-history"),
            workspace_state::ProjectId::new("p"),
            "Other conversation",
        )
        .unwrap();
    store.write(&lease, &document).unwrap();
    drop(lease);
    let before = host
        .runtime
        .retained_waiting_endpoint("cache-thread")
        .unwrap();
    {
        let mut host = host.host.lock().unwrap();
        let service = host.service_mut();
        assert!(!service.bindings.chat_runs.contains_key("cache-thread"));
        let result = service.submit_automatic_continue_for_test(ContinueInput {
            project_root: Some(root.to_path_buf()),
            thread_id: "cache-thread".into(),
            composer_role: ComposerRole::Worker,
            automatic: true,
        });
        assert!(matches!(
            result.as_slice(),
            [HostEvent::ChatNotice {
                outcome: NoticeOutcome::NotApplied,
                ..
            }]
        ));
        assert!(!service.bindings.chat_runs.contains_key("cache-thread"));
    }
    let after = host
        .runtime
        .retained_waiting_endpoint("cache-thread")
        .unwrap();
    assert_eq!((after.0, after.2), (before.0, before.2));
    // The parent checks provider count at Ready and later checks the original
    // completion is still available to an explicit Continue.
    host.runtime
        .set_recovery_activation_probe(|boundary| {
            if boundary == runtime::RecoveryActivationBoundary::RetainedContinuationAck {
                println!("CACHE-RETAINED-ACK {{}}");
                std::io::stdout().flush().unwrap();
                let mut release = String::new();
                std::io::stdin().read_line(&mut release).unwrap();
                assert_eq!(release, "release-retained\n");
            }
            Ok(())
        })
        .unwrap();
}

pub(super) async fn competing_commands(
    side: &WorkbenchClient,
    socket: &Path,
    output: &mut impl BufRead,
    input: &mut impl Write,
    side_reply: &ReplyGate,
    retained_run: &str,
) {
    use workbench_client::ClientError;
    use workbench_protocol::{
        ErrorCode, RetryAdvice,
        namespaces::execution::{ExecutionQuery, ExecutionReply, RunRef},
        queries::{Query, QueryReply},
    };
    let thread = ThreadId::new("unrelated-history").unwrap();
    let Command::Conversation(ConversationCommand::SendChat(mut send)) = send("unrelated-history")
    else {
        unreachable!()
    };
    send.thread = thread.clone();
    let side_run = side
        .command(Command::Conversation(ConversationCommand::SendChat(send)))
        .await
        .unwrap()
        .run_id
        .unwrap();
    side_reply.complete_turn(side, side_run.as_str()).await;
    let mut stopped = side
        .subscribe(Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .await
        .unwrap();
    side.command(Command::Execution(ExecutionCommand::StopChat(
        StopChat::root_only(thread.clone(), side_run.clone()),
    )))
    .await
    .unwrap();
    loop {
        let event = stopped.next().await.expect("ordinary Stop completion");
        if matches!(event.event, UiEvent::Execution(ExecutionEvent::RunChanged { run })
            if run.id == side_run && run.phase == RunPhase::Cancelled)
        {
            break;
        }
    }
    stopped.unsubscribe().await.unwrap();
    let primary = connect_local(socket, "retained-primary", LocalSurface::Desktop).await;
    let wake = tokio::spawn(async move { primary.command(continue_chat()).await });
    checkpoint(output, Some("CACHE-RETAINED-ACK "));
    for request in [continue_chat(), send_as("rejected-inflight", true)] {
        assert!(matches!(
            side.command(request).await,
            Err(ClientError::Server(error))
                if error.code == ErrorCode::Busy && error.retry == RetryAdvice::SameRequest
        ));
    }
    let result = side
        .command(Command::Conversation(ConversationCommand::ContinueChat(
            ContinueChat {
                project: ProjectId::new("p").unwrap(),
                thread: thread.clone(),
                composer_role: ComposerRole::Orchestrator,
                model_preference: None,
            },
        )))
        .await
        .unwrap();
    assert_eq!(result.run_id.as_ref(), Some(&side_run));
    assert!(matches!(
        side.query(Query::Execution(ExecutionQuery::GetRun(RunRef {
            thread, run: side_run.clone(),
        })))
        .await
        .unwrap(),
        QueryReply::Execution(ExecutionReply::Run(detail)) if detail.summary.id == side_run
    ));
    input.write_all(b"release-retained\n").unwrap();
    input.flush().unwrap();
    assert_eq!(
        wake.await.unwrap().unwrap().run_id.unwrap().as_str(),
        retained_run
    );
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

pub(super) async fn reject_invalid_fork_seed(
    client: &WorkbenchClient,
    mock: &StreamingMockOpenAi,
    db: &rusqlite::Connection,
    retained_run: &str,
) {
    use workbench_client::ClientError;
    use workbench_protocol::{ErrorCode, wire::MessageCount};
    let submission = "unpublished-fork-boundary";
    let Command::Conversation(ConversationCommand::SendChat(mut send)) = send_as(submission, true)
    else {
        unreachable!()
    };
    send.fork_seed = Some(ForkSeed {
        source_run_id: RunId::new(retained_run).unwrap(),
        context_len: MessageCount(i64::MAX as u64),
    });
    let incarnation = || {
        db.query_row(
            "SELECT incarnation FROM resume_intents WHERE run_id = ?1",
            [retained_run],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    };
    let before = incarnation();
    let provider_count = provider_requests(mock).len();
    assert!(matches!(
        client.command(Command::Conversation(ConversationCommand::SendChat(send))).await,
        Err(ClientError::Server(error)) if error.code == ErrorCode::InvalidRequest
            && error.message.contains("did not publish this turn boundary")
    ));
    assert_eq!(incarnation(), before);
    let recorded: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM host_chat_submissions WHERE submission_id = ?1)",
            [submission],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!recorded);
    assert_eq!(provider_requests(mock).len(), provider_count);
}

pub(super) fn continue_chat() -> Command {
    Command::Conversation(ConversationCommand::ContinueChat(ContinueChat {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new("cache-thread").unwrap(),
        composer_role: ComposerRole::Worker,
        model_preference: None,
    }))
}

pub(super) async fn stop_chat(client: &WorkbenchClient, run: &str) {
    client
        .command(Command::Execution(ExecutionCommand::StopChat(
            StopChat::root_only(
                ThreadId::new("cache-thread").unwrap(),
                RunId::new(run).unwrap(),
            ),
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
        false,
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
