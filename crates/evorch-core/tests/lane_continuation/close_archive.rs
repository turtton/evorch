use super::*;
use storage::thread_retention::NANOS_PER_DAY;
use workbench_host::attachments::NativeAttachment;
use workbench_protocol::{
    namespaces::workspace::{
        FamilyIdentity, SetFamilyArchived, WorkspaceRejection, WorkspaceResult,
    },
    wire::Revision,
};

fn draft(id: &str) -> NativeAttachment {
    NativeAttachment {
        draft_id: id.into(),
        filename: "evidence.txt".into(),
        media_type: "text/plain".into(),
        bytes: b"evidence".to_vec(),
    }
}

fn upload(core: &Core, thread: &str, id: &str) -> workbench_protocol::commands::AttachmentRef {
    core.boot
        .host
        .lock()
        .unwrap()
        .attachment_writer(&core.config_dir, thread)
        .unwrap()
        .upload(draft(id))
        .unwrap()
}

fn archive(
    core: &Core,
    thread: &str,
    key: &str,
    revision: u64,
    archived: bool,
    request: &str,
) -> WorkspaceResult {
    let reply = core
        .backend
        .request(
            RequestEnvelope {
                request_id: RequestId::new(request).unwrap(),
                session_id: SessionId::new("session").unwrap(),
                body: RequestBody::Command(Command::Workspace(
                    WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
                        thread: ThreadId::new(thread).unwrap(),
                        archived,
                        expected_family: FamilyIdentity {
                            key: ThreadId::new(key).unwrap(),
                            membership_epoch: 0,
                        },
                        expected_revision: Revision(revision),
                    }),
                )),
            },
            Provenance::human(Surface::Cli, ClientId::new("client").unwrap()),
        )
        .result;
    let ReplyResult::Success(ReplyPayload::Command(reply)) = reply else {
        panic!("{reply:?}");
    };
    match reply.result.map(|result| *result) {
        Some(CommandResult::Workspace(result)) => result,
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_archives_only_one_lane_and_existing_attachment_input_delivers_before_projection() {
    let mut core = Core::open().await;
    let lead = core.send("lead", LEAD, ComposerRole::Orchestrator, "coordinate");
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let rt = core.boot.runtime.clone();
    let a = rt.open_lane(lead, "a", brief()).unwrap();
    let b = rt.open_lane(lead, "b", brief()).unwrap();
    core.phase(&[a.root_run_id, b.root_run_id], AgentRunPhase::Waiting)
        .await;
    let uploaded = upload(&core, &a.thread_id, "a-before-close");
    upload(&core, LEAD, "lead-before-close");
    upload(&core, &b.thread_id, "b-before-close");
    let root = rt.attachment_root().unwrap();
    let b_files = root.files(&b.thread_id).unwrap().path().to_path_buf();
    let lead_files = root.files(LEAD).unwrap().path().to_path_buf();
    let lead_scratch = core.boot.scratch.thread_dir(LEAD);
    let b_scratch = core.boot.scratch.thread_dir(&b.thread_id);
    let db = storage::Database::open(core.boot.storage_config()).unwrap();
    let lead_revision = db.thread(LEAD).unwrap().unwrap().archive_revision;

    core.report_ready(a.root_run_id, "ready to close");
    core.phase(&[a.root_run_id], AgentRunPhase::Waiting).await;
    let before = core
        .boot
        .storage_writer()
        .lane_close_context(a.lane_id.clone())
        .unwrap();
    let closed = rt
        .close_lane(
            lead,
            close_request(
                &a.lane_id,
                before.latest_ready_seq.unwrap(),
                before.management_revision,
                before.request_revision,
            ),
        )
        .unwrap();
    core.boot.enable_retention_producers_for_test().unwrap();
    let report = core.boot.tick_retention_for_test(closed.at_ns).unwrap();
    assert!(report.failures.is_empty(), "{report:?}");
    let a_row = db.thread(&a.thread_id).unwrap().unwrap();
    assert!(a_row.archived);
    assert_eq!(a_row.archived_at_ns, Some(closed.at_ns));
    assert_eq!(
        lead_revision,
        db.thread(LEAD).unwrap().unwrap().archive_revision
    );
    assert!(!db.thread(&b.thread_id).unwrap().unwrap().archived);
    let attachments = workbench_host::attachments::AttachmentService::new(root.clone());
    let project = ProjectId::new(a_row.project_id.unwrap()).unwrap();
    let a_thread = ThreadId::new(&a.thread_id).unwrap();
    assert!(
        attachments
            .references(&project, &a_thread, std::slice::from_ref(&uploaded.id))
            .is_ok()
    );
    assert!(
        core.boot
            .host
            .lock()
            .unwrap()
            .attachment_writer(&core.config_dir, &a.thread_id)
            .unwrap()
            .upload(draft("standalone"))
            .is_err()
    );
    assert_eq!(
        db.close_projection(&a.lane_id)
            .unwrap()
            .unwrap()
            .archive_at_ns,
        Some(closed.at_ns)
    );

    for (index, (key, rev, archived)) in [
        (a.thread_id.as_str(), 0, false),
        (LEAD, 100, false),
        (LEAD, 100, true),
        (a.thread_id.as_str(), 0, true),
    ]
    .into_iter()
    .enumerate()
    {
        let result = archive(
            &core,
            &a.thread_id,
            key,
            rev,
            archived,
            &format!("invalid-{index}"),
        );
        assert!(
            matches!(
                result,
                WorkspaceResult::Rejected(
                    WorkspaceRejection::FamilyChanged { .. } | WorkspaceRejection::Conflict { .. }
                )
            ),
            "{result:?}"
        );
    }
    assert!(matches!(
        archive(&core, &a.thread_id, LEAD, 0, false, "noop"),
        WorkspaceResult::Applied(applied) if !applied.changed
    ));
    for path in [&lead_files, &b_files, &lead_scratch, &b_scratch] {
        assert!(path.is_dir(), "{path:?}");
    }
    assert_eq!(
        lead_revision,
        db.thread(LEAD).unwrap().unwrap().archive_revision
    );
    assert!(
        attachments
            .references(&project, &a_thread, std::slice::from_ref(&uploaded.id))
            .is_ok()
    );

    let ReplyPayload::Command(reply) = core.request(
        "attached-input",
        RequestBody::Command(Command::Conversation(ConversationCommand::SendChat(
            SendChat {
                project,
                thread: a_thread,
                submission_id: SubmissionId::new("attached-input").unwrap(),
                composer_role: ComposerRole::Worker,
                text: FOLLOW_UP.into(),
                skills: vec![],
                attachments: vec![uploaded.id],
                model_preference: None,
                fork_seed: None,
            },
        ))),
    ) else {
        panic!("expected acceptance");
    };
    assert_eq!(reply.run_id.unwrap().as_str(), a.root_run_id.to_string());
    core.phase(&[a.root_run_id], AgentRunPhase::Waiting).await;
    assert_eq!(
        core.runs_that_saw(FOLLOW_UP),
        vec![a.root_run_id.to_string()]
    );
    assert_eq!(
        db.close_projection(&a.lane_id)
            .unwrap()
            .unwrap()
            .archive_at_ns,
        None
    );
    assert_eq!(
        db.pending_close_projection_after(None).unwrap(),
        Some(a.lane_id.clone())
    );
    assert!(db.thread(&a.thread_id).unwrap().unwrap().archived);
    // Both cleanup callers must keep current contents while the mirror and
    // saved sidebar still show the standing close.
    core.boot
        .host
        .lock()
        .unwrap()
        .reconcile_attachments()
        .unwrap();
    assert!(root.files(&a.thread_id).unwrap().path().is_dir());
    let a_scratch = core.boot.scratch.thread_dir(&a.thread_id);
    assert!(a_scratch.is_dir());
    core.boot.scratch_archive.hint(&a.thread_id);
    core.boot.scratch_archive.barrier().recv().unwrap();
    assert!(a_scratch.is_dir());
    // The manual tick, not model delivery, consumes the pending unarchive.
    for _ in 0..2 {
        core.boot
            .tick_retention_for_test(closed.at_ns + NANOS_PER_DAY)
            .unwrap();
    }
    let restored = db.thread(&a.thread_id).unwrap().unwrap();
    assert!(!restored.archived);
    assert!(root.files(&a.thread_id).unwrap().path().is_dir());
    assert!(restored.archive_revision > a_row.archive_revision);
    assert_eq!(
        lead_revision,
        db.thread(LEAD).unwrap().unwrap().archive_revision
    );

    core.report_ready(a.root_run_id, "ready again");
    core.phase(&[a.root_run_id], AgentRunPhase::Waiting).await;
    let next = core
        .boot
        .storage_writer()
        .lane_close_context(a.lane_id.clone())
        .unwrap();
    rt.close_lane(
        lead,
        close_request(
            &a.lane_id,
            next.latest_ready_seq.unwrap(),
            next.management_revision,
            next.request_revision,
        ),
    )
    .unwrap();
    assert!(matches!(
        archive(&core, &a.thread_id, LEAD, 0, true, "manual-archive"),
        WorkspaceResult::Applied(applied) if applied.changed
    ));
    for id in [LEAD, a.thread_id.as_str(), b.thread_id.as_str()] {
        assert!(db.thread(id).unwrap().unwrap().archived);
    }
    assert!(!lead_files.exists() && !b_files.exists());
    core.boot.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_leaves_files_in_use_and_due_lane_cannot_delete_its_active_lead() {
    use storage::thread_retention::{
        BindingInput, RetentionInput, ThreadRetentionPolicy,
        online::{OnlineBudget, OnlineOutcome, OnlineRequest},
    };
    let mut core = Core::open().await;
    let lead = core.send("lead", LEAD, ComposerRole::Orchestrator, "coordinate");
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let rt = core.boot.runtime.clone();
    let lane = rt.open_lane(lead, "active", brief()).unwrap();
    core.phase(&[lane.root_run_id], AgentRunPhase::Waiting)
        .await;
    upload(&core, &lane.thread_id, "in-use");
    let path = rt
        .attachment_root()
        .unwrap()
        .files(&lane.thread_id)
        .unwrap()
        .path()
        .to_path_buf();
    let scratch = core.boot.scratch.thread_dir(&lane.thread_id);

    let (entered, wait_entered) = tokio::sync::oneshot::channel();
    let (release, wait_release) = tokio::sync::oneshot::channel();
    core.model.blocked.lock().unwrap().insert(
        lane.root_run_id.to_string(),
        BlockedTurn {
            entered,
            release: wait_release,
        },
    );
    rt.send_message(lane.root_run_id, "hold this turn".into())
        .unwrap();
    wait_entered.await.unwrap();
    let context = core
        .boot
        .storage_writer()
        .lane_close_context(lane.lane_id.clone())
        .unwrap();
    let closed = core
        .boot
        .host
        .lock()
        .unwrap()
        .close_lane_human(
            runtime::lane_close::HumanLaneCloseRequest {
                lane_id: lane.lane_id.clone(),
                ready_seq: None,
                discard: true,
                expected_management_revision: context.management_revision,
                expected_request_revision: context.request_revision,
                note: "no longer needed".into(),
                surface: "cli".into(),
                client_id: None,
            },
            &Provenance::human(Surface::Cli, ClientId::new("client").unwrap()),
        )
        .unwrap();
    core.boot.enable_retention_producers_for_test().unwrap();
    let now = closed.at_ns + 2 * NANOS_PER_DAY;
    let first = core.boot.tick_retention_for_test(now).unwrap();
    assert!(first.failures.is_empty(), "{first:?}");
    let blocked = core.boot.tick_retention_for_test(now).unwrap();
    core.boot.scratch_archive.barrier().recv().unwrap();
    assert!(
        blocked.holds.contains_key("AttachmentCleanupPending"),
        "{blocked:?}"
    );
    assert!(path.is_dir() && scratch.is_dir());

    let db = storage::Database::open(core.boot.storage_config()).unwrap();
    let OnlineOutcome::Ready(expected) = db
        .retention_online_closure(&lane.thread_id, OnlineBudget::default())
        .unwrap()
    else {
        panic!("no closure for due lane");
    };
    assert!(expected.threads.iter().any(|id| id == LEAD));
    let binding = db.retention_binding().unwrap().unwrap();
    let store = workspace_state::SidebarStore::new(core.config_dir.join("sidebar.json"));
    let document = store.read_unlocked().unwrap();
    let input = RetentionInput {
        threads: workbench_host::areas::workspace::sidebar_threads(&document.sidebar),
        sidebar_path: binding.sidebar_path.clone(),
        ownership_root: binding.ownership_root.clone(),
        now_ns: now,
    };
    let request = OnlineRequest {
        db_identity: db.retention_identity().unwrap(),
        seed: lane.thread_id.clone(),
        expected,
        input,
        policy: ThreadRetentionPolicy {
            archived_delete_after_days: 1,
            ..Default::default()
        },
        binding: BindingInput {
            sidebar_path: binding.sidebar_path,
            ownership_root: binding.ownership_root,
        },
    };
    assert_eq!(
        db.retention_online_prepare(&request, OnlineBudget::default())
            .unwrap(),
        OnlineOutcome::Hold("MemberNotArchived")
    );

    release.send(()).unwrap();
    core.phase(&[lane.root_run_id], AgentRunPhase::Waiting)
        .await;
    // Scan and cleanup each run on alternate ticks, with one cursor wrap.
    for _ in 0..4 {
        core.boot.tick_retention_for_test(now).unwrap();
    }
    core.boot.scratch_archive.barrier().recv().unwrap();
    assert!(!path.exists() && !scratch.exists());
    assert!(db.thread(LEAD).unwrap().is_some());
    core.boot.shutdown().await.unwrap();
}
