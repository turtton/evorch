use super::*;
use runtime::scratch::archive::CleanupTarget;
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

const MAX_RETENTION_PROGRESS_TICKS: usize = 64;

fn tick_until_report(
    core: &Core,
    now_ns: i64,
    reports: &mut Vec<workbench_host::thread_retention::RetentionReport>,
    mut reached: impl FnMut(&workbench_host::thread_retention::RetentionReport) -> bool,
) -> bool {
    for _ in 0..MAX_RETENTION_PROGRESS_TICKS {
        let report = core.boot.tick_retention_for_test(now_ns).unwrap();
        let reached = reached(&report);
        reports.push(report);
        if reached {
            return true;
        }
    }
    false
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

// Waiting is published before the run releases its scratch usage. The
// completed-turn event is emitted after that release for an interactive turn.
async fn completed_turn(core: &mut Core, run: RunId) {
    let id = run.to_string();
    loop {
        match core.events.recv().await.unwrap().kind {
            EventKind::Lifecycle(LifecycleEvent::TurnCompleted { run_id, .. }) if run_id == id => {
                return;
            }
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to,
                reason,
                ..
            }) if run_id == id => assert!(
                !matches!(
                    to,
                    AgentRunPhase::Error | AgentRunPhase::Done | AgentRunPhase::Stopped
                ),
                "{run_id} ended before the turn completed: {to:?} {reason:?}"
            ),
            _ => {}
        }
    }
}

async fn closed_lane_before_projection() -> (
    Core,
    runtime::lanes::LaneOpened,
    i64,
    workbench_protocol::commands::AttachmentRef,
) {
    closed_lane_in(Core::open().await).await
}

async fn closed_lane_in(
    mut core: Core,
) -> (
    Core,
    runtime::lanes::LaneOpened,
    i64,
    workbench_protocol::commands::AttachmentRef,
) {
    let lead = core.send("lead", LEAD, ComposerRole::Orchestrator, "coordinate");
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let rt = core.boot.runtime.clone();
    let lane = rt.open_lane(lead, "a", brief()).unwrap();
    completed_turn(&mut core, lane.root_run_id).await;
    let attachment = upload(&core, &lane.thread_id, "before-close");
    core.report_ready(lane.root_run_id, "ready to close");
    completed_turn(&mut core, lane.root_run_id).await;
    let before = core
        .boot
        .storage_writer()
        .lane_close_context(lane.lane_id.clone())
        .unwrap();
    let closed = rt
        .close_lane(
            lead,
            close_request(
                &lane.lane_id,
                before.latest_ready_seq.unwrap(),
                before.management_revision,
                before.request_revision,
            ),
        )
        .unwrap();
    // A Ready notification can start a new lead turn. Attachment
    // cleanup checks scratch usage across all runs, so stop the lead and wait
    // for it to finish before arranging the intended cleanup race.
    rt.stop(lead, runtime::StopScope::SelfOnly).unwrap();
    core.phase(&[lead], AgentRunPhase::Stopped).await;
    rt.wait_retention_task(lead).await.unwrap();
    core.boot.enable_retention_producers_for_test().unwrap();
    // The close only starts the grace; the owner decides the archive when it ends.
    (core, lane, closed.at_ns + NANOS_PER_DAY, attachment)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_backfills_and_projects_a_preexisting_close_then_reclaims_scratch() {
    let (mut core, lane, _, _) = closed_lane_before_projection().await;
    let config = core.boot.storage_config().clone();
    let scratch = core.boot.scratch.thread_dir(&lane.thread_id);
    std::fs::write(scratch.join("evidence"), "legacy scratch").unwrap();
    core.boot.shutdown().await.unwrap();
    let Core {
        boot,
        backend,
        config_dir,
        _dir: dir,
        ..
    } = core;
    drop(backend);
    drop(boot);

    // Model the old writer: preserve its close evidence but omit the archive
    // reason and its pending bit. No production writer is open during fixture setup.
    {
        let mut conn = rusqlite::Connection::open(&config.db_path).unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute(
            "INSERT OR REPLACE INTO lane_closes(close_id,lane_id,verification_id,kind,payload)
             SELECT c.close_id,c.lane_id,c.verification_id,c.kind,c.payload
             FROM lane_closes c JOIN lanes l ON c.close_id=l.current_close_id
             WHERE l.lane_id=?1",
            [&lane.lane_id],
        )
        .unwrap();
        tx.execute(
            "UPDATE lanes SET close_projection_pending=0 WHERE lane_id=?1",
            [&lane.lane_id],
        )
        .unwrap();
        // Undo the newer schemas before replaying from v89.
        tx.execute_batch(concat!(
            include_str!("../../../../storage/undo/undo_v138.sql"),
            include_str!("../../../../storage/undo/undo_v137.sql"),
            include_str!("../../../../storage/undo/undo_v135.sql"),
            include_str!("../../../../storage/undo/undo_v134.sql"),
            include_str!("../../../../storage/undo/undo_v133.sql"),
            include_str!("../../../../storage/undo/undo_v132.sql"),
            include_str!("../../../../storage/undo/undo_v131.sql"),
            include_str!("../../../../storage/undo/undo_v130.sql"),
            include_str!("../../../../storage/undo/undo_v129.sql"),
            include_str!("../../../../storage/undo/undo_v128.sql"),
            include_str!("../../../../storage/undo/undo_v127.sql"),
            include_str!("../../../../storage/undo/undo_v126.sql"),
            include_str!("../../../../storage/undo/undo_v125.sql"),
            include_str!("../../../../storage/undo/undo_v124.sql"),
            include_str!("../../../../storage/undo/undo_v123.sql"),
            include_str!("../../../../storage/undo/undo_v122.sql"),
            include_str!("../../../../storage/undo/undo_v121.sql"),
            include_str!("../../../../storage/undo/undo_v120.sql"),
            include_str!("../../../../storage/undo/undo_v119.sql"),
            include_str!("../../../../storage/undo/undo_v118.sql"),
            include_str!("../../../../storage/undo/undo_v117.sql"),
            include_str!("../../../../storage/undo/undo_v116.sql"),
            include_str!("../../../../storage/undo/undo_v115.sql"),
            include_str!("../../../../storage/undo/undo_v114.sql"),
            include_str!("../../../../storage/undo/undo_v113.sql"),
            include_str!("../../../../storage/undo/undo_v112.sql"),
            include_str!("../../../../storage/undo/undo_v111.sql"),
            include_str!("../../../../storage/undo/undo_v110.sql"),
            include_str!("../../../../storage/undo/undo_v109.sql"),
            include_str!("../../../../storage/undo/undo_v108.sql"),
            include_str!("../../../../storage/undo/undo_v107.sql")
        ))
        .unwrap();
        tx.execute_batch(include_str!("../../../../storage/undo/undo_v106.sql"))
            .unwrap();
        tx.execute_batch(include_str!("../../../../storage/undo/undo_v105.sql"))
            .unwrap();
        tx.execute_batch(include_str!("../../../../storage/undo/undo_v104.sql"))
            .unwrap();
        tx.execute_batch(include_str!("../../../../storage/undo/undo_v103.sql"))
            .unwrap();
        tx.execute_batch(include_str!("../../../../storage/undo/undo_v102.sql"))
            .unwrap();
        tx.execute_batch(include_str!("../../../../storage/undo/undo_v101.sql"))
            .unwrap();
        tx.execute_batch(include_str!("../../../../storage/undo/undo_v100.sql"))
            .unwrap();
        tx.execute_batch(include_str!("../../../../storage/undo/undo_v99.sql"))
            .unwrap();
        tx.execute_batch(include_str!("../../../../storage/undo/undo_v98.sql"))
            .unwrap();
        tx.execute_batch(include_str!("../../../../storage/src/migrations/v5.sql"))
            .unwrap();
        tx.execute_batch(include_str!("../../../../storage/undo/undo_v96.sql"))
            .unwrap();
        tx.execute_batch(
            "ALTER TABLE usage_requests DROP COLUMN context_tokens;
             DROP INDEX idx_events_state_changed_by_run;
             ALTER TABLE pull_request_snapshots DROP COLUMN display_body;
             DROP TABLE conversation_plan_links;",
        )
        .unwrap();
        tx.pragma_update(None, "user_version", 89).unwrap();
        tx.commit().unwrap();
    }
    // Suppress the separate exclusive boot sweep so only the close owner can
    // reclaim this scratch. The shared lease does not register scratch usage.
    let shared =
        storage::shared_with_wait(&config.db_path, dir.sockets(), std::time::Duration::ZERO)
            .unwrap();
    let mut boot = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: config_dir.clone(),
            project_root: config_dir,
            ownership_root: dir.sockets().to_path_buf(),
        },
        TestSeams {
            model: Arc::new(Model::default()),
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap();
    drop(shared);
    assert_eq!(
        std::fs::read_to_string(scratch.join("evidence")).unwrap(),
        "legacy scratch"
    );
    let db = storage::Database::open_read_only(&config.db_path).unwrap();
    let at_ns = db
        .close_projection(&lane.lane_id)
        .unwrap()
        .unwrap()
        .archive_at_ns
        .expect("startup backfilled the close");
    assert_eq!(
        db.pending_close_projection_after(None).unwrap().as_deref(),
        Some(lane.lane_id.as_str())
    );
    boot.enable_retention_producers_for_test().unwrap();
    let report = boot.tick_retention_for_test(at_ns).unwrap();
    assert!(report.failures.is_empty(), "{report:?}");
    assert_eq!(report.scratch_hints, 1, "{report:?}");
    assert_eq!(db.pending_close_projection_after(None).unwrap(), None);
    let row = db.thread(&lane.thread_id).unwrap().unwrap();
    assert!(row.archived);
    assert_eq!(row.archived_at_ns, Some(at_ns));
    boot.scratch_archive.barrier().recv().unwrap();
    assert!(!scratch.exists(), "released scratch should be detached");
    boot.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accepted_input_after_attachment_check_keeps_existing_attachment() {
    let (mut core, lane, now, attachment) = closed_lane_before_projection().await;
    let db = storage::Database::open(core.boot.storage_config()).unwrap();
    let projection = core.boot.tick_retention_for_test(now).unwrap();
    let row = db.thread(&lane.thread_id).unwrap().unwrap();
    assert!(row.archived, "{projection:?}");
    let writer = core.boot.storage_writer().clone();
    let run_id = lane.root_run_id.to_string();
    let (committed, receipt) = std::sync::mpsc::channel();
    core.boot
        .scratch
        .before_next_close_cleanup_for_test(CleanupTarget::Attachments, move || {
            // Commit via the host receipt writer, with no attachment lock or
            // run/shell registration to incidentally invalidate the usage snapshot.
            writer
                .append_host_input_accepted(
                    &[],
                    &[],
                    None,
                    &storage::HostInputReceipt {
                        provenance: storage::HostInputProvenance::User,
                        prompt_id: "cleanup-race-input".into(),
                        run_id: run_id.clone(),
                        root_run_id: run_id,
                        text: "Continue without attachments".into(),
                        status: storage::HostInputStatus::Accepted,
                        reason: None,
                        accepted_at_ns: now + 1,
                        status_at_ns: now + 1,
                        evidence_id: None,
                    },
                )
                .unwrap();
            committed.send(()).unwrap();
        });
    let report = core.boot.tick_retention_for_test(now).unwrap();
    assert_eq!(
        receipt.try_recv(),
        Ok(()),
        "cleanup hook did not run: {report:?}"
    );
    assert_eq!(
        core.boot
            .storage_writer()
            .current_lane_close(lane.lane_id.clone())
            .unwrap(),
        None
    );
    assert!(db.thread(&lane.thread_id).unwrap().unwrap().archived);
    assert!(
        report.holds.contains_key("AttachmentCleanupPending"),
        "{report:?}"
    );
    assert_eq!(report.attachment_calls, 0);
    let service = workbench_host::attachments::AttachmentService::new(
        core.boot.runtime.attachment_root().unwrap(),
    );
    assert!(
        service
            .references(
                &ProjectId::new(row.project_id.unwrap()).unwrap(),
                &ThreadId::new(&lane.thread_id).unwrap(),
                &[attachment.id],
            )
            .is_ok()
    );
    core.boot.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revised_brief_after_scratch_check_keeps_existing_scratch() {
    let (mut core, lane, now, _) = closed_lane_before_projection().await;
    let dir = core.boot.scratch.thread_dir(&lane.thread_id);
    let file = dir.join("keep-after-release");
    std::fs::write(&file, "scratch evidence").unwrap();
    let db = storage::Database::open(core.boot.storage_config()).unwrap();
    let record = db.lane(&lane.lane_id).unwrap().unwrap();
    let mut revised = record.brief;
    revised.objective = "Use the existing scratch evidence".into();
    let writer = core.boot.storage_writer().clone();
    let lane_id = lane.lane_id.clone();
    let (revised_tx, revised_rx) = std::sync::mpsc::channel();
    core.boot
        .scratch
        .before_next_close_cleanup_for_test(CleanupTarget::Scratch, move || {
            writer
                .revise_lane_brief(&lane_id, record.brief_revision, revised, now + 1)
                .unwrap();
            revised_tx.send(()).unwrap();
        });
    let projected = core.boot.tick_retention_for_test(now).unwrap();
    assert_eq!(projected.scratch_hints, 1, "{projected:?}");
    core.boot.scratch_archive.barrier().recv().unwrap();
    assert_eq!(
        revised_rx.try_recv(),
        Ok(()),
        "the scratch cleanup reached its final fence: {projected:?}"
    );
    assert_eq!(
        core.boot
            .storage_writer()
            .current_lane_close(lane.lane_id.clone())
            .unwrap(),
        None
    );
    assert!(db.thread(&lane.thread_id).unwrap().unwrap().archived);
    assert_eq!(std::fs::read_to_string(file).unwrap(), "scratch evidence");
    core.boot.shutdown().await.unwrap();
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
    let decided_at = closed.at_ns + NANOS_PER_DAY;
    let early = core.boot.tick_retention_for_test(decided_at - 1).unwrap();
    assert!(early.failures.is_empty(), "{early:?}");
    assert!(
        !db.thread(&a.thread_id).unwrap().unwrap().archived,
        "a close archives nothing within its grace"
    );
    assert_eq!(early.closed_lane_archives, 0);
    let report = core.boot.tick_retention_for_test(decided_at).unwrap();
    assert!(report.failures.is_empty(), "{report:?}");
    assert_eq!(report.closed_lane_archives, 1);
    let a_row = db.thread(&a.thread_id).unwrap().unwrap();
    assert!(a_row.archived);
    assert_eq!(a_row.archived_at_ns, Some(decided_at));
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
        Some(decided_at)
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
                thread_review: None,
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
    core.boot.flush_retention_events_for_test().unwrap();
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
    let db = storage::Database::open(core.boot.storage_config()).unwrap();
    let mut reports = Vec::new();
    let projected = tick_until_report(&core, now, &mut reports, |report| report.scratch_hints > 0);
    assert!(projected, "close projection did not advance: {reports:#?}");
    assert!(
        reports.iter().all(|report| report.failures.is_empty()),
        "retention tick failed: {reports:#?}"
    );
    let projection = reports.last().expect("projection tick was recorded");
    assert!(
        projection.scratch_hints > 0,
        "the first logical progress step must project the close: {reports:#?}"
    );
    assert!(
        db.thread(&lane.thread_id).unwrap().unwrap().archived,
        "the close projection must archive the lane: {reports:#?}"
    );
    assert_eq!(
        db.pending_close_projection_after(None).unwrap(),
        None,
        "the close projection must be consumed: {reports:#?}"
    );

    let cleanup_pending = tick_until_report(&core, now, &mut reports, |report| {
        report.holds.contains_key("AttachmentCleanupPending")
    });
    assert!(
        cleanup_pending,
        "cleanup did not reach the in-use attachment: {reports:#?}"
    );
    assert!(
        reports.iter().all(|report| report.failures.is_empty()),
        "retention tick failed: {reports:#?}"
    );
    core.boot.scratch_archive.barrier().recv().unwrap();
    assert!(
        reports
            .last()
            .is_some_and(|report| report.holds.contains_key("AttachmentCleanupPending")),
        "the final reported progress step must be held by the active attachment: {reports:#?}"
    );
    assert!(path.is_dir() && scratch.is_dir());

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
        // The lane was archived at `now` (when its grace ended); its deletion is due a day later.
        now_ns: now + NANOS_PER_DAY,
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
    core.boot.flush_retention_events_for_test().unwrap();
    let mut cleanup_reports = Vec::new();
    for _ in 0..MAX_RETENTION_PROGRESS_TICKS {
        if !path.exists() && !scratch.exists() {
            break;
        }
        cleanup_reports.push(core.boot.tick_retention_for_test(now).unwrap());
        core.boot.scratch_archive.barrier().recv().unwrap();
    }
    assert!(
        cleanup_reports
            .iter()
            .all(|report| report.failures.is_empty()),
        "retention cleanup tick failed: {cleanup_reports:#?}"
    );
    assert!(
        !path.exists() && !scratch.exists(),
        "bounded retention ticks did not remove lane files: {cleanup_reports:#?}"
    );
    assert!(db.thread(LEAD).unwrap().is_some());
    core.boot.shutdown().await.unwrap();
}

// Given: a one-day temporary file grace over an injected clock and a lane whose closed-lane grace
// ends at a nanosecond time D / When: the owner decides and projects the archive at D, ticks one
// nanosecond short of the temporary file grace's end and then at its end / Then: the archive time
// D starts the temporary file grace, the scratch and attachments stay through it, and the owner's
// own scan alone collects both at its end
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_lane_keeps_its_files_for_the_grace_then_the_owner_collects_them() {
    let now = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let core = Core::open_with_grace(
        1,
        Some({
            let now = now.clone();
            Arc::new(move || now.load(std::sync::atomic::Ordering::SeqCst))
        }),
    )
    .await;
    let (core, lane, at_ns, _) = closed_lane_in(core).await;
    let scratch = core.boot.scratch.thread_dir(&lane.thread_id);
    std::fs::write(scratch.join("evidence"), "kept for the grace").unwrap();
    let files = core
        .boot
        .runtime
        .attachment_root()
        .unwrap()
        .files(&lane.thread_id)
        .unwrap()
        .path()
        .to_path_buf();
    let db = storage::Database::open(core.boot.storage_config()).unwrap();

    now.store(at_ns, std::sync::atomic::Ordering::SeqCst);
    let projected = core.boot.tick_retention_for_test(at_ns).unwrap();
    assert!(projected.failures.is_empty(), "{projected:?}");
    assert_eq!(
        projected.scratch_hints, 1,
        "the close still hints: {projected:?}"
    );
    core.boot.scratch_archive.barrier().recv().unwrap();
    assert!(db.thread(&lane.thread_id).unwrap().unwrap().archived);
    assert!(scratch.join("evidence").exists() && files.is_dir());

    let within = at_ns + NANOS_PER_DAY - 1;
    now.store(within, std::sync::atomic::Ordering::SeqCst);
    for _ in 0..4 {
        let report = core.boot.tick_retention_for_test(within).unwrap();
        assert!(report.failures.is_empty(), "{report:?}");
        assert_eq!(
            (report.attachment_calls, report.scratch_hints),
            (0, 0),
            "{report:?}"
        );
    }
    assert!(scratch.join("evidence").exists() && files.is_dir());

    let due = at_ns + NANOS_PER_DAY;
    now.store(due, std::sync::atomic::Ordering::SeqCst);
    let mut collected = None;
    for _ in 0..4 {
        let report = core.boot.tick_retention_for_test(due).unwrap();
        assert!(report.failures.is_empty(), "{report:?}");
        if report.scratch_hints == 1 {
            collected = Some(report);
            break;
        }
    }
    let report = collected.expect("a tick at the end of the grace hints the scratch");
    assert_eq!(report.attachment_calls, 1, "{report:?}");
    core.boot.scratch_archive.barrier().recv().unwrap();
    assert!(!scratch.exists() && !files.exists());
    let mut boot = core.boot;
    boot.shutdown().await.unwrap();
}
