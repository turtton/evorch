//! Explicit lifecycle signals and between-snapshot SQL mutations; synthetic DB only.
use super::super::*;
use event_bus::{AgentRunPhase, Event, ToolEvent};
use providers::{ChatResponse, ContentBlock, FinishReason, Message};
use runtime::{AgentInvocationContext, AgentModel, Role, RuntimeError};
use workspace_state::{SidebarDocument, SidebarStore, ThreadRecord};
pub(super) const NOW: i64 = 8_000_000_000_000_000_000;
#[derive(Default)]
pub(super) struct Pause {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
#[async_trait::async_trait]
impl AgentModel for Pause {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "fixture".into()
    }
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[providers::ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(ChatResponse {
            message: Message {
                role: providers::Role::Assistant,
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
pub(super) struct Direct;
impl runtime::SandboxFactory for Direct {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        _: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}
#[tokio::test(flavor = "multi_thread")]
async fn tool_body_retention_running_waiting_and_snapshot_races_do_not_delete() {
    let dir = test_socket_dir::SplitDir::new();
    std::fs::write(dir.path().join("config.toml"), "[storage.thread_retention]\nauto_archive_after_days=0\narchived_delete_after_days=0\ntool_body_delete_after_days=7\n").unwrap();
    let store = SidebarStore::new(dir.path().join("sidebar.json"));
    let mut doc = SidebarDocument::default();
    doc.sidebar
        .add_project(workspace_state::ProjectId::new("p"), "p", dir.path())
        .unwrap();
    doc.sidebar.threads.push(ThreadRecord::new(
        workspace_state::ThreadId::new("t"),
        workspace_state::ProjectId::new("p"),
        "t",
    ));
    doc.sidebar.refresh_derived();
    store.write(&store.lock().unwrap(), &doc).unwrap();
    let pause = Arc::new(Pause::default());
    let mut core = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: dir.path().into(),
            project_root: dir.path().into(),
            ownership_root: dir.sockets().into(),
        },
        TestSeams {
            model: pause.clone(),
            sandbox: Arc::new(Direct),
        },
    )
    .await
    .unwrap();
    let mut events = core.runtime.event_bus().subscribe();
    use workbench_protocol::{commands::*, ids::*, namespaces::ConversationCommand};
    let input = SendChat {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new("t").unwrap(),
        submission_id: SubmissionId::new("s").unwrap(),
        composer_role: ComposerRole::Worker,
        text: "start".into(),
        skills: vec![],
        attachments: vec![],
        model_preference: None,
        fork_seed: None,
        thread_review: None,
    };
    let run: runtime::RunId = {
        let mut h = core.host.lock().unwrap();
        h.reserve_new_chat_thread(&input).unwrap();
        h.handle_command(
            Command::Conversation(ConversationCommand::SendChat(input)),
            crate::provenance::local_desktop(),
        )
        .unwrap()
        .run_id
        .unwrap()
        .as_str()
        .parse()
        .unwrap()
    };
    pause.entered.notified().await;
    core.storage_writer()
        .append_event(
            None,
            &Event::new(ToolEvent::ToolCompleted {
                tool_name: "fixture".into(),
                call_id: "c".into(),
                is_error: false,
                output: Some("long".repeat(1024)),
                detail: None,
                run_id: Some(run.to_string()),
                parent_call_id: None,
            }),
        )
        .unwrap();
    let leases = core.writer_leases.clone();
    let authority = leases.authority().unwrap();
    let make = || {
        crate::thread_retention::AutoArchiveCoordinator::new(
            core.storage_config().clone(),
            dir.sockets().into(),
            storage::thread_retention::AutoArchivePolicy { after_days: 0 },
        )
        .with_tool_body_policy(7)
    };
    let mut c = make();
    let r = c.tick(&core.host, Some(&authority), NOW);
    assert!(r.holds.contains_key("ToolBodyLiveRun"), "{r:?}");
    assert_eq!(r.stopped_runs, 0);
    pause.release.notify_one();
    loop {
        let e = events.recv().await.unwrap();
        if matches!(e.kind,event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::TurnCompleted{run_id,..}) if run_id==run.to_string())
        {
            break;
        }
    }
    core.flush_retention_events_for_test().unwrap();
    assert_eq!(
        core.runtime.inspect_agent(run).unwrap().phase,
        AgentRunPhase::Waiting
    );
    let r = c.tick(&core.host, Some(&authority), NOW);
    assert_eq!(r.tool_bodies.as_ref().map_or(0, |p| p.changed), 0);
    assert_eq!(r.stopped_runs, 0);
    core.runtime
        .stop(run, runtime::StopScope::SelfOnly)
        .unwrap();
    core.runtime.wait(run).await.unwrap();
    core.runtime.wait_retention_task(run).await.unwrap();
    core.flush_retention_events_for_test().unwrap();
    let db = core.storage_config().db_path.clone();
    let pin_revision: Option<i64> = rusqlite::Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT pin_revision FROM threads WHERE thread_id='t'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    // Each hook runs after the short host snapshot but before writer IMMEDIATE.
    let lane_insert = format!(
        "INSERT INTO lanes(lane_id,thread_id,origin_thread_id,origin_run_id,creation_key,request_hash,scope,lead_thread_id,policy,management_revision,management_projection_revision,brief_json,brief_revision,start_seed,root_run_id,generation,created_at_ns,updated_at_ns,last_activity_at_ns) VALUES('lane','t','lead','r0','c','h','lane','lead','attached',1,0,'{}',1,'{{}}','{run}',1,0,0,0)",
        serde_json::json!({"objective":"o","inputs":[],"deliverables":[],"acceptance_criteria":[],"constraints":[],"report_policy":"attached"})
    );
    for (mutation, cleanup) in [
        (lane_insert,"DELETE FROM lanes".into()),
        (
            "UPDATE threads SET pin_revision=coalesce(pin_revision,0)+1 WHERE thread_id='t'"
                .to_owned(),
            format!("UPDATE threads SET pin_revision={} WHERE thread_id='t'", pin_revision.map_or_else(|| "NULL".into(), |n| n.to_string())),
        ),
        (
            format!(
                "INSERT INTO user_questions(id,run_id,root_run_id,root_name,payload) VALUES('q','{run}','{run}','r','{{}}')"
            ),
            "DELETE FROM user_questions".into(),
        ),
        (
            format!(
                "INSERT INTO host_input_receipts(prompt_id,run_id,root_run_id,text,status,accepted_at_ns,status_at_ns) VALUES('late','{run}','{run}','new','delivered',{NOW},{NOW})"
            ),
            "DELETE FROM host_input_receipts WHERE prompt_id='late'".into(),
        ),
        (
            "UPDATE thread_start_states SET replayable=1,reason=NULL,repo_prefix='',head_commit='fixture',diff=X'' WHERE thread_id='t'; INSERT INTO eval_samples(thread_id,problem,focus_roles,created_at_ns,updated_at_ns) VALUES('t','p','[]',0,0)".into(),
            "DELETE FROM eval_samples".into(),
        ),
    ] {
        let mut c = crate::thread_retention::AutoArchiveCoordinator::new(
            core.storage_config().clone(),
            dir.sockets().into(),
            storage::thread_retention::AutoArchivePolicy { after_days: 0 },
        )
        .with_tool_body_policy(7);
        let path = db.clone();
        c.on_decision(move || {
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute_batch(&mutation)
                .unwrap();
        });
        let r = c.tick(&core.host, Some(&authority), NOW);
        assert_eq!(r.tool_bodies.as_ref().map_or(0, |p| p.changed), 0, "{r:?}");
        assert!(
            r.tool_bodies.as_ref().is_some_and(|p| p.hold.is_some()),
            "writer recheck: {r:?}"
        );
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch(&cleanup)
            .unwrap();
    }
    let mut c = crate::thread_retention::AutoArchiveCoordinator::new(
        core.storage_config().clone(),
        dir.sockets().into(),
        storage::thread_retention::AutoArchivePolicy { after_days: 0 },
    )
    .with_tool_body_policy(7);
    let writer = core.storage_writer().clone();
    c.on_decision(move || {
        // A scoped admission for a different run doesn't invalidate the fence.
        // Context upserts are global, since they may create a new binding.
        writer
            .append_event(
                None,
                &Event::new(event_bus::MessageEvent::MessageCompleted {
                    run_id: "run-42".into(),
                    text: "unrelated run activity".into(),
                }),
            )
            .unwrap();
    });
    let r = c.tick(&core.host, Some(&authority), NOW);
    assert_eq!(r.tool_bodies.unwrap().changed, 1);
    assert_eq!(r.stopped_runs, 0);
    assert_eq!(r.published, 0, "archive disabled");
    check_single_tick_starts(&core, run, dir.path(), dir.sockets());
    check_archived_admission_races(&core, run, dir.path(), dir.sockets());
    core.shutdown().await.unwrap();
}

/// The text of an event payload whether it is stored as TEXT or as a zstd BLOB.
pub(super) fn stored_payload_text(db: &rusqlite::Connection, id: i64) -> String {
    let value: rusqlite::types::Value = db
        .query_row("SELECT payload FROM events WHERE id=?1", [id], |r| r.get(0))
        .unwrap();
    match value {
        rusqlite::types::Value::Text(text) => text,
        rusqlite::types::Value::Blob(bytes) => {
            String::from_utf8(zstd::stream::decode_all(bytes.as_slice()).unwrap()).unwrap()
        }
        other => panic!("unexpected payload column value: {other:?}"),
    }
}

pub(super) fn append_tool_output(
    core: &BootstrappedHost,
    db: &rusqlite::Connection,
    run_id: &str,
    output: String,
) -> i64 {
    core.storage_writer()
        .append_event(
            None,
            &Event::new(ToolEvent::ToolCompleted {
                tool_name: "fixture".into(),
                call_id: "retention".into(),
                is_error: false,
                output: Some(output),
                detail: None,
                run_id: Some(run_id.into()),
                parent_call_id: None,
            }),
        )
        .unwrap();
    db.query_row(
        "SELECT max(id) FROM events WHERE run_id=?1 AND subkind='ToolCompleted'",
        [run_id],
        |r| r.get(0),
    )
    .unwrap()
}

fn check_single_tick_starts(
    core: &BootstrappedHost,
    idle_run: runtime::RunId,
    root: &std::path::Path,
    ownership_root: &std::path::Path,
) {
    const ARCHIVED_RUN: &str = "run-43";
    let db = rusqlite::Connection::open(&core.storage_config().db_path).unwrap();
    let store = SidebarStore::new(root.join("sidebar.json"));
    let thread = workspace_state::ThreadId::new("archived");
    {
        let lock = store.lock().unwrap();
        let mut doc = store.read(&lock).unwrap();
        let mut record = ThreadRecord::new_at(
            thread.clone(),
            workspace_state::ProjectId::new("p"),
            "archived",
            std::time::UNIX_EPOCH,
        );
        record.root_run_id = Some(ARCHIVED_RUN.into());
        record.run_ids.push(ARCHIVED_RUN.into());
        doc.sidebar.threads.push(record);
        doc.sidebar.set_family_archived(&thread, true, 1).unwrap();
        store.write(&lock, &doc).unwrap();
    }
    db.execute_batch(
        "INSERT INTO threads(thread_id,root_run_id,created_at_ns,updated_at_ns,source,archived,pin_revision)
         VALUES('archived','run-43',0,0,'host',1,0);
         INSERT INTO thread_runs VALUES('run-43','archived','run-43',0);",
    ).unwrap();
    let idle = append_tool_output(core, &db, &idle_run.to_string(), "b".repeat(2048));
    let rewritten = |id: i64| -> bool {
        stored_payload_text(&db, id).contains(storage::thread_retention::tool_bodies::REMOVED)
    };
    let leases = core.writer_leases.clone();
    let authority = leases.authority().unwrap();
    for idle_first in [false, true] {
        // Keep both sources eligible on each fresh coordinator's only tick: the
        // unarchived run has a blob body and the archived run has a new inline body.
        let inline = append_tool_output(core, &db, ARCHIVED_RUN, "a".repeat(256));
        let seed = ((inline - 1) as u64) << 1 | u64::from(idle_first);
        let mut coordinator = crate::thread_retention::AutoArchiveCoordinator::new_seeded(
            core.storage_config().clone(),
            ownership_root.into(),
            storage::thread_retention::AutoArchivePolicy { after_days: 0 },
            seed,
        )
        .with_tool_body_policy(7);
        let r = coordinator.tick(&core.host, Some(&authority), NOW);
        assert_eq!(r.tool_bodies.as_ref().map(|p| p.changed), Some(1), "{r:?}");
        assert_eq!(
            (rewritten(idle), rewritten(inline)),
            (idle_first, !idle_first)
        );
    }
}

fn check_archived_admission_races(
    core: &BootstrappedHost,
    run: runtime::RunId,
    root: &std::path::Path,
    ownership_root: &std::path::Path,
) {
    let db = rusqlite::Connection::open(&core.storage_config().db_path).unwrap();
    let sidebar = root.join("sidebar.json");
    let store = SidebarStore::new(sidebar.clone());
    let thread = workspace_state::ThreadId::new("t");
    let id = append_tool_output(core, &db, &run.to_string(), "x".repeat(256));
    let payload = || -> rusqlite::types::Value {
        db.query_row("SELECT payload FROM events WHERE id=?1", [id], |r| r.get(0))
            .unwrap()
    };
    let before = payload();
    let archived = {
        let lock = store.lock().unwrap();
        let mut doc = store.read(&lock).unwrap();
        doc.sidebar.set_family_archived(&thread, true, 1).unwrap();
        store.write(&lock, &doc).unwrap();
        doc
    };
    db.execute("UPDATE threads SET archived=1 WHERE thread_id='t'", [])
        .unwrap();

    let leases = core.writer_leases.clone();
    let authority = leases.authority().unwrap();
    let make = || {
        crate::thread_retention::AutoArchiveCoordinator::new_seeded(
            core.storage_config().clone(),
            ownership_root.into(),
            storage::thread_retention::AutoArchivePolicy { after_days: 0 },
            ((id - 1) as u64) << 1,
        )
        .with_tool_body_policy(7)
    };
    let check_held = |c: &mut crate::thread_retention::AutoArchiveCoordinator| {
        let r = c.tick(&core.host, Some(&authority), NOW);
        let p = r.tool_bodies.as_ref().unwrap_or_else(|| panic!("{r:?}"));
        assert_eq!((p.hold, p.changed), (Some("AdmissionChanged"), 0), "{r:?}");
        assert_eq!(
            payload(),
            before,
            "rejected unit must roll back the rewrite"
        );
    };

    // An in-flight workspace operation already present when taking the snapshot.
    let admission = core.runtime.retention_workspace_admission();
    check_held(&mut make());
    drop(admission);

    for pin in [true, false] {
        // Stage the same admission and save as the workspace command, but delay
        // projection so the DB still says archived/unpinned at commit time.
        let mut c = make();
        let runtime = core.runtime.clone();
        let pending_store = SidebarStore::new(sidebar.clone());
        let thread = thread.clone();
        let mut pending = None;
        c.on_decision(move || {
            assert!(pending.is_none());
            pending = Some(runtime.retention_workspace_admission());
            let lock = pending_store.lock().unwrap();
            let mut doc = pending_store.read(&lock).unwrap();
            if pin {
                doc.sidebar.set_family_pinned(&thread, true).unwrap();
            } else {
                doc.sidebar.set_family_archived(&thread, false, 1).unwrap();
            }
            pending_store.write(&lock, &doc).unwrap();
        });
        check_held(&mut c);
        drop(c);
        store.write(&store.lock().unwrap(), &archived).unwrap();
    }

    // Resume the same durable run after the live snapshot, without changing the
    // archived sidebar or SQL state. Idle timestamps cannot mask this race.
    let mut c = make();
    let runtime = core.runtime.clone();
    let project_root = root.to_owned();
    c.on_decision(move || {
        assert_eq!(
            runtime
                .resume_chat(
                    run,
                    runtime::RunConfig {
                        conversation: true,
                        interactive: true,
                        keep_alive: true,
                        project_root: Some(project_root.clone()),
                        ..Default::default()
                    },
                )
                .unwrap(),
            run
        );
    });
    check_held(&mut c);
    assert!(core.runtime.retention_delete_protected(run));
}
