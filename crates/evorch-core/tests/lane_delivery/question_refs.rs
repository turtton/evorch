//! What a question group itself refers to, and which group replaced which, as the screen reads
//! them on the production core. Every target is made the way a run or a person makes it; SQL only
//! breaks rows. Every context read goes through the desktop and the Web boundary, which must
//! agree.
use super::ask_supersede::{
    artifact, group_of, one_question, pull_request, report, run, task, without_ids,
};
use super::scenarios::{context_query, intact_but, lane_query, shape, view_of};
use super::*;
use evorch_core::backend::HostBackend;
use std::sync::atomic::{AtomicUsize, Ordering};
use workbench_host::RefHookPoint;
use workbench_protocol::events::SnapshotItem;
use workbench_protocol::lane_management::LaneManagementAction;
use workbench_protocol::namespaces::QuestionsReply;
use workbench_protocol::namespaces::lanes::LaneReportStatus;
use workbench_protocol::views::{QuestionGroupContextView, QuestionView};
use workbench_protocol::{
    ErrorCode, QuestionRefClaim, QuestionRefOrigin, QuestionRefView, RefResolution,
};

#[path = "question_wake.rs"]
mod question_wake;

fn everything(thread: Option<&str>) -> workbench_protocol::queries::PendingQuery {
    workbench_protocol::queries::PendingQuery {
        thread: thread.map(|thread| ThreadId::new(thread).unwrap()),
        pending_only: false,
        page: Default::default(),
    }
}

/// One word per reference: what it resolved to, or why it did not.
fn resolved(refs: &[QuestionRefView]) -> Vec<String> {
    refs.iter()
        .map(|reference| match &reference.resolution {
            RefResolution::Artifact { metadata } => metadata.media_type.clone(),
            RefResolution::PullRequest { card } => format!("#{}", card.pull_request.number),
            RefResolution::LaneReport { summary, .. } => summary.clone(),
            RefResolution::PlanTask { title, .. } => title.clone(),
            RefResolution::Run { thread } => format!("run of {thread}"),
            RefResolution::Reminder { summary, .. } => summary.clone(),
            RefResolution::Unavailable { reason } => format!("{reason:?}"),
        })
        .collect()
}

impl Core {
    /// Every question of `thread`, answered and cancelled ones too; each must be valid.
    fn listed(&self, thread: &str) -> Vec<QuestionView> {
        let QueryReply::Questions(QuestionsReply::Questions(page)) = self.query(
            "listed",
            Query::Questions(QuestionsQuery::ListQuestions(everything(Some(thread)))),
        ) else {
            panic!("the questions were expected");
        };
        for view in &page.items {
            view.validate().unwrap();
        }
        page.items
    }

    fn listed_group(&self, thread: &str, group_id: &str) -> Vec<QuestionView> {
        let mut views = self.listed(thread);
        views.retain(|view| view.group.id.as_str() == group_id);
        assert!(!views.is_empty(), "{group_id} is not listed");
        views
    }

    async fn group_context(&self, thread: &str, group_id: &str) -> QuestionGroupContextView {
        view_of(self.context_read(thread, group_id).await)
    }

    /// `run` asks one question with `refs`; returns the group.
    async fn ask_naming(&mut self, run: RunId, call_id: &str, refs: Value) -> String {
        let input = one_question("Which?", Some(&refs), None);
        group_of(&self.call(run, call_id, "ask_user", input).await)
    }

    /// The lead hands a lane's group to the person.
    async fn route_to_user(&mut self, lead: RunId, group_id: &str) -> String {
        let question = self.stored_group(group_id).remove(0);
        self.call(
            lead,
            &format!("route-{group_id}"),
            "lane_answer",
            json!({
                "group_id": question.group_id,
                "management_revision": question.management_revision.unwrap(),
                "routing_revision": question.routing_revision,
                "operation_id": format!("route-{group_id}"),
                "action": {"kind": "route_to_user", "note": "your call"},
            }),
        )
        .await
    }
}

/// Every kind of target of one group, each by its own claim.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_kind_resolves_for_a_lead_group_and_for_a_routed_lane_group() {
    let mut world = World::open().await;
    let (lead, root) = (world.lead, world.l1.root_run_id);
    let thread = world.l1.thread_id.clone();
    let source = world.source.clone();
    world.core.link(&source, LEAD, fetched(9)).await;
    let task_id = world.core.planned_task(lead, "plan").await;
    let seq = world.report_seq(&world.l1.lane_id);
    let refs = json!([
        report(&world.l1, seq),
        artifact(&world.png),
        pull_request(9),
        task(&task_id),
        run(root),
    ]);
    let own = world.core.ask_naming(lead, "own", refs).await;

    let view = world.core.group_context(LEAD, &own).await;
    assert!(view.reports.is_empty(), "no lane reported to this group");
    assert_eq!(view.unreadable_refs, 0);
    let run_of_l1 = format!("run of {thread}");
    assert_eq!(
        resolved(&view.refs),
        [REPORT, "image/png", "#9", "implement", &run_of_l1]
    );
    assert!(
        view.refs
            .iter()
            .all(|reference| reference.origin == QuestionRefOrigin::Lead)
    );
    assert!(matches!(
        &view.refs[0].resolution,
        RefResolution::LaneReport { lane_thread, status: LaneReportStatus::Ready, .. }
            if lane_thread.as_str() == thread
    ));
    assert!(matches!(
        (&view.refs[2].claim, &view.refs[4].claim),
        (
            QuestionRefClaim::PullRequest { repo, number: 9 },
            QuestionRefClaim::Run { run },
        ) if repo == "owner/repo" && run.as_str() == root.to_string()
    ));

    let lane_task = world.core.planned_task(root, "lane-plan").await;
    let refs = json!([
        report(&world.l1, seq),
        artifact(&world.html),
        pull_request(7),
        task(&lane_task),
        run(root),
    ]);
    let routed = world.core.ask_naming(root, "routed", refs).await;
    world.core.route_to_user(lead, &routed).await;
    let view = world.core.group_context(&thread, &routed).await;
    assert_eq!(view.reports.len(), 1);
    assert_eq!(shape(&view.reports[0].refs), intact_but(&[]));
    assert_eq!(
        resolved(&view.refs),
        [REPORT, "text/html", "#7", "implement", &run_of_l1]
    );
    world.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reference_is_judged_again_at_every_read() {
    let mut world = World::open().await;
    let (lead, root) = (world.lead, world.l1.root_run_id);
    let thread = world.l1.thread_id.clone();
    let task_id = world.core.planned_task(lead, "plan").await;
    let seq = world.report_seq(&world.l1.lane_id);
    let refs = json!([
        report(&world.l1, seq),
        artifact(&world.png),
        run(root),
        task(&task_id),
    ]);
    let group = world.core.ask_naming(lead, "own", refs).await;
    let run_of_l1 = format!("run of {thread}");
    let intact = [REPORT, "image/png", &run_of_l1, "implement"];
    let read = async |world: &World| resolved(&world.core.group_context(LEAD, &group).await.refs);
    assert_eq!(read(&world).await, intact);

    // A detached lane leaves the lead's scope; the lead's own plan does not.
    let revision = world.detail().await.summary.management_revision;
    world.manage("detach", revision, LaneManagementAction::Detach);
    assert_eq!(
        read(&world).await,
        ["NotFound", "NotFound", "NotFound", "implement"]
    );
    let revision = world.detail().await.summary.management_revision;
    world.manage(
        "reattach",
        revision,
        LaneManagementAction::Reattach {
            lead_thread_id: ThreadId::new(LEAD).unwrap(),
            expected_lead_root_run_id: workbench_protocol::ids::RunId::new(lead.to_string())
                .unwrap(),
        },
    );
    assert_eq!(read(&world).await, intact);

    let record = world
        .config_dir()
        .join("artifacts/meta")
        .join(format!("{}.json", world.png));
    let written = std::fs::read(&record).unwrap();
    std::fs::remove_file(&record).unwrap();
    assert_eq!(
        read(&world).await,
        [REPORT, "Unverified", &run_of_l1, "implement"]
    );
    std::fs::write(&record, written).unwrap();

    // Someone who may not read artifacts is refused before anything about one is looked up.
    let scopes = Arc::new(AtomicUsize::new(0));
    let loads = Arc::new(AtomicUsize::new(0));
    let (counted_scopes, counted_loads) = (scopes.clone(), loads.clone());
    let set_hook = |hook| {
        world
            .core
            .boot
            .host
            .lock()
            .unwrap()
            .set_ref_hook_for_test(hook);
    };
    set_hook(Some(Arc::new(move |point| match point {
        RefHookPoint::ScopeLookup => {
            counted_scopes.fetch_add(1, Ordering::SeqCst);
        }
        RefHookPoint::BeforeLoad => {
            counted_loads.fetch_add(1, Ordering::SeqCst);
        }
        _ => {}
    }) as Arc<dyn Fn(RefHookPoint) + Send + Sync>));
    let agent = workbench_protocol::ids::RunId::new(lead.to_string()).unwrap();
    let reply = world.core.backend.request(
        RequestEnvelope {
            request_id: RequestId::new("agent").unwrap(),
            session_id: SessionId::new("session").unwrap(),
            body: RequestBody::Query(context_query(LEAD, &group)),
        },
        Provenance::agent(agent),
    );
    assert_eq!(
        resolved(&view_of(reply.result).refs),
        [REPORT, "Denied", &run_of_l1, "implement"]
    );
    assert_eq!(
        (scopes.load(Ordering::SeqCst), loads.load(Ordering::SeqCst)),
        (0, 0)
    );
    set_hook(None);

    world
        .core
        .call(
            lead,
            "remove-task",
            "plan_update",
            json!({"expected_revision": 1, "operations": [{"op": "remove", "task": {"id": task_id}}]}),
        )
        .await;
    assert_eq!(
        read(&world).await,
        [REPORT, "image/png", &run_of_l1, "NotFound"]
    );

    world.execute(
        "INSERT INTO thread_tombstones (thread_id, family_key, deleted_at_ns) VALUES (?1, 'f', 1)",
        [&thread],
    );
    assert_eq!(read(&world).await, ["NotFound"; 4]);
    // A deleted thread's run cannot be shut down as a live one.
    world.execute(
        "DELETE FROM thread_tombstones WHERE thread_id = ?1",
        [&thread],
    );

    // A database that cannot be read fails the whole read.
    let rename = |world: &World, from: &str, to: &str| {
        world
            .broken(|db| db.execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}")))
            .unwrap();
    };
    rename(&world, "lanes", "lanes_hidden");
    let ReplyResult::Error(failed) = world.core.context_read(LEAD, &group).await else {
        panic!("the read must fail");
    };
    assert_eq!(failed.code, ErrorCode::StorageUnavailable);
    rename(&world, "lanes_hidden", "lanes");
    assert!(matches!(
        world.core.read_both(lane_query(&world.l1.lane_id)).await,
        ReplyResult::Success(_)
    ));
    world.shutdown().await;
}

/// A question keeps the link it was asked with; a report follows the lane's current one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relinked_pull_request_is_not_the_one_the_question_named() {
    let mut world = World::open().await;
    let (lead, root) = (world.lead, world.l1.root_run_id);
    let thread = world.l1.thread_id.clone();
    let refs = json!([pull_request(7), artifact(&world.png)]);
    let group = world.core.ask_naming(root, "lane", refs).await;
    world.core.route_to_user(lead, &group).await;
    let view = world.core.group_context(&thread, &group).await;
    assert_eq!(resolved(&view.refs), ["#7", "image/png"]);
    assert_eq!(shape(&view.reports[0].refs), intact_but(&[]));

    world.unlink("unlink-7", 7).await;
    world.link_l1(fetched(7)).await;
    let view = world.core.group_context(&thread, &group).await;
    assert_eq!(resolved(&view.refs), ["Unlinked", "image/png"]);
    assert_eq!(shape(&view.reports[0].refs), intact_but(&[]));
    world.shutdown().await;
}

/// One artifact named by the group and by a report is loaded once per read, and the files are
/// read with no lock or storage reader held.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn artifact_files_are_read_once_and_without_a_lock() {
    let mut world = World::open().await;
    let (lead, root) = (world.lead, world.l1.root_run_id);
    let thread = world.l1.thread_id.clone();
    let refs = json!([artifact(&world.png)]);
    let group = world.core.ask_naming(root, "lane", refs).await;
    world.core.route_to_user(lead, &group).await;

    let loads = Arc::new(AtomicUsize::new(0));
    let counted = loads.clone();
    let probe = Arc::new(HostBackend::new(
        world.core.boot.host.clone(),
        "probe".into(),
    ));
    let runtime = world.core.boot.runtime.clone();
    let handle = tokio::runtime::Handle::current();
    let probed_group = group.clone();
    world
        .core
        .boot
        .host
        .lock()
        .unwrap()
        .set_ref_hook_for_test(Some(Arc::new(move |point| {
            if point != RefHookPoint::BeforeLoad {
                return;
            }
            counted.fetch_add(1, Ordering::SeqCst);
            // Both must finish before the load goes on: a held lock or reader would hang.
            std::thread::scope(|threads| {
                threads
                    .spawn(|| {
                        let _runtime = handle.enter();
                        runtime
                            .with_storage_reader(|db| db.question_group_refs(&probed_group))
                            .unwrap();
                        let reply = probe.request(
                            RequestEnvelope {
                                request_id: RequestId::new("probe").unwrap(),
                                session_id: SessionId::new("session").unwrap(),
                                body: RequestBody::Query(Query::Questions(
                                    QuestionsQuery::ListQuestions(everything(None)),
                                )),
                            },
                            Provenance::human(Surface::Cli, ClientId::new("probe").unwrap()),
                        );
                        assert!(
                            matches!(reply.result, ReplyResult::Success(_)),
                            "{:?}",
                            reply.result
                        );
                    })
                    .join()
                    .unwrap();
            });
        })));
    // The desktop read and the Web read each load the PNG and the HTML once.
    let view = world.core.group_context(&thread, &group).await;
    assert_eq!(loads.load(Ordering::SeqCst), 4);
    assert_eq!(resolved(&view.refs), ["image/png"]);
    assert_eq!(
        view.refs[0].resolution,
        view.reports[0].refs[0].resolution.clone().unwrap()
    );
    world.shutdown().await;
}

/// Ends `core` and starts another over the same directory.
async fn restarted(core: Core) -> Core {
    let Core {
        mut boot,
        backend,
        events,
        _dir,
        ..
    } = core;
    boot.shutdown().await.unwrap();
    // Everything that holds the storage goes with the old core.
    drop((events, backend, boot));
    let root = _dir.path().canonicalize().unwrap();
    let model = Arc::new(Model::default());
    let boot = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: root.clone(),
            project_root: root,
            ownership_root: _dir.sockets().to_path_buf(),
        },
        TestSeams {
            model: model.clone(),
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap();
    Core::over(_dir, boot, model)
}

impl Core {
    /// Runs `sql` while the single writer is paused.
    fn change_rows(&self, sql: &str, params: impl rusqlite::Params) {
        let database = self.boot.composition.storage.db_path.clone();
        super::scenarios::while_paused(self.boot.storage_writer(), &database, |database| {
            assert!(database.execute(sql, params).unwrap() > 0, "{sql}");
        });
    }

    /// Receives events until the projection reported an unreadable question record.
    async fn until_a_question_row_was_skipped(&mut self) {
        loop {
            if let EventKind::Diagnostic(diagnostic) = self.next_event().await.kind
                && diagnostic.detail == "kind=question count=1"
            {
                return;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_reference_or_link_record_stays_its_own() {
    let mut core = Core::open().await;
    let lead = core.start_lead();
    core.phase(&[lead], AgentRunPhase::Waiting).await;

    // A title the wire cannot carry makes only its own task unreadable.
    let output = core
        .call(
            lead,
            "plan",
            "plan_update",
            json!({"expected_revision": 0, "operations": [
                {"op": "add", "client_ref": "bad", "title": "a\nb", "status": "pending"},
                {"op": "add", "client_ref": "good", "title": "implement", "status": "pending"},
            ]}),
        )
        .await;
    let created: Value = serde_json::from_str(&output).unwrap();
    let id_of = |at: usize| created["created"][at][1].as_str().unwrap().to_owned();
    let refs = json!([task(&id_of(0)), task(&id_of(1)), run(lead)]);
    let group = core.ask_naming(lead, "named", refs).await;
    let run_of_lead = format!("run of {LEAD}");
    let view = core.group_context(LEAD, &group).await;
    assert_eq!(
        resolved(&view.refs),
        ["Unreadable", "implement", &run_of_lead]
    );

    // A run ID the wire has no form for is left out and counted.
    let first = core.stored_group(&group)[0].id.clone();
    core.change_rows(
        "UPDATE user_question_refs SET target = '{\"run_id\":\"\"}' \
         WHERE first_question_id = ?1 AND position = 2",
        [&first],
    );
    let view = core.group_context(LEAD, &group).await;
    assert_eq!(resolved(&view.refs), ["Unreadable", "implement"]);
    assert_eq!(view.unreadable_refs, 1);

    // Only the first sixteen rows are read, whatever is stored past them, and only eight of
    // the asker's own are shown.
    for position in 3..18 {
        let target = match position {
            4 => "{\"run_id\":5}".to_owned(),
            _ => format!("{{\"run_id\":\"run-{position}\"}}"),
        };
        core.change_rows(
            "INSERT INTO user_question_refs(first_question_id,position,kind,target,origin) \
             VALUES (?1,?2,'run',?3,'lead')",
            rusqlite::params![first, position, target],
        );
    }
    let view = core.group_context(LEAD, &group).await;
    let runs: Vec<_> = view
        .refs
        .iter()
        .filter_map(|reference| match &reference.claim {
            QuestionRefClaim::Run { run } => Some(run.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(runs, ["run-3", "run-5", "run-6", "run-7", "run-8"]);
    assert_eq!((view.refs.len(), view.unreadable_refs), (7, 9));
    core.listed(LEAD);
    let answered = core.answer_from_host(LEAD, &core.stored_group(&group));
    assert!(matches!(answered, ReplyResult::Success(_)), "{answered:?}");

    // A replacement record that does not decode leaves a plain closed group.
    let input = one_question("First?", None, None);
    let old = group_of(&core.call(lead, "old", "ask_user", input).await);
    let input = one_question("Second?", None, Some(&old));
    let new = group_of(&core.call(lead, "new", "ask_user", input).await);
    assert!(core.listed_group(LEAD, &old).iter().all(|view| {
        view.group
            .superseded_by
            .as_ref()
            .is_some_and(|by| by.as_str() == new)
    }));
    core.change_rows(
        "UPDATE user_question_supersessions SET replaced_created_at_ns = 'x'",
        [],
    );
    for view in core.listed_group(LEAD, &old) {
        assert!(view.cancelled && view.group.superseded_by.is_none());
    }
    for view in core.listed_group(LEAD, &new) {
        assert!(view.group.replaces.is_none());
    }
    core.until_a_question_row_was_skipped().await;

    let mut core = restarted(core).await;
    let run = core.say(LEAD, "after-restart", "continue");
    core.phase(&[run], AgentRunPhase::Waiting).await;
    let answered = core.answer_from_host(LEAD, &core.stored_group(&new));
    assert!(matches!(answered, ReplyResult::Success(_)), "{answered:?}");
    core.boot.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacement_links_hold_across_restart_and_reconnect() {
    let mut core = Core::open().await;
    let lead = core.start_lead();
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let input = one_question("Which?", None, None);
    let old = group_of(&core.call(lead, "old", "ask_user", input).await);
    let asked_at = core.stored_group(&old)[0].created_at_ns;
    core.finish(lead).await;

    // The finished conversation is continued, and then replaces what it asked before.
    let next = core.say(LEAD, "again", "continue");
    core.phase(&[next], AgentRunPhase::Waiting).await;
    let input = one_question("Which of the two?", None, Some(&old));
    let new = group_of(&core.call(next, "new", "ask_user", input).await);

    let core = restarted(core).await;
    let replaced = core.listed_group(LEAD, &old);
    for view in &replaced {
        assert!(view.cancelled && view.answer.is_none());
        assert_eq!(
            view.group.superseded_by.as_ref().map(ToString::to_string),
            Some(new.clone())
        );
    }
    for view in core.listed_group(LEAD, &new) {
        let replaces = view.group.replaces.expect("a replacement");
        assert_eq!(replaces.group.as_str(), old);
        assert_eq!(replaces.asked_at.0, asked_at as u64 / 1_000_000);
    }

    // A client that connects now starts with the open group only.
    let client = core.client_of(LEAD);
    let pending: Vec<_> = core
        .read_subscription_cut(&client.subscription.started)
        .into_iter()
        .filter_map(|item| match item {
            SnapshotItem::Question(view) => Some(view.group.id.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(pending, [new]);
    let mut core = core;
    core.boot.shutdown().await.unwrap();
}

/// What the model is sent does not change when the person's screen resolves a group's references.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn references_change_nothing_the_model_is_sent() {
    let mut world = World::open().await;
    let (lead, root) = (world.lead, world.l1.root_run_id);
    let thread = world.l1.thread_id.clone();
    let input = one_question("Which?", None, None);
    let control = world.core.call(root, "control", "ask_user", input).await;
    let refs = json!([artifact(&world.png), pull_request(7), run(root)]);
    let input = one_question("Which?", Some(&refs), None);
    let named = world.core.call(root, "named", "ask_user", input).await;
    assert_eq!(
        without_ids(&world.core, &named),
        without_ids(&world.core, &control)
    );
    let groups = [group_of(&control), group_of(&named)];
    // What differs between two groups: their ids and when they were asked and moved.
    let normalized = |core: &Core, value: &Value, group: &str| {
        let question = core.stored_group(group).remove(0);
        value
            .to_string()
            .replace(&question.group_id, "<group>")
            .replace(&question.id, "<question>")
            .replace(&question.created_at_ns.to_string(), "<at>")
    };
    let entry_of = |core: &Core, output: &str, group: &str| {
        let question = core.stored_group(group).remove(0);
        let listed: Value = serde_json::from_str(output).unwrap();
        let entries = listed["questions"]
            .as_array()
            .unwrap_or_else(|| listed.as_array().expect("a list of questions"));
        let entry = entries
            .iter()
            .find(|entry| entry.to_string().contains(&question.id))
            .unwrap_or_else(|| panic!("{listed}"));
        normalized(core, entry, group)
    };

    let listed = world
        .core
        .call(lead, "listed", "lane_questions", json!({}))
        .await;
    assert_eq!(
        entry_of(&world.core, &listed, &groups[0]),
        entry_of(&world.core, &listed, &groups[1])
    );
    let mut routed = Vec::new();
    for group in &groups {
        let output = world.core.route_to_user(lead, group).await;
        let output = serde_json::from_str(&output).unwrap();
        routed.push(normalized(&world.core, &output, group));
        world.core.group_context(&thread, group).await;
        world.core.listed_group(&thread, group);
        let question = world.core.stored_group(group);
        let answered = world.core.answer_from_host(&thread, &question);
        assert!(matches!(answered, ReplyResult::Success(_)), "{answered:?}");
    }
    assert_eq!(routed[0], routed[1]);
    let answers = world
        .core
        .call(root, "answers", "user_answers", json!({}))
        .await;
    assert_eq!(
        entry_of(&world.core, &answers, &groups[0]),
        entry_of(&world.core, &answers, &groups[1])
    );
    // A peer core is sent the stored question itself.
    let [control, named] = groups.each_ref().map(|group| {
        let question = serde_json::to_value(&world.core.stored_group(group)[0]).unwrap();
        normalized(&world.core, &question, group)
    });
    assert_eq!(control, named);

    for run in [lead, root] {
        world.core.assert_append_only(run);
    }
    world.shutdown().await;
}
