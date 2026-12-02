//! The runtime's links between plan leaves and their sources, through the single writer.
//! SQL connections are fixture and inspection only; the one race starts its two callers at a
//! barrier and lets the writer decide the order, and the assertions hold for both.

use std::sync::{Arc, Barrier};
use std::thread;

use event_bus::{
    ConversationPlanEvent, EventKind, PlanChange, PlanChangeCause, PlanTaskStatus, PlanWeight,
};
use rusqlite::Connection;
use storage::conversation_plan::{
    PLAN_MAX_NODES, PlanApplied, PlanLinkBind, PlanLinkKind, PlanLinkOutcome, PlanLinkProjection,
    PlanLinkSource, PlanLinkTarget, PlanOperation, PlanRejection, PlanUpdate, ProjectionGuard,
    TaskRef,
};
use storage::{Storage, StorageConfig, StorageError, StorageHandle};

const THREAD: &str = "thread-owner";

struct Fixture {
    _dir: tempfile::TempDir,
    config: StorageConfig,
    storage: Storage,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("plan.db"),
            ..Default::default()
        };
        let storage = Storage::open(config.clone()).unwrap();
        Self {
            _dir: dir,
            config,
            storage,
        }
    }

    fn handle(&self) -> StorageHandle {
        self.storage.handle()
    }

    fn sql(&self) -> Connection {
        Connection::open(&self.config.db_path).unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        self.sql().query_row(sql, [], |row| row.get(0)).unwrap()
    }

    fn plan_events(&self) -> i64 {
        self.count("SELECT COUNT(*) FROM events WHERE kind = 'ConversationPlan'")
    }
}

fn source(kind: PlanLinkKind, id: &str) -> PlanLinkSource {
    PlanLinkSource {
        kind,
        source_id: id.to_owned(),
        parent_run_id: Some("run-parent".to_owned()),
        generation: 0,
    }
}

fn create(id: &str, title: &str) -> PlanLinkBind {
    PlanLinkBind {
        thread_id: THREAD.to_owned(),
        source: source(PlanLinkKind::Delegate, id),
        target: PlanLinkTarget::Create {
            title: title.to_owned(),
        },
        initial_status: PlanTaskStatus::Pending,
        stamp: 0,
    }
}

fn take(id: &str, task_id: &str) -> PlanLinkBind {
    PlanLinkBind {
        target: PlanLinkTarget::Existing {
            task_id: task_id.to_owned(),
        },
        ..create(id, "unused")
    }
}

fn notice(id: &str, status: PlanTaskStatus, stamp: u64) -> PlanLinkProjection {
    PlanLinkProjection {
        kind: PlanLinkKind::Delegate,
        source_id: id.to_owned(),
        generation: None,
        stamp,
        status,
        guard: ProjectionGuard::Any,
        source_run_id: Some(id.to_owned()),
    }
}

fn add(client_ref: &str, parent: Option<TaskRef>, title: &str) -> PlanOperation {
    PlanOperation::Add {
        client_ref: client_ref.to_owned(),
        parent,
        position: None,
        title: title.to_owned(),
        description: None,
        weight: None,
        status: None,
    }
}

fn update(expected_revision: u64, operations: Vec<PlanOperation>) -> PlanUpdate {
    PlanUpdate {
        thread_id: THREAD.to_owned(),
        expected_revision,
        source_run_id: Some("run-model".to_owned()),
        operations,
    }
}

fn set(task: &str, status: PlanTaskStatus) -> PlanOperation {
    PlanOperation::Update {
        task: TaskRef::Id(task.to_owned()),
        title: None,
        description: None,
        result: None,
        blocker: None,
        weight: None,
        status: Some(status),
    }
}

fn edit(task: &str, title: Option<&str>, weight: Option<u8>) -> PlanOperation {
    PlanOperation::Update {
        task: TaskRef::Id(task.to_owned()),
        title: title.map(str::to_owned),
        description: Some("notes".to_owned()),
        result: Some("result".to_owned()),
        blocker: None,
        weight: weight.map(|w| PlanWeight::new(u64::from(w)).unwrap()),
        status: None,
    }
}

fn rejection(error: &StorageError) -> &PlanRejection {
    match error {
        StorageError::ConversationPlan(rejection) => rejection,
        other => panic!("expected a plan rejection, got {other:?}"),
    }
}

fn changed(applied: &PlanApplied) -> &ConversationPlanEvent {
    match &applied.event.as_ref().expect("a stored event").event.kind {
        EventKind::ConversationPlan(event) => event,
        other => panic!("{other:?}"),
    }
}

fn bound(applied: &PlanApplied) -> (String, String, bool) {
    match applied.link.clone().expect("a link outcome") {
        PlanLinkOutcome::Bound {
            plan_id,
            task_id,
            created,
        } => (plan_id, task_id, created),
        other => panic!("expected Bound, got {other:?}"),
    }
}

fn status_of(h: &StorageHandle, task: &str) -> Option<PlanTaskStatus> {
    h.conversation_plan_task(THREAD, task).unwrap().node.status
}

fn revision(h: &StorageHandle) -> u64 {
    h.conversation_plan_summary(THREAD).unwrap().revision
}

fn leaf(h: &StorageHandle, title: &str, status: PlanTaskStatus) -> String {
    let current = revision(h);
    let applied = h
        .update_conversation_plan(update(current, vec![add("leaf", None, title)]))
        .unwrap();
    let id = applied.created[0].1.clone();
    if status != PlanTaskStatus::Pending {
        h.update_conversation_plan(update(current + 1, vec![set(&id, status)]))
            .unwrap();
    }
    id
}

#[test]
fn binding_without_a_leaf_adds_one_top_level_leaf_in_one_revision_and_creates_the_plan() {
    let f = Fixture::new();
    let h = f.handle();
    let applied = h
        .bind_conversation_plan_link(create("run-1", "explore"))
        .unwrap();
    let (plan_id, task_id, created) = bound(&applied);
    assert!(created && applied.changed);
    assert_eq!(applied.revision, 1);
    assert_eq!(applied.plan_id.as_deref(), Some(plan_id.as_str()));
    assert_eq!(task_id, format!("{plan_id}:1"));
    match changed(&applied) {
        ConversationPlanEvent::Changed {
            cause,
            source_run_id,
            changes,
            ..
        } => {
            assert_eq!(*cause, PlanChangeCause::RuntimeLink);
            assert_eq!(source_run_id.as_deref(), Some("run-parent"));
            assert!(matches!(
                &changes[0],
                PlanChange::Added { parent_id: None, status: PlanTaskStatus::Pending, title, .. }
                    if title == "explore"
            ));
        }
    }
    assert_eq!(f.plan_events(), 1);
    assert_eq!(status_of(&h, &task_id), Some(PlanTaskStatus::Pending));
    let links = h.conversation_plan_links(THREAD).unwrap();
    assert_eq!(links.len(), 1);
    assert!(links[0].active && links[0].task_id == task_id && links[0].source_id == "run-1");
    // The link holds identities only.
    let stored: String = f
        .sql()
        .query_row(
            "SELECT group_concat(source_kind || source_id || plan_id || task_id || owner_thread_id \
             || COALESCE(parent_run_id, ''), '|') FROM conversation_plan_links",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!stored.contains("explore"));
}

#[test]
fn binding_an_existing_leaf_sets_its_first_state_and_a_same_state_bind_adds_no_revision() {
    let f = Fixture::new();
    let h = f.handle();
    let pending = leaf(&h, "one", PlanTaskStatus::Pending);
    let blocked = leaf(&h, "two", PlanTaskStatus::Blocked);
    let before = revision(&h);
    let applied = h
        .bind_conversation_plan_link(take("run-1", &blocked))
        .unwrap();
    assert!(applied.changed);
    assert_eq!(applied.revision, before + 1);
    assert_eq!(status_of(&h, &blocked), Some(PlanTaskStatus::Pending));
    assert!(!bound(&applied).2);
    let same = h
        .bind_conversation_plan_link(take("run-2", &pending))
        .unwrap();
    assert!(!same.changed, "the leaf already had the state");
    assert_eq!(revision(&h), before + 1);
    assert_eq!(f.plan_events(), 4);
    let links = h.conversation_plan_links(THREAD).unwrap();
    assert_eq!(links.iter().filter(|link| link.active).count(), 2);
}

#[test]
fn a_leaf_that_cannot_take_a_link_is_refused_without_changing_anything() {
    let f = Fixture::new();
    let h = f.handle();
    let parent = leaf(&h, "parent", PlanTaskStatus::Pending);
    let child = h
        .update_conversation_plan(update(
            revision(&h),
            vec![add("child", Some(TaskRef::Id(parent.clone())), "child")],
        ))
        .unwrap();
    let done = leaf(&h, "done", PlanTaskStatus::Completed);
    let open = leaf(&h, "open", PlanTaskStatus::InProgress);
    h.bind_conversation_plan_link(take("run-1", &open)).unwrap();
    let plan_id = child.plan_id.clone().unwrap();
    let before = (revision(&h), f.plan_events());
    for (task, expected) in [
        (
            parent.as_str(),
            PlanRejection::LinkTargetNotLeaf(parent.clone()),
        ),
        (
            done.as_str(),
            PlanRejection::LinkTargetCompleted(done.clone()),
        ),
        (open.as_str(), PlanRejection::LinkTargetTaken(open.clone())),
        (
            "plan-other:1",
            PlanRejection::ForeignTask("plan-other:1".into()),
        ),
        (
            &format!("{plan_id}:99"),
            PlanRejection::UnknownTask(format!("{plan_id}:99")),
        ),
    ] {
        let error = h
            .bind_conversation_plan_link(take("run-x", task))
            .unwrap_err();
        assert_eq!(rejection(&error), &expected);
    }
    assert_eq!((revision(&h), f.plan_events()), before);
    assert_eq!(h.conversation_plan_links(THREAD).unwrap().len(), 1);
    // A plan that was never created has no task to name.
    let other = Fixture::new();
    let error = other
        .handle()
        .bind_conversation_plan_link(take("run-1", "plan-x:1"))
        .unwrap_err();
    assert!(matches!(
        rejection(&error),
        PlanRejection::ForeignTask(_) | PlanRejection::UnknownTask(_)
    ));
}

#[test]
fn a_full_plan_refuses_the_auto_created_leaf_and_nothing_is_stored() {
    let f = Fixture::new();
    let h = f.handle();
    let operations = (0..PLAN_MAX_NODES)
        .map(|n| add(&format!("t{n}"), None, "task"))
        .collect::<Vec<_>>();
    for chunk in operations.chunks(32) {
        let current = revision(&h);
        h.update_conversation_plan(update(current, chunk.to_vec()))
            .unwrap();
    }
    let before = (revision(&h), f.plan_events());
    let error = h
        .bind_conversation_plan_link(create("run-1", "one too many"))
        .unwrap_err();
    assert!(matches!(
        rejection(&error),
        PlanRejection::TooManyNodes { .. }
    ));
    assert_eq!((revision(&h), f.plan_events()), before);
    assert!(h.conversation_plan_links(THREAD).unwrap().is_empty());
}

#[test]
fn binding_the_same_source_again_finds_the_leaf_and_adds_nothing() {
    let f = Fixture::new();
    let h = f.handle();
    let first = h
        .bind_conversation_plan_link(create("run-1", "work"))
        .unwrap();
    let (_, task_id, _) = bound(&first);
    let again = h
        .bind_conversation_plan_link(create("run-1", "work"))
        .unwrap();
    assert!(!again.changed);
    assert_eq!(
        again.link,
        Some(PlanLinkOutcome::AlreadyBound {
            plan_id: first.plan_id.clone().unwrap(),
            task_id: task_id.clone(),
        })
    );
    assert_eq!(revision(&h), 1);
    assert_eq!(
        h.conversation_plan_tree(THREAD, None, None)
            .unwrap()
            .nodes
            .len(),
        1
    );
    let other = PlanLinkBind {
        thread_id: "thread-other".into(),
        ..create("run-1", "work")
    };
    let error = h.bind_conversation_plan_link(other).unwrap_err();
    assert_eq!(rejection(&error), &PlanRejection::BindingConflict);
}

#[test]
fn a_notice_sets_the_state_once_and_a_redelivery_changes_neither_revision_nor_event() {
    let f = Fixture::new();
    let h = f.handle();
    let (_, task, _) = bound(
        &h.bind_conversation_plan_link(create("run-1", "work"))
            .unwrap(),
    );
    let table = [
        PlanTaskStatus::InProgress,
        PlanTaskStatus::Blocked,
        PlanTaskStatus::InProgress,
        PlanTaskStatus::Completed,
        PlanTaskStatus::Interrupted,
        PlanTaskStatus::Pending,
    ];
    for (n, status) in table.into_iter().enumerate() {
        let applied = h
            .project_conversation_plan_link(notice("run-1", status, 0))
            .unwrap();
        assert!(applied.changed, "{status:?}");
        assert_eq!(applied.revision, 2 + n as u64);
        assert_eq!(applied.link, Some(PlanLinkOutcome::Projected));
        match changed(&applied) {
            ConversationPlanEvent::Changed {
                cause,
                source_run_id,
                ..
            } => {
                assert_eq!(*cause, PlanChangeCause::RuntimeLink);
                assert_eq!(source_run_id.as_deref(), Some("run-1"));
            }
        }
        assert_eq!(status_of(&h, &task), Some(status));
        let events = f.plan_events();
        let again = h
            .project_conversation_plan_link(notice("run-1", status, 0))
            .unwrap();
        assert!(!again.changed && again.event.is_none());
        assert_eq!(again.link, Some(PlanLinkOutcome::Projected));
        assert_eq!(f.plan_events(), events);
        assert_eq!(revision(&h), applied.revision);
    }
    let progress = h.conversation_plan_summary(THREAD).unwrap().progress;
    assert_eq!(progress.leaf_counts.pending, 1);
    assert_eq!(
        h.conversation_plan_history(THREAD, None, None)
            .unwrap()
            .entries
            .len(),
        7
    );
}

#[test]
fn an_older_stamp_or_another_generation_is_ignored_and_an_unknown_source_is_not_linked() {
    let f = Fixture::new();
    let h = f.handle();
    let mut bind = create("lane-1", "managed");
    bind.source = PlanLinkSource {
        kind: PlanLinkKind::Lane,
        source_id: "lane-1".into(),
        parent_run_id: None,
        generation: 3,
    };
    bind.stamp = 5;
    let (_, task, _) = bound(&h.bind_conversation_plan_link(bind).unwrap());
    let lane = |status, stamp, generation| PlanLinkProjection {
        kind: PlanLinkKind::Lane,
        source_id: "lane-1".into(),
        generation,
        stamp,
        status,
        guard: ProjectionGuard::Any,
        source_run_id: None,
    };
    let current = lane(PlanTaskStatus::InProgress, 6, Some(3));
    assert!(h.project_conversation_plan_link(current).unwrap().changed);
    for stale in [
        lane(PlanTaskStatus::Completed, 5, Some(3)),
        lane(PlanTaskStatus::Completed, 7, Some(2)),
        lane(PlanTaskStatus::Completed, 7, Some(4)),
    ] {
        let ignored = h.project_conversation_plan_link(stale).unwrap();
        assert!(!ignored.changed);
        assert_eq!(ignored.link, Some(PlanLinkOutcome::Stale));
    }
    assert_eq!(status_of(&h, &task), Some(PlanTaskStatus::InProgress));
    assert!(
        h.project_conversation_plan_link(lane(PlanTaskStatus::Completed, 7, Some(3)))
            .unwrap()
            .changed
    );
    let unknown = h
        .project_conversation_plan_link(notice("run-none", PlanTaskStatus::Completed, 0))
        .unwrap();
    assert_eq!(unknown.link, Some(PlanLinkOutcome::NotLinked));
    assert!(!unknown.changed);
}

#[test]
fn the_active_only_guard_gives_up_on_a_live_leaf_but_leaves_a_settled_state_alone() {
    let f = Fixture::new();
    let h = f.handle();
    let (_, task, _) = bound(
        &h.bind_conversation_plan_link(create("run-1", "work"))
            .unwrap(),
    );
    let guarded = |status| PlanLinkProjection {
        guard: ProjectionGuard::OnlyWhileActive,
        ..notice("run-1", status, 0)
    };
    assert!(
        h.project_conversation_plan_link(guarded(PlanTaskStatus::Interrupted))
            .unwrap()
            .changed
    );
    h.project_conversation_plan_link(notice("run-1", PlanTaskStatus::Completed, 0))
        .unwrap();
    let kept = h
        .project_conversation_plan_link(guarded(PlanTaskStatus::Interrupted))
        .unwrap();
    assert!(!kept.changed);
    assert_eq!(status_of(&h, &task), Some(PlanTaskStatus::Completed));
}

#[test]
fn the_models_own_state_change_ends_the_tracking_and_a_late_notice_cannot_restore_it() {
    let f = Fixture::new();
    let h = f.handle();
    let (_, task, _) = bound(
        &h.bind_conversation_plan_link(create("run-1", "work"))
            .unwrap(),
    );
    h.project_conversation_plan_link(notice("run-1", PlanTaskStatus::InProgress, 0))
        .unwrap();
    let rev = revision(&h);
    h.update_conversation_plan(update(rev, vec![set(&task, PlanTaskStatus::Blocked)]))
        .unwrap();
    assert!(!h.conversation_plan_links(THREAD).unwrap()[0].active);
    let late = h
        .project_conversation_plan_link(notice("run-1", PlanTaskStatus::Completed, 0))
        .unwrap();
    assert_eq!(late.link, Some(PlanLinkOutcome::Released));
    assert!(!late.changed);
    assert_eq!(status_of(&h, &task), Some(PlanTaskStatus::Blocked));
    let retried = h
        .bind_conversation_plan_link(create("run-1", "work"))
        .unwrap();
    assert_eq!(retried.link, Some(PlanLinkOutcome::Released));
    assert_eq!(
        h.conversation_plan_tree(THREAD, None, None)
            .unwrap()
            .nodes
            .len(),
        1,
        "the retried bind added no second leaf"
    );
    // The same leaf can follow another source now.
    let next = h.bind_conversation_plan_link(take("run-2", &task)).unwrap();
    assert!(matches!(next.link, Some(PlanLinkOutcome::Bound { .. })));
    assert_eq!(status_of(&h, &task), Some(PlanTaskStatus::Pending));
}

#[test]
fn edits_that_do_not_change_the_state_keep_the_tracking() {
    let f = Fixture::new();
    let h = f.handle();
    let (_, task, _) = bound(
        &h.bind_conversation_plan_link(create("run-1", "work"))
            .unwrap(),
    );
    h.project_conversation_plan_link(notice("run-1", PlanTaskStatus::InProgress, 0))
        .unwrap();
    let other = leaf(&h, "sibling", PlanTaskStatus::Pending);
    for operations in [
        vec![set(&task, PlanTaskStatus::InProgress)],
        vec![edit(&task, Some("renamed"), Some(7))],
        vec![PlanOperation::Move {
            task: TaskRef::Id(task.clone()),
            parent: None,
            position: Some(0),
        }],
        vec![set(&other, PlanTaskStatus::Completed)],
    ] {
        let rev = revision(&h);
        h.update_conversation_plan(update(rev, operations)).unwrap();
        assert!(
            h.conversation_plan_links(THREAD).unwrap()[0].active,
            "still tracked"
        );
    }
    let next = h
        .project_conversation_plan_link(notice("run-1", PlanTaskStatus::Completed, 0))
        .unwrap();
    assert!(next.changed);
    assert_eq!(status_of(&h, &task), Some(PlanTaskStatus::Completed));
}

#[test]
fn becoming_a_parent_removing_and_clearing_each_end_the_tracking() {
    let f = Fixture::new();
    let h = f.handle();
    let (_, parent_leaf, _) = bound(
        &h.bind_conversation_plan_link(create("run-1", "to parent"))
            .unwrap(),
    );
    let (_, removed, _) = bound(
        &h.bind_conversation_plan_link(create("run-2", "to remove"))
            .unwrap(),
    );
    let (_, cleared, _) = bound(
        &h.bind_conversation_plan_link(create("run-3", "to clear"))
            .unwrap(),
    );
    let active = |h: &StorageHandle| {
        h.conversation_plan_links(THREAD)
            .unwrap()
            .into_iter()
            .filter(|link| link.active)
            .map(|link| link.task_id)
            .collect::<Vec<_>>()
    };
    let rev = revision(&h);
    h.update_conversation_plan(update(
        rev,
        vec![add("sub", Some(TaskRef::Id(parent_leaf.clone())), "sub")],
    ))
    .unwrap();
    assert!(!active(&h).contains(&parent_leaf));
    let rev = revision(&h);
    h.update_conversation_plan(update(
        rev,
        vec![PlanOperation::Remove {
            task: TaskRef::Id(removed.clone()),
        }],
    ))
    .unwrap();
    assert_eq!(active(&h), vec![cleared.clone()]);
    let rev = revision(&h);
    h.update_conversation_plan(update(rev, vec![PlanOperation::Clear]))
        .unwrap();
    assert!(active(&h).is_empty());
    let late = h
        .project_conversation_plan_link(notice("run-3", PlanTaskStatus::Completed, 0))
        .unwrap();
    assert_eq!(late.link, Some(PlanLinkOutcome::Released));
    assert_eq!(
        h.conversation_plan_summary(THREAD)
            .unwrap()
            .progress
            .node_count,
        0
    );
}

#[test]
fn the_end_of_a_turn_leaves_tracked_leaves_alone_and_interrupts_the_others() {
    let f = Fixture::new();
    let h = f.handle();
    let (_, tracked, _) = bound(
        &h.bind_conversation_plan_link(create("run-1", "tracked"))
            .unwrap(),
    );
    h.project_conversation_plan_link(notice("run-1", PlanTaskStatus::InProgress, 0))
        .unwrap();
    let manual = leaf(&h, "manual", PlanTaskStatus::InProgress);
    let applied = h
        .reconcile_conversation_plan(THREAD, Some("run-root"))
        .unwrap();
    assert!(applied.changed);
    assert_eq!(status_of(&h, &tracked), Some(PlanTaskStatus::InProgress));
    assert_eq!(status_of(&h, &manual), Some(PlanTaskStatus::Interrupted));
    let again = h
        .reconcile_conversation_plan(THREAD, Some("run-root"))
        .unwrap();
    assert!(!again.changed, "only the tracked in_progress leaf is left");
    // Once the tracking ended, the leaf is an ordinary one again.
    let rev = revision(&h);
    h.update_conversation_plan(update(rev, vec![set(&tracked, PlanTaskStatus::Pending)]))
        .unwrap();
    let rev = revision(&h);
    h.update_conversation_plan(update(rev, vec![set(&tracked, PlanTaskStatus::InProgress)]))
        .unwrap();
    assert!(h.reconcile_conversation_plan(THREAD, None).unwrap().changed);
    assert_eq!(status_of(&h, &tracked), Some(PlanTaskStatus::Interrupted));
}

#[test]
fn a_plan_that_moves_to_another_thread_takes_no_link_along() {
    let f = Fixture::new();
    let h = f.handle();
    let (_, task, _) = bound(
        &h.bind_conversation_plan_link(create("run-1", "work"))
            .unwrap(),
    );
    assert!(h.rebind_conversation_plan(THREAD, "thread-next").unwrap());
    assert!(
        h.conversation_plan_links(THREAD)
            .unwrap()
            .iter()
            .all(|link| !link.active)
    );
    let late = h
        .project_conversation_plan_link(notice("run-1", PlanTaskStatus::Completed, 0))
        .unwrap();
    assert_eq!(late.link, Some(PlanLinkOutcome::Released));
    assert_eq!(
        h.conversation_plan_task("thread-next", &task)
            .unwrap()
            .node
            .status,
        Some(PlanTaskStatus::Pending)
    );
}

#[test]
fn a_deleted_owner_refuses_a_bind_and_a_notice_only_ends_the_link() {
    let f = Fixture::new();
    let h = f.handle();
    let (_, task, _) = bound(
        &h.bind_conversation_plan_link(create("run-1", "work"))
            .unwrap(),
    );
    f.sql()
        .execute(
            "INSERT INTO thread_tombstones(thread_id, family_key, deleted_at_ns) \
             VALUES (?1, 'family', 1)",
            [THREAD],
        )
        .unwrap();
    let error = h
        .bind_conversation_plan_link(create("run-2", "late"))
        .unwrap_err();
    assert!(matches!(error, StorageError::Tombstoned { .. }));
    let late = h
        .project_conversation_plan_link(notice("run-1", PlanTaskStatus::Completed, 0))
        .unwrap();
    assert_eq!(late.link, Some(PlanLinkOutcome::Released));
    assert_eq!(
        f.count("SELECT COUNT(*) FROM conversation_plan_links WHERE state = 'active'"),
        0
    );
    let _ = task;
}

#[test]
fn a_notice_racing_the_models_state_change_leaves_the_models_value_and_no_tracking() {
    let f = Fixture::new();
    let h = f.handle();
    let (_, task, _) = bound(
        &h.bind_conversation_plan_link(create("run-1", "work"))
            .unwrap(),
    );
    let rev = revision(&h);
    let barrier = Arc::new(Barrier::new(2));
    let model = {
        let (h, barrier, task) = (h.clone(), barrier.clone(), task.clone());
        thread::spawn(move || {
            barrier.wait();
            h.update_conversation_plan(update(rev, vec![set(&task, PlanTaskStatus::Blocked)]))
        })
    };
    let runtime = {
        let (h, barrier) = (h.clone(), barrier.clone());
        thread::spawn(move || {
            barrier.wait();
            h.project_conversation_plan_link(notice("run-1", PlanTaskStatus::Completed, 0))
        })
    };
    let model = model.join().unwrap();
    let runtime = runtime.join().unwrap().unwrap();
    match model {
        // The notice went first: the model's batch was computed against the old revision.
        Err(StorageError::StaleRevision { .. }) => {
            assert!(runtime.changed);
            assert_eq!(status_of(&h, &task), Some(PlanTaskStatus::Completed));
            assert!(h.conversation_plan_links(THREAD).unwrap()[0].active);
        }
        Ok(_) => {
            assert_eq!(runtime.link, Some(PlanLinkOutcome::Released));
            assert_eq!(status_of(&h, &task), Some(PlanTaskStatus::Blocked));
            assert!(!h.conversation_plan_links(THREAD).unwrap()[0].active);
        }
        Err(other) => panic!("{other:?}"),
    }
}

#[test]
fn the_reminder_read_is_a_marker_and_names_only_the_open_leaves_and_what_follows_them() {
    use storage::conversation_plan::PlanLeafFollow;
    let f = Fixture::new();
    let h = f.handle();
    let none = h.conversation_plan_reminder_read(THREAD, true).unwrap();
    assert_eq!(
        (none.plan_id.clone(), none.revision, none.node_count),
        (None, 0, 0)
    );
    assert_eq!(none.open_leaves, Some(Vec::new()));

    let (_, tracked, _) = bound(
        &h.bind_conversation_plan_link(create("run-1", "tracked"))
            .unwrap(),
    );
    let manual = leaf(&h, "manual", PlanTaskStatus::InProgress);
    let done = leaf(&h, "done", PlanTaskStatus::Completed);
    let marker = h.conversation_plan_reminder_read(THREAD, false).unwrap();
    assert_eq!(marker.open_leaves, None, "the leaves are read on request");
    assert_eq!(marker.node_count, 3);
    assert_eq!(marker.revision, revision(&h));
    assert!(marker.plan_bytes > 0);

    let detail = h.conversation_plan_reminder_read(THREAD, true).unwrap();
    let leaves = detail.open_leaves.unwrap();
    assert_eq!(
        leaves
            .iter()
            .map(|leaf| (leaf.task_id.clone(), leaf.follow.clone()))
            .collect::<Vec<_>>(),
        vec![
            (
                tracked.clone(),
                PlanLeafFollow::Delegate {
                    source_id: "run-1".into()
                }
            ),
            (manual.clone(), PlanLeafFollow::Manual),
        ],
        "a completed leaf is not open ({done})"
    );

    // A parent is not a leaf; the model taking over the tracked leaf makes it its own.
    let rev = revision(&h);
    h.update_conversation_plan(update(rev, vec![set(&tracked, PlanTaskStatus::Blocked)]))
        .unwrap();
    let leaves = h
        .conversation_plan_reminder_read(THREAD, true)
        .unwrap()
        .open_leaves
        .unwrap();
    assert!(
        leaves
            .iter()
            .all(|leaf| leaf.follow == PlanLeafFollow::Manual)
    );
    assert_eq!(leaves.len(), 2);

    // A cleared plan is empty and keeps its revision.
    let rev = revision(&h);
    h.update_conversation_plan(update(rev, vec![PlanOperation::Clear]))
        .unwrap();
    let cleared = h.conversation_plan_reminder_read(THREAD, true).unwrap();
    assert_eq!(cleared.node_count, 0);
    assert_eq!(cleared.revision, rev + 1);
    assert!(cleared.plan_id.is_some());
    assert_eq!(cleared.open_leaves, Some(Vec::new()));
}

#[test]
fn the_reminder_read_lists_leaves_for_a_named_plan_only_while_it_is_at_that_revision() {
    use storage::conversation_plan::PlanReminderDetail;
    let f = Fixture::new();
    let h = f.handle();
    leaf(&h, "manual", PlanTaskStatus::Pending);
    let marker = h.conversation_plan_reminder_read(THREAD, false).unwrap();
    let named = |revision| PlanReminderDetail::IfCurrent {
        plan_id: marker.plan_id.clone().unwrap(),
        revision,
    };
    let current = h
        .conversation_plan_reminder_read(THREAD, named(marker.revision))
        .unwrap();
    assert_eq!(current.open_leaves.map(|leaves| leaves.len()), Some(1));
    // The plan moved on since the count was taken: the marker is read, the leaves are not.
    let moved = h
        .conversation_plan_reminder_read(THREAD, named(marker.revision - 1))
        .unwrap();
    assert_eq!(moved.revision, marker.revision);
    assert_eq!(moved.open_leaves, None);
    let other = PlanReminderDetail::IfCurrent {
        plan_id: "another-plan".into(),
        revision: marker.revision,
    };
    assert_eq!(
        h.conversation_plan_reminder_read(THREAD, other)
            .unwrap()
            .open_leaves,
        None
    );
}
