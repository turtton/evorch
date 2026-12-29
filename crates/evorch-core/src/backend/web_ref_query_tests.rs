//! A read that resolves report references reads artifact files. Neither boundary holds the host
//! lock or the shared storage reader while it does, and Web does it off the runtime thread. A read
//! that did would never finish here; the test runner ends a test that hangs.
use super::web_send_tests::{open, web_session};
use super::*;
use std::sync::Barrier;
use std::sync::atomic::{AtomicUsize, Ordering};
use workbench_host::RefHookPoint;
use workbench_host::bootstrap::BootstrappedHost;
use workbench_protocol::commands::Command;
use workbench_protocol::lane_attention::LaneId;
use workbench_protocol::lane_management::{
    LaneManagementAction, LaneManagementOperationId, LaneManagementRequest, ManageLane,
};
use workbench_protocol::namespaces::lanes::LanesCommand;
use workbench_protocol::namespaces::{
    LanesQuery, LanesReply, QuestionGroupContextQuery, QuestionsQuery, QuestionsReply,
};
use workbench_protocol::queries::{Query, QueryReply};
use workbench_protocol::wire::Revision;
use workbench_protocol::{RefResolution, RefUnavailableReason};

const ARTIFACT: &str = "artifact-0123456789abcdef0123456789abcdef";

/// Lane L1 of a running core, with one report naming an artifact that L1's thread indexed, and one
/// question of L1's root that became the person's.
struct Reported {
    _dir: test_socket_dir::SplitDir,
    core: BootstrappedHost,
    lane: Query,
    context: Query,
}

fn human() -> Provenance {
    Provenance::human(Surface::Cli, ClientId::new("client").unwrap())
}

fn envelope(body: RequestBody) -> RequestEnvelope {
    RequestEnvelope {
        request_id: RequestId::new("request").unwrap(),
        session_id: SessionId::new("session").unwrap(),
        body,
    }
}

async fn reported() -> Reported {
    let (dir, core) = open(0).await;
    let mut events = core.runtime.event_bus().subscribe();
    let lead = core
        .runtime
        .delegate_chat(
            "lead",
            runtime::Role::Orchestrator,
            "manage lanes".into(),
            runtime::RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                project_root: Some(dir.path().into()),
                ..Default::default()
            },
        )
        .unwrap();
    let opened = core
        .runtime
        .open_lane(
            lead,
            "l1",
            event_bus::LaneBrief {
                verification_requirements: Default::default(),
                objective: "an independent deliverable".into(),
                inputs: vec![],
                deliverables: vec!["artifact".into()],
                acceptance_criteria: vec!["review".into()],
                constraints: vec![],
                workspace: Default::default(),
                report_policy: event_bus::LanePolicy::Attached,
            },
        )
        .unwrap();
    // The root is the lane's recorded one once it has finished its first turn.
    let root = opened.root_run_id.to_string();
    loop {
        let event = events.recv().await.unwrap();
        if matches!(event.kind, event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::TurnCompleted { run_id, .. }) if run_id == root)
        {
            break;
        }
    }
    let writer = core.storage_writer();
    let threads =
        ["lead", opened.thread_id.as_str()].map(|thread| storage::threads::ThreadUpsert {
            thread_id: thread.into(),
            project_id: Some("p".into()),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        });
    writer.upsert_threads_host(&threads).unwrap();
    writer
        .record_artifact_ref(storage::artifact_refs::ArtifactRef {
            artifact_id: ARTIFACT.into(),
            sha256: "a".repeat(64),
            thread_id: Some(opened.thread_id.clone()),
            run_id: None,
            recorded_at_ns: 1,
        })
        .unwrap();
    let revision = core
        .runtime
        .with_storage_reader(|db| db.lane(&opened.lane_id))
        .unwrap()
        .flatten()
        .unwrap()
        .management_revision;
    writer
        .append_lane_report(
            &opened.lane_id,
            revision,
            serde_json::from_value(serde_json::json!({
                "status": "ready", "summary": "done", "producer": "lane_agent",
                "artifact_refs": [{"kind": "artifact", "id": ARTIFACT}], "question_refs": [],
            }))
            .unwrap(),
            1,
        )
        .unwrap();
    let storage::lane_delivery::LaneQuestionCreated::Created(questions) = core
        .runtime
        .request_user_questions(
            opened.root_run_id,
            "Decide".into(),
            vec![event_bus::QuestionPrompt {
                heading: "Scope".into(),
                body: "Which scope?".into(),
                options: Vec::new(),
                blocking: true,
            }],
        )
        .unwrap()
    else {
        panic!("capacity");
    };
    let backend = HostBackend::new(core.host.clone(), "setup".into());
    let detached = backend.request(
        envelope(RequestBody::Command(Command::Lanes(
            LanesCommand::ManageLane(ManageLane {
                request: LaneManagementRequest {
                    operation_id: LaneManagementOperationId::new("detach").unwrap(),
                    lane_id: LaneId::new(&opened.lane_id).unwrap(),
                    expected_management_revision: Revision(revision),
                    action: LaneManagementAction::Detach,
                },
                expected_family_revision: None,
            }),
        ))),
        human(),
    );
    assert!(
        matches!(detached.result, ReplyResult::Success(_)),
        "{:?}",
        detached.result
    );
    Reported {
        lane: Query::Lanes(LanesQuery::GetLane {
            lane_id: LaneId::new(&opened.lane_id).unwrap(),
        }),
        context: Query::Questions(QuestionsQuery::GetQuestionGroupContext(
            QuestionGroupContextQuery {
                thread: ThreadId::new(&opened.thread_id).unwrap(),
                group_id: QuestionGroupId::new(questions[0].group_id.clone()).unwrap(),
            },
        )),
        _dir: dir,
        core,
    }
}

impl Reported {
    /// Before each artifact record is read: checks from another thread that the shared storage
    /// reader is free, then runs `check`. Returns how often that happened.
    fn probe(&self, check: impl Fn() + Send + Sync + 'static) -> Arc<AtomicUsize> {
        let loads = Arc::new(AtomicUsize::new(0));
        let counted = loads.clone();
        let runtime = self.core.runtime.clone();
        self.core
            .host
            .lock()
            .unwrap()
            .set_ref_hook_for_test(Some(Arc::new(move |point| {
                if point != RefHookPoint::BeforeLoad {
                    return;
                }
                let runtime = runtime.clone();
                std::thread::spawn(move || {
                    let read = runtime.with_storage_reader(|_| Ok(()));
                    assert!(matches!(read, Ok(Some(()))), "{read:?}");
                })
                .join()
                .unwrap();
                check();
                counted.fetch_add(1, Ordering::SeqCst);
            })));
        loads
    }
}

/// The one artifact reference of the reply, which has no record on disk.
fn assert_checked(reply: QueryReply) {
    let refs = match reply {
        QueryReply::Lanes(LanesReply::Lane(detail)) => detail.latest_report.unwrap().artifact_refs,
        QueryReply::Questions(QuestionsReply::GroupContext(view)) => view.reports[0].refs.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        refs[0].resolution,
        Some(RefResolution::Unavailable {
            reason: RefUnavailableReason::Unverified
        })
    );
}

fn answered(reply: ReplyEnvelope) -> QueryReply {
    match reply.result {
        ReplyResult::Success(ReplyPayload::Query(reply)) => reply,
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prepared_reference_read_finishes_while_the_host_lock_is_held() {
    let world = reported().await;
    let loads = world.probe(|| {});
    let host = world.core.host.clone();
    let prepared = host
        .lock()
        .unwrap()
        .prepare_ref_query(&world.lane, &human())
        .unwrap()
        .unwrap();
    let held = Barrier::new(2);
    let (done, completed) = std::sync::mpsc::channel();
    let reply = std::thread::scope(|scope| {
        let (lock, barrier) = (&host, &held);
        let holder = scope.spawn(move || {
            let _guard = lock.lock().unwrap();
            barrier.wait();
            completed.recv().unwrap()
        });
        held.wait();
        done.send(prepared.run()).unwrap();
        holder.join().unwrap()
    });
    assert_checked(reply.unwrap());
    assert_eq!(loads.load(Ordering::SeqCst), 1);
}

/// The host lock is free while the files are read.
fn assert_host_free(world: &Reported) -> impl Fn() + Send + Sync + use<> {
    let host = Arc::downgrade(&world.core.host);
    move || {
        assert!(
            host.upgrade().unwrap().try_lock().is_ok(),
            "the host is locked"
        );
    }
}

#[tokio::test]
async fn a_web_reference_read_runs_off_the_async_worker_without_the_host_lock() {
    let world = reported().await;
    let runtime_thread = std::thread::current().id();
    let host_free = assert_host_free(&world);
    let loads = world.probe(move || {
        assert_ne!(
            std::thread::current().id(),
            runtime_thread,
            "the files are read on the async worker"
        );
        host_free();
    });
    let backend = HostBackend::new(world.core.host.clone(), "web-refs".into());
    let (session, context) = web_session();
    for query in [&world.lane, &world.context] {
        let mut request = envelope(RequestBody::Query(query.clone()));
        request.session_id = session.session_id.clone();
        let reply = backend
            .handle_request(&session, request, context.clone())
            .await;
        assert_checked(answered(reply));
    }
    assert_eq!(loads.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unix_reference_read_holds_no_host_lock_while_it_reads_files() {
    let world = reported().await;
    let loads = world.probe(assert_host_free(&world));
    let backend = Arc::new(HostBackend::new(
        world.core.host.clone(),
        "unix-refs".into(),
    ));
    let context = IngressContext::unverified(human());
    for query in [&world.context, &world.lane] {
        let reply = backend
            .request_unix(envelope(RequestBody::Query(query.clone())), context.clone())
            .await
            .unwrap();
        assert_checked(answered(reply));
    }
    assert_eq!(loads.load(Ordering::SeqCst), 2);
}
