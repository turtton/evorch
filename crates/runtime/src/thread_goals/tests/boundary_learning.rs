//! Learning at a conversation boundary: the idle debounce on an injected clock, the diff
//! between passes, what is skipped before any message is read, and how it meets a goal.
use super::*;
use crate::escalation_review::support::SingleQuestion as _;
use crate::idle_compaction::ManualIdleClock;
use crate::learning_boundary::{
    BoundaryCancel, BoundaryOutcome, BoundaryRequest, BoundaryResult, BoundarySkip,
    BoundaryTrigger, IDLE_DEBOUNCE,
};
use crate::run::WaitingObservation;
use serde_json::Value;
use tokio::sync::broadcast::{Receiver, error::TryRecvError};

fn boundary_runtime(
    runtime: AgentRuntime,
    model: &Model,
    auto_on_boundaries: bool,
    daily_limit: u32,
) -> (AgentRuntime, Arc<ManualIdleClock>) {
    let clock = ManualIdleClock::new();
    let runtime = runtime
        .with_idle_clock(clock.clone())
        .with_learning(crate::memory_queue::LearningSettings {
            writer: model._storage.handle(),
            storage: storage::StorageConfig {
                db_path: model._dir.path().join("review.db"),
                ..Default::default()
            },
            project: "test".into(),
            quick: crate::ModelPreference {
                profile: "quick".into(),
                model: None,
                reasoning_effort: None,
                daybreak: Default::default(),
                speed: Default::default(),
            },
        })
        .with_self_improvement(crate::self_improvement::ImprovementSettings {
            writer: model._storage.handle(),
            project: "test".into(),
            policy: crate::self_improvement::ImprovementPolicy {
                auto_on_boundaries,
                daily_limit,
                ..Default::default()
            },
        });
    (runtime, clock)
}

async fn result(results: &mut Receiver<BoundaryResult>) -> BoundaryOutcome {
    results.recv().await.unwrap().outcome
}

async fn admitted(results: &mut Receiver<BoundaryResult>) -> String {
    match result(results).await {
        BoundaryOutcome::Admitted { task_id } => task_id,
        other => panic!("expected an admitted pass, got {other:?}"),
    }
}

/// Waits on the job's own changes, never on the time it takes.
async fn job_ended(runtime: &AgentRuntime, task: &str) {
    let mut changed = runtime.subscribe_learning_changes();
    loop {
        if runtime
            .learning_job_status(task)
            .unwrap()
            .is_some_and(|job| job.state.is_terminal())
        {
            return;
        }
        changed.changed().await.unwrap();
    }
}

/// The message window of the source each extraction run listed, in the order the runs were made.
fn windows_listed(runtime: &AgentRuntime, model: &Model) -> Vec<Value> {
    let mut lessons: Vec<_> = runtime
        .list_agents()
        .into_iter()
        .filter(|run| run.category.as_deref() == Some("lesson"))
        .map(|run| run.run_id)
        .collect();
    lessons.sort();
    let requests = model.requests.lock().unwrap();
    lessons
        .iter()
        .map(|lesson| {
            requests
                .iter()
                .rfind(|(run, _, _)| *run == lesson.to_string())
                .and_then(|(_, messages, _)| listing(messages))
                .expect("the extraction listed its source")
        })
        .collect()
}

fn listing(messages: &[Message]) -> Option<Value> {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| {
            let ContentBlock::ToolResult { content, .. } = block else {
                return None;
            };
            content.iter().find_map(|part| match part {
                providers::ToolResultContent::Text { text } => {
                    serde_json::from_str::<Value>(text).ok()
                }
                _ => None,
            })
        })
}

fn issue_drafts(model: &Model) -> i64 {
    rusqlite::Connection::open(model._dir.path().join("review.db"))
        .unwrap()
        .query_row("SELECT COUNT(*) FROM issue_submission_drafts", [], |row| {
            row.get(0)
        })
        .unwrap()
}

#[tokio::test]
async fn an_idle_conversation_is_learned_once_after_the_debounce_then_only_what_is_new() {
    let (runtime, model, mut events) = harness(vec![Step::Stop, Step::Stop], vec![]);
    let (runtime, clock) = boundary_runtime(runtime, &model, true, 20);
    let mut results = runtime.subscribe_boundary_results();
    let root = start(&runtime, Role::Worker, true);
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    clock.wait_for_sleepers(1).await;

    clock.advance(IDLE_DEBOUNCE - std::time::Duration::from_secs(1));
    assert_eq!(
        runtime.boundary_plans_for_test(),
        0,
        "nothing is read early"
    );
    assert!(matches!(results.try_recv(), Err(TryRecvError::Empty)));

    clock.advance(std::time::Duration::from_secs(1));
    let first = admitted(&mut results).await;
    job_ended(&runtime, &first).await;

    // A new turn repeats the assistant's earlier text. It is a new message at a new
    // position, so it is offered again; the first prompt, unchanged, is not.
    runtime.send_message(root, "Thank you".into()).unwrap();
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    clock.wait_for_sleepers(1).await;
    clock.advance(IDLE_DEBOUNCE);
    let second = admitted(&mut results).await;
    job_ended(&runtime, &second).await;

    let windows: Vec<_> = windows_listed(&runtime, &model)
        .iter()
        .map(|listing| {
            let window = &listing["runs"][0]["message_window"];
            (
                window["first_ordinal"].as_u64().unwrap(),
                window["last_ordinal"].as_u64().unwrap(),
                window["selected_messages"].as_u64().unwrap(),
            )
        })
        .collect();
    // The second pass holds the two new messages, the repeated answer included, and
    // nothing of the first.
    assert_eq!(windows, [(0, 1, 2), (2, 3, 2)]);

    // One request per idle period, whatever came of it.
    clock.advance(IDLE_DEBOUNCE);
    assert!(matches!(results.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(issue_drafts(&model), 0, "no issue is prepared on this path");
    runtime.stop(root, StopScope::SelfOnly).unwrap();
    runtime.wait(root).await.unwrap();
}

#[tokio::test]
async fn a_close_learns_at_once_and_a_skip_reads_no_message() {
    for (auto_on_boundaries, daily_limit, expected) in [
        (false, 20, BoundarySkip::Disabled),
        (true, 0, BoundarySkip::Quota),
    ] {
        let (runtime, model, mut events) = harness(vec![Step::Stop], vec![]);
        let (runtime, _clock) = boundary_runtime(runtime, &model, auto_on_boundaries, daily_limit);
        let mut results = runtime.subscribe_boundary_results();
        let root = start(&runtime, Role::Worker, true);
        phase(&mut events, root, AgentRunPhase::Waiting).await;
        let request = || BoundaryRequest {
            root,
            thread_id: "thread".into(),
            trigger: BoundaryTrigger::Close {
                close_id: "close-1".into(),
            },
        };
        runtime.request_boundary_learning(request()).unwrap();
        assert_eq!(
            result(&mut results).await,
            BoundaryOutcome::Skipped(expected)
        );
        assert_eq!(runtime.boundary_plans_for_test(), 0);
        runtime.stop(root, StopScope::SelfOnly).unwrap();
        runtime.wait(root).await.unwrap();
    }

    // Enabled with quota left, a close does not wait for the debounce.
    let (runtime, model, mut events) = harness(vec![Step::Stop], vec![]);
    let (runtime, clock) = boundary_runtime(runtime, &model, true, 20);
    let mut results = runtime.subscribe_boundary_results();
    let root = start(&runtime, Role::Worker, true);
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    runtime
        .request_boundary_learning(BoundaryRequest {
            root,
            thread_id: "thread".into(),
            trigger: BoundaryTrigger::Close {
                close_id: "close-2".into(),
            },
        })
        .unwrap();
    let task = admitted(&mut results).await;
    assert_eq!(clock.sleepers(), 1, "the idle count was left untouched");
    job_ended(&runtime, &task).await;
    runtime.stop(root, StopScope::SelfOnly).unwrap();
    runtime.wait(root).await.unwrap();
}

#[tokio::test]
async fn input_is_adopted_while_a_request_waits_to_start_and_withdraws_it() {
    let (runtime, model, mut events) = harness(vec![Step::Stop, Step::Stop], vec![]);
    let (runtime, clock) = boundary_runtime(runtime, &model, true, 20);
    let mut results = runtime.subscribe_boundary_results();
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    *runtime.shared.boundary.hold.lock().unwrap() = Some((arrived.clone(), release.clone()));
    let root = start(&runtime, Role::Worker, true);
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    clock.wait_for_sleepers(1).await;
    clock.advance(IDLE_DEBOUNCE);
    arrived.notified().await;

    // The request is held before storage. The wait loop still takes the next input.
    runtime.send_message(root, "One more thing".into()).unwrap();
    phase(&mut events, root, AgentRunPhase::Running).await;
    release.notify_one();

    assert_eq!(
        result(&mut results).await,
        BoundaryOutcome::Cancelled(BoundaryCancel::NewInput)
    );
    assert_eq!(runtime.boundary_plans_for_test(), 0);
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    runtime.stop(root, StopScope::SelfOnly).unwrap();
    runtime.wait(root).await.unwrap();
}

#[tokio::test]
async fn only_a_descendant_that_is_not_waiting_for_its_next_input_is_busy() {
    let (runtime, model, mut events) = harness(vec![Step::Stop, Step::Stop, Step::Stop], vec![]);
    let (runtime, _clock) = boundary_runtime(runtime, &model, true, 20);
    let root = start(&runtime, Role::Worker, true);
    phase(&mut events, root, AgentRunPhase::Waiting).await;

    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    model
        .child
        .lock()
        .unwrap()
        .push_back(Step::Hold(started.clone(), release.clone()));
    let working = runtime
        .delegate_background_as_child(root, Role::Explorer, "Working", RunConfig::default())
        .unwrap();
    started.notified().await;
    assert!(runtime.boundary_descendants(root).busy);
    release.notify_one();
    runtime.wait(working).await.unwrap();
    assert!(!runtime.boundary_descendants(root).busy);

    model.child.lock().unwrap().push_back(Step::Stop);
    let finished = runtime
        .delegate_background_as_child(
            root,
            Role::Explorer,
            "Finished turn",
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    phase(&mut events, finished, AgentRunPhase::Waiting).await;
    assert!(
        !runtime.boundary_descendants(root).busy,
        "a child that finished its turn and waits for input does not hold the debounce"
    );

    // The same child, now waiting for an answer, is busy.
    crate::runtime::lock_runs(&runtime.shared.runs)
        .get_mut(&finished)
        .unwrap()
        .waiting = Some(WaitingObservation::BlockingQuestions);
    assert!(runtime.boundary_descendants(root).busy);
    runtime.stop(root, StopScope::Subtree).unwrap();
    runtime.wait(root).await.unwrap();
}

#[tokio::test]
async fn a_completed_goal_has_taken_the_conversation_so_the_idle_pass_finds_nothing_new() {
    let (runtime, model, mut events) = harness(
        vec![
            Step::Create,
            Step::Stop,
            Step::Check(true),
            Step::Stop,
            Step::Stop,
        ],
        vec![],
    );
    let (runtime, clock) = boundary_runtime(runtime, &model, true, 20);
    let mut results = runtime.subscribe_boundary_results();
    let root = start(&runtime, Role::Worker, true);
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    assert_eq!(
        runtime.thread_goal("thread").unwrap().phase,
        ThreadGoalPhase::Complete
    );
    runtime.wait_learning(root).await.unwrap().unwrap();

    clock.wait_for_sleepers(1).await;
    clock.advance(IDLE_DEBOUNCE);
    assert_eq!(
        result(&mut results).await,
        BoundaryOutcome::Skipped(BoundarySkip::NoChange)
    );
    assert_eq!(runtime.boundary_plans_for_test(), 1);
    runtime.stop(root, StopScope::SelfOnly).unwrap();
    runtime.wait(root).await.unwrap();
}

/// The final outcome of one request, however many attempts it took.
async fn settled(handle: crate::learning_boundary::BoundaryHandle) -> BoundaryOutcome {
    let mut outcome = handle.outcome;
    outcome
        .wait_for(BoundaryOutcome::is_final)
        .await
        .unwrap()
        .clone()
}

fn close_request(root: RunId, close_id: &str) -> BoundaryRequest {
    BoundaryRequest {
        root,
        thread_id: "thread".into(),
        trigger: BoundaryTrigger::Close {
            close_id: close_id.into(),
        },
    }
}

/// Lets the wait loop take in what just changed: its timer count is the observable result.
async fn sleepers_settle(clock: &ManualIdleClock, count: usize) {
    while clock.sleepers() != count {
        tokio::task::yield_now().await;
    }
}

fn first_ordinals(runtime: &AgentRuntime, model: &Model) -> Vec<u64> {
    windows_listed(runtime, model)
        .iter()
        .map(|listing| {
            listing["runs"][0]["message_window"]["first_ordinal"]
                .as_u64()
                .unwrap()
        })
        .collect()
}

#[tokio::test]
async fn a_question_holds_the_debounce_and_a_finished_or_woken_child_decides_when_it_counts() {
    let (runtime, model, mut events) = harness(vec![Step::Stop; 8], vec![]);
    let (runtime, clock) = boundary_runtime(runtime, &model, true, 20);
    let mut results = runtime.subscribe_boundary_results();
    let mut bus = runtime.event_bus().subscribe();
    let root = start(&runtime, Role::Worker, true);
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    sleepers_settle(&clock, 1).await;

    // The child asks and waits for the answer: the root does not count while it does.
    let (woken, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    model.child.lock().unwrap().extend([
        Step::Ask,
        // The turn that waits for the answer, then the turn that takes it in.
        Step::Stop,
        Step::Stop,
        Step::Hold(woken.clone(), release.clone()),
    ]);
    let child = runtime
        .delegate_background_as_child(
            root,
            Role::Explorer,
            "Asks",
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    let question = loop {
        if let event_bus::EventKind::Tool(event_bus::ToolEvent::UserQuestionUpdated { question }) =
            bus.recv().await.unwrap().kind
            && question.answer.is_none()
        {
            break question.id;
        }
    };
    phase(&mut events, child, AgentRunPhase::Waiting).await;
    assert_eq!(
        runtime
            .list_agents()
            .into_iter()
            .find(|run| run.run_id == child)
            .unwrap()
            .waiting,
        Some(WaitingObservation::BlockingQuestions)
    );
    sleepers_settle(&clock, 0).await;
    clock.advance(IDLE_DEBOUNCE * 2);
    assert!(matches!(results.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(runtime.boundary_plans_for_test(), 0);

    // Answered, the child finishes its turn and waits for its next input: that is not busy.
    runtime.answer_user_question(&question, "Option A").unwrap();
    phase(&mut events, child, AgentRunPhase::Waiting).await;
    sleepers_settle(&clock, 1).await;

    // The child works again: the count stops, and the time that passed meanwhile does not
    // carry over to the count that starts when it has finished.
    runtime
        .send_message(child, "One more question".into())
        .unwrap();
    woken.notified().await;
    sleepers_settle(&clock, 0).await;
    clock.advance(IDLE_DEBOUNCE - std::time::Duration::from_secs(1));
    release.notify_one();
    phase(&mut events, child, AgentRunPhase::Waiting).await;
    sleepers_settle(&clock, 1).await;
    clock.advance(std::time::Duration::from_secs(1));
    assert_eq!(clock.sleepers(), 1, "the new count is not over yet");
    assert!(matches!(results.try_recv(), Err(TryRecvError::Empty)));

    clock.advance(IDLE_DEBOUNCE);
    let task = admitted(&mut results).await;
    job_ended(&runtime, &task).await;
    runtime.stop(root, StopScope::Subtree).unwrap();
    runtime.wait(root).await.unwrap();
}

#[tokio::test]
async fn a_pass_is_skipped_before_any_message_is_read_when_the_quota_is_spent_or_a_job_is_open() {
    // The quota: one admission a day, spent by the first idle period.
    let (runtime, model, mut events) = harness(vec![Step::Stop, Step::Stop], vec![]);
    let (runtime, clock) = boundary_runtime(runtime, &model, true, 1);
    let mut results = runtime.subscribe_boundary_results();
    let root = start(&runtime, Role::Worker, true);
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    sleepers_settle(&clock, 1).await;
    clock.advance(IDLE_DEBOUNCE);
    let first = admitted(&mut results).await;
    job_ended(&runtime, &first).await;
    runtime.send_message(root, "Thank you".into()).unwrap();
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    sleepers_settle(&clock, 1).await;
    clock.advance(IDLE_DEBOUNCE);
    assert_eq!(
        result(&mut results).await,
        BoundaryOutcome::Skipped(BoundarySkip::Quota)
    );
    assert_eq!(runtime.boundary_plans_for_test(), 1, "only the first read");
    runtime.stop(root, StopScope::SelfOnly).unwrap();
    runtime.wait(root).await.unwrap();

    // No learning route: no idle count starts, and a close is answered without a read.
    let (runtime, model, mut events) = harness(vec![Step::Stop], vec![]);
    let runtime = runtime
        .with_idle_clock(ManualIdleClock::new())
        .with_self_improvement(crate::self_improvement::ImprovementSettings {
            writer: model._storage.handle(),
            project: "test".into(),
            policy: crate::self_improvement::ImprovementPolicy {
                auto_on_boundaries: true,
                ..Default::default()
            },
        });
    let root = start(&runtime, Role::Worker, true);
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    let handle = runtime
        .request_boundary_learning(close_request(root, "close-no-route"))
        .unwrap();
    assert_eq!(
        settled(handle).await,
        BoundaryOutcome::Skipped(BoundarySkip::NoRoute)
    );
    assert_eq!(runtime.boundary_plans_for_test(), 0);
    runtime.stop(root, StopScope::SelfOnly).unwrap();
    runtime.wait(root).await.unwrap();

    // An open job of the same source: the next period waits for it and reads nothing.
    let (runtime, model, mut events) = harness(vec![Step::Stop, Step::Stop], vec![]);
    let (runtime, clock) = boundary_runtime(runtime, &model, true, 20);
    let mut results = runtime.subscribe_boundary_results();
    let (extracting, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    *model.lesson_hold.lock().unwrap() = Some((extracting.clone(), release.clone()));
    let root = start(&runtime, Role::Worker, true);
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    sleepers_settle(&clock, 1).await;
    clock.advance(IDLE_DEBOUNCE);
    let first = admitted(&mut results).await;
    extracting.notified().await;
    runtime.send_message(root, "Thank you".into()).unwrap();
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    sleepers_settle(&clock, 1).await;
    clock.advance(IDLE_DEBOUNCE);
    runtime.shared.boundary.busy.notified().await;
    assert_eq!(
        runtime.boundary_plans_for_test(),
        1,
        "nothing read while open"
    );
    release.notify_one();
    job_ended(&runtime, &first).await;
    let second = admitted(&mut results).await;
    job_ended(&runtime, &second).await;
    runtime.stop(root, StopScope::SelfOnly).unwrap();
    runtime.wait(root).await.unwrap();
}

#[tokio::test]
async fn a_conversation_with_no_established_project_is_skipped_and_one_with_it_is_filed_there() {
    let project = tempfile::tempdir().unwrap();
    let slug = format!(
        "slug:{}",
        project.path().file_name().unwrap().to_string_lossy()
    );
    let (runtime, model, mut events) = harness(vec![Step::Stop, Step::Stop], vec![]);
    let (runtime, _clock) = boundary_runtime(runtime, &model, true, 20);
    let runtime = runtime.with_project_slugs(Arc::new(|root| {
        format!("slug:{}", root.file_name().unwrap().to_string_lossy())
    }));

    // No project on the run and none stored: the core's own project is not a substitute.
    let unplaced = start(&runtime, Role::Worker, true);
    phase(&mut events, unplaced, AgentRunPhase::Waiting).await;
    let handle = runtime
        .request_boundary_learning(close_request(unplaced, "close-unplaced"))
        .unwrap();
    assert_eq!(
        settled(handle).await,
        BoundaryOutcome::Skipped(BoundarySkip::NoProject)
    );
    assert_eq!(runtime.boundary_plans_for_test(), 0);
    runtime.stop(unplaced, StopScope::SelfOnly).unwrap();
    runtime.wait(unplaced).await.unwrap();

    // A run of a project is filed under it.
    let placed = runtime.reserve_run_id();
    runtime.bind_thread_root("placed-thread", placed).unwrap();
    runtime
        .spawn_reserved(
            placed,
            None,
            Role::Worker,
            "Compare the requested options",
            RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                project_root: Some(project.path().to_path_buf()),
                ..Default::default()
            },
        )
        .unwrap();
    phase(&mut events, placed, AgentRunPhase::Waiting).await;
    let mut results = runtime.subscribe_boundary_results();
    runtime
        .request_boundary_learning(BoundaryRequest {
            root: placed,
            thread_id: "placed-thread".into(),
            trigger: BoundaryTrigger::Close {
                close_id: "close-placed".into(),
            },
        })
        .unwrap();
    let task = admitted(&mut results).await;
    let job = runtime
        .learning_job_queue()
        .unwrap()
        .job(&task)
        .unwrap()
        .unwrap();
    assert_eq!(job.project, slug);
    job_ended(&runtime, &task).await;
    runtime.stop(placed, StopScope::SelfOnly).unwrap();
    runtime.wait(placed).await.unwrap();
}

#[tokio::test]
async fn a_goal_that_took_the_roots_leaves_a_close_or_idle_nothing_new_with_or_without_related_roots()
 {
    let (runtime, model, mut events) = harness(
        vec![
            Step::Create,
            Step::Escalate,
            Step::Stop,
            Step::Check(true),
            Step::Stop,
        ],
        vec![],
    );
    let (runtime, _clock) = boundary_runtime(runtime, &model, true, 20);
    let source = start(&runtime, Role::Worker, true);
    let target = loop {
        if let event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::EscalationRequested {
            new_run_id,
            ..
        }) = events.recv().await.unwrap().kind
        {
            break crate::meta::parse_run_id(&new_run_id).unwrap();
        }
    };
    phase(&mut events, target, AgentRunPhase::Waiting).await;
    runtime.wait_learning(target).await.unwrap().unwrap();
    assert_eq!(
        runtime.goal_for_root(target).unwrap().related_root_run_ids,
        vec![source.to_string()]
    );
    let lessons_before = windows_listed(&runtime, &model).len();
    // Both the goal's own root and the related one: each was taken by the goal.
    for (root, close) in [(target, "close-target"), (source, "close-source")] {
        let handle = runtime
            .request_boundary_learning(close_request(root, close))
            .unwrap();
        assert_eq!(
            settled(handle).await,
            BoundaryOutcome::Skipped(BoundarySkip::NoChange),
            "{root}"
        );
    }
    assert_eq!(windows_listed(&runtime, &model).len(), lessons_before);
    runtime.stop(target, StopScope::SelfOnly).unwrap();
    runtime.wait(target).await.unwrap();
}

fn table_count(model: &Model, table: &str) -> i64 {
    rusqlite::Connection::open(model._dir.path().join("review.db"))
        .unwrap()
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}

/// A goal completes on its root (with a related root when `related`); then an idle period
/// or a close of that root comes. Nothing is new to either, so each is skipped after its
/// plan and no job, claim or extraction is added.
async fn goal_then_boundary_finds_nothing(related: bool, idle: bool) {
    let script = if related {
        vec![
            Step::Create,
            Step::Escalate,
            Step::Stop,
            Step::Check(true),
            Step::Stop,
        ]
    } else {
        vec![
            Step::Create,
            Step::Stop,
            Step::Check(true),
            Step::Stop,
            Step::Stop,
        ]
    };
    let (runtime, model, mut events) = harness(script, vec![]);
    let (runtime, clock) = boundary_runtime(runtime, &model, true, 20);
    let mut results = runtime.subscribe_boundary_results();
    let (root, related_root) = if related {
        let source = start(&runtime, Role::Worker, true);
        let target = loop {
            if let event_bus::EventKind::Lifecycle(
                event_bus::LifecycleEvent::EscalationRequested { new_run_id, .. },
            ) = events.recv().await.unwrap().kind
            {
                break crate::meta::parse_run_id(&new_run_id).unwrap();
            }
        };
        phase(&mut events, target, AgentRunPhase::Waiting).await;
        assert_eq!(
            runtime.goal_for_root(target).unwrap().related_root_run_ids,
            vec![source.to_string()]
        );
        (target, Some(source))
    } else {
        let root = start(&runtime, Role::Worker, true);
        phase(&mut events, root, AgentRunPhase::Waiting).await;
        (root, None)
    };
    runtime.wait_learning(root).await.unwrap().unwrap();
    let label = format!("related={related} idle={idle}");
    let before = (
        windows_listed(&runtime, &model).len(),
        table_count(&model, "learning_jobs"),
        table_count(&model, "learning_claims"),
    );

    let outcome = if idle {
        clock.wait_for_sleepers(1).await;
        clock.advance(IDLE_DEBOUNCE);
        loop {
            let result = results.recv().await.unwrap();
            if result.root == root {
                assert_eq!(result.trigger, BoundaryTrigger::Idle, "{label}");
                break result.outcome;
            }
        }
    } else {
        let handle = runtime
            .request_boundary_learning(close_request(root, "close-after-goal"))
            .unwrap();
        settled(handle).await
    };
    assert_eq!(
        outcome,
        BoundaryOutcome::Skipped(BoundarySkip::NoChange),
        "{label}"
    );
    if let (false, Some(source)) = (idle, related_root) {
        let handle = runtime
            .request_boundary_learning(close_request(source, "close-related"))
            .unwrap();
        assert_eq!(
            settled(handle).await,
            BoundaryOutcome::Skipped(BoundarySkip::NoChange),
            "{label}: the related root"
        );
    }
    assert!(
        runtime.boundary_plans_for_test() >= 1,
        "{label}: it planned"
    );
    assert_eq!(
        (
            windows_listed(&runtime, &model).len(),
            table_count(&model, "learning_jobs"),
            table_count(&model, "learning_claims"),
        ),
        before,
        "{label}: no extraction, job or claim is added"
    );
    runtime.stop(root, StopScope::SelfOnly).unwrap();
    runtime.wait(root).await.unwrap();
}

#[tokio::test]
async fn a_goal_leaves_idle_and_close_nothing_new_in_each_related_root_case() {
    for related in [false, true] {
        for idle in [false, true] {
            goal_then_boundary_finds_nothing(related, idle).await;
        }
    }
}

#[tokio::test]
async fn an_idle_pass_does_not_block_a_goal_that_completes_later() {
    let (runtime, model, mut events) = harness(
        vec![
            Step::Stop,
            Step::Create,
            Step::Stop,
            Step::Check(true),
            Step::Stop,
        ],
        vec![],
    );
    let (runtime, clock) = boundary_runtime(runtime, &model, true, 20);
    let mut results = runtime.subscribe_boundary_results();
    let root = start(&runtime, Role::Worker, true);
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    sleepers_settle(&clock, 1).await;
    clock.advance(IDLE_DEBOUNCE);
    let task = admitted(&mut results).await;
    job_ended(&runtime, &task).await;

    runtime
        .send_message(root, "Now compare the options".into())
        .unwrap();
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    assert_eq!(
        runtime.thread_goal("thread").unwrap().phase,
        ThreadGoalPhase::Complete
    );
    runtime.wait_learning(root).await.unwrap().unwrap();
    // The goal is learned from in full again: the idle pass took only a window of its own.
    assert_eq!(first_ordinals(&runtime, &model), [0, 0]);
    runtime.stop(root, StopScope::SelfOnly).unwrap();
    runtime.wait(root).await.unwrap();
}

#[tokio::test]
async fn a_done_pass_ends_the_conversation_for_boundaries_and_a_boundary_leaves_done_the_rest() {
    // Done, then a close: the conversation was taken and is not offered again.
    let (runtime, model, _events) = harness(vec![Step::Stop], vec![]);
    let (runtime, _clock) = boundary_runtime(runtime, &model, true, 20);
    let root = start(&runtime, Role::Worker, false);
    assert_eq!(runtime.wait(root).await.unwrap(), AgentRunPhase::Done);
    runtime.wait_learning(root).await.unwrap().unwrap();
    assert_eq!(windows_listed(&runtime, &model).len(), 1);
    let handle = runtime
        .request_boundary_learning(close_request(root, "after-done"))
        .unwrap();
    assert_eq!(
        settled(handle).await,
        BoundaryOutcome::Skipped(BoundarySkip::Duplicate)
    );
    assert_eq!(runtime.boundary_plans_for_test(), 0);

    // A close while the run works, then its end: Done still learns, from what is new.
    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (runtime, model, _events) = harness(
        vec![Step::Hold(started.clone(), release.clone()), Step::Stop],
        vec![],
    );
    let (runtime, _clock) = boundary_runtime(runtime, &model, true, 20);
    let mut results = runtime.subscribe_boundary_results();
    let root = start(&runtime, Role::Worker, false);
    started.notified().await;
    runtime
        .request_boundary_learning(close_request(root, "while-running"))
        .unwrap();
    let task = admitted(&mut results).await;
    job_ended(&runtime, &task).await;
    release.notify_one();
    assert_eq!(runtime.wait(root).await.unwrap(), AgentRunPhase::Done);
    runtime.wait_learning(root).await.unwrap().unwrap();
    let ordinals = first_ordinals(&runtime, &model);
    assert_eq!(ordinals.len(), 2, "the boundary pass and the Done pass");
    assert!(ordinals[1] > 0, "Done started after what the boundary took");
}

#[tokio::test]
async fn a_done_that_finds_nothing_unseen_after_a_boundary_is_skipped_without_a_job() {
    let (runtime, model, _events) = harness(vec![Step::Stop], vec![]);
    let (runtime, _clock) = boundary_runtime(runtime, &model, true, 20);
    let mut results = runtime.subscribe_boundary_results();
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    *runtime.shared.boundary.done_hold.lock().unwrap() = Some((arrived.clone(), release.clone()));
    let root = start(&runtime, Role::Worker, false);

    // The run is Done and its last message is saved; its Done pass has not frozen anything.
    arrived.notified().await;
    assert_eq!(
        runtime.inspect_agent(root).unwrap().phase,
        AgentRunPhase::Done
    );
    assert_eq!(table_count(&model, "learning_jobs"), 0);

    // A close takes all of it, and that job ends.
    let handle = runtime
        .request_boundary_learning(close_request(root, "close-before-done-pass"))
        .unwrap();
    let task = admitted(&mut results).await;
    assert!(matches!(
        settled(handle).await,
        BoundaryOutcome::Admitted { .. }
    ));
    job_ended(&runtime, &task).await;
    let taken = (
        windows_listed(&runtime, &model).len(),
        table_count(&model, "learning_jobs"),
        table_count(&model, "learning_claims"),
    );
    assert_eq!(taken, (1, 1, 1));

    // The Done pass resumes: nothing is unseen, so it ends without a job, claim or extraction.
    release.notify_one();
    runtime.wait_learning(root).await.unwrap().unwrap();
    assert_eq!(
        (
            windows_listed(&runtime, &model).len(),
            table_count(&model, "learning_jobs"),
            table_count(&model, "learning_claims"),
        ),
        taken
    );
}

/// The progress revisions stored for `root`: one row once a pass took something, and it
/// moves only with an admission.
fn progress_revisions(model: &Model, root: RunId) -> Vec<i64> {
    let db = rusqlite::Connection::open(model._dir.path().join("review.db")).unwrap();
    let mut statement = db
        .prepare("SELECT revision FROM learning_progress WHERE source_root = ?1")
        .unwrap();
    statement
        .query_map([root.to_string()], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[tokio::test]
async fn an_idle_held_before_storage_is_superseded_by_a_close_and_only_the_close_is_admitted() {
    let (runtime, model, mut events) = harness(vec![Step::Stop, Step::Stop], vec![]);
    let (runtime, clock) = boundary_runtime(runtime, &model, true, 20);
    let mut results = runtime.subscribe_boundary_results();
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    *runtime.shared.boundary.hold.lock().unwrap() = Some((arrived.clone(), release.clone()));
    let root = start(&runtime, Role::Worker, true);
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    clock.wait_for_sleepers(1).await;
    clock.advance(IDLE_DEBOUNCE);
    arrived.notified().await;

    // The idle request is held before it touched storage. A close takes its place.
    let close = runtime
        .request_boundary_learning(close_request(root, "close-over-idle"))
        .unwrap();
    let BoundaryOutcome::Admitted { task_id } = settled(close).await else {
        panic!("the close must be admitted");
    };
    release.notify_one();

    let mut seen = Vec::new();
    while seen.len() < 2 {
        let result = results.recv().await.unwrap();
        assert_eq!(result.root, root);
        seen.push((result.trigger, result.outcome));
    }
    seen.sort_by_key(|(trigger, _)| matches!(trigger, BoundaryTrigger::Idle));
    assert!(matches!(
        &seen[0],
        (BoundaryTrigger::Close { .. }, BoundaryOutcome::Admitted { task_id: admitted })
            if *admitted == task_id
    ));
    assert!(matches!(
        &seen[1],
        (BoundaryTrigger::Idle, BoundaryOutcome::Cancelled(_))
    ));
    job_ended(&runtime, &task_id).await;
    assert_eq!(
        runtime.boundary_plans_for_test(),
        1,
        "the idle never planned"
    );
    assert_eq!(table_count(&model, "learning_jobs"), 1);
    assert_eq!(table_count(&model, "learning_claims"), 1);
    assert_eq!(progress_revisions(&model, root), [1]);
    runtime.stop(root, StopScope::SelfOnly).unwrap();
    runtime.wait(root).await.unwrap();
}

#[tokio::test]
async fn a_close_held_before_storage_takes_the_idle_deadline_and_only_the_close_is_admitted() {
    let (runtime, model, mut events) = harness(vec![Step::Stop, Step::Stop], vec![]);
    let (runtime, clock) = boundary_runtime(runtime, &model, true, 20);
    let mut results = runtime.subscribe_boundary_results();
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    *runtime.shared.boundary.hold.lock().unwrap() = Some((arrived.clone(), release.clone()));
    let root = start(&runtime, Role::Worker, true);
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    clock.wait_for_sleepers(1).await;
    let close = runtime
        .request_boundary_learning(close_request(root, "close-before-idle"))
        .unwrap();
    arrived.notified().await;

    // The real idle deadline passes while the close is held: the wait loop takes it in
    // (its timer is spent) and starts nothing beside the close.
    clock.advance(IDLE_DEBOUNCE);
    sleepers_settle(&clock, 0).await;
    release.notify_one();
    let BoundaryOutcome::Admitted { task_id } = settled(close).await else {
        panic!("the close must be admitted");
    };
    job_ended(&runtime, &task_id).await;

    let result = results.recv().await.unwrap();
    assert_eq!(result.root, root);
    assert!(matches!(result.trigger, BoundaryTrigger::Close { .. }));
    assert!(matches!(results.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(runtime.boundary_plans_for_test(), 1);
    assert_eq!(table_count(&model, "learning_jobs"), 1);
    assert_eq!(table_count(&model, "learning_claims"), 1);
    assert_eq!(progress_revisions(&model, root), [1]);
    runtime.stop(root, StopScope::SelfOnly).unwrap();
    runtime.wait(root).await.unwrap();
}

#[tokio::test]
async fn a_close_during_a_learning_pause_is_admitted_once_and_a_second_pass_waits_then_finds_nothing()
 {
    use storage::learning_jobs::LearningJobState;
    let (runtime, model, mut events) = harness(vec![Step::Stop, Step::Stop], vec![]);
    let (runtime, clock) = boundary_runtime(runtime, &model, true, 20);
    let mut results = runtime.subscribe_boundary_results();
    let root = start(&runtime, Role::Worker, true);
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    clock.wait_for_sleepers(1).await;

    // Paused: the close is admitted, but the job cannot start.
    let pause = runtime.pause_learning();
    let close = runtime
        .request_boundary_learning(close_request(root, "close-while-paused"))
        .unwrap();
    let BoundaryOutcome::Admitted { task_id } = settled(close).await else {
        panic!("the close must be admitted");
    };
    assert_eq!(
        runtime
            .learning_job_status(&task_id)
            .unwrap()
            .unwrap()
            .state,
        LearningJobState::Pending
    );

    // The idle period ends while that job is open: the pass waits for it and reads nothing.
    clock.advance(IDLE_DEBOUNCE);
    runtime.shared.boundary.busy.notified().await;
    assert_eq!(runtime.boundary_plans_for_test(), 1);
    assert_eq!(table_count(&model, "learning_claims"), 1);
    assert_eq!(progress_revisions(&model, root), [1]);

    // Resumed: the same job runs to its end, and the waiting pass then finds nothing new.
    assert!(runtime.resume_learning(pause));
    job_ended(&runtime, &task_id).await;
    assert_eq!(
        runtime
            .learning_job_status(&task_id)
            .unwrap()
            .unwrap()
            .state,
        LearningJobState::Finished
    );
    let first = results.recv().await.unwrap();
    assert!(matches!(first.trigger, BoundaryTrigger::Close { .. }));
    let second = results.recv().await.unwrap();
    assert_eq!(second.root, root);
    assert_eq!(second.trigger, BoundaryTrigger::Idle);
    assert_eq!(
        second.outcome,
        BoundaryOutcome::Skipped(BoundarySkip::NoChange)
    );
    assert_eq!(table_count(&model, "learning_jobs"), 1);
    assert_eq!(table_count(&model, "learning_claims"), 1);
    assert_eq!(windows_listed(&runtime, &model).len(), 1);
    assert_eq!(progress_revisions(&model, root), [1]);
    runtime.stop(root, StopScope::SelfOnly).unwrap();
    runtime.wait(root).await.unwrap();
}

// Given: an idle pass that has passed its last cancel check and waits just before the writer
// When: new input withdraws it, and only then does the writer take its turn
// Then: nothing is admitted, no claim or quota is spent and no progress is recorded
#[tokio::test]
async fn a_cancel_that_lands_before_the_writer_commits_admits_nothing_and_spends_no_quota() {
    let (runtime, model, mut events) = harness(vec![Step::Stop, Step::Stop], vec![]);
    let (runtime, clock) = boundary_runtime(runtime, &model, true, 20);
    let mut results = runtime.subscribe_boundary_results();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    *runtime.shared.boundary.admit_hold.lock().unwrap() = Some(barrier.clone());
    let root = start(&runtime, Role::Worker, true);
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    clock.wait_for_sleepers(1).await;
    clock.advance(IDLE_DEBOUNCE);
    let meet = barrier.clone();
    tokio::task::spawn_blocking(move || {
        meet.wait();
    })
    .await
    .unwrap();

    runtime.send_message(root, "One more thing".into()).unwrap();
    phase(&mut events, root, AgentRunPhase::Running).await;
    let part = barrier.clone();
    tokio::task::spawn_blocking(move || {
        part.wait();
    })
    .await
    .unwrap();

    assert_eq!(
        result(&mut results).await,
        BoundaryOutcome::Cancelled(BoundaryCancel::NewInput)
    );
    assert_eq!(table_count(&model, "learning_jobs"), 0);
    assert_eq!(table_count(&model, "learning_claims"), 0);
    assert_eq!(progress_revisions(&model, root), Vec::<i64>::new());
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    runtime.stop(root, StopScope::SelfOnly).unwrap();
    runtime.wait(root).await.unwrap();
}

// Given: an idle pass whose admission is inside the storage writer with every write made
// When: new input withdraws the pass at that very moment, and only then does the writer commit
// Then: the withdrawal waits for the commit, so the admission is whole (job, claim, progress)
//       and the pass is reported as admitted; it is never split between cancelled and stored
#[tokio::test]
async fn a_cancel_during_the_writers_commit_leaves_a_whole_admission_not_a_split_one() {
    let (runtime, model, mut events) = harness(vec![Step::Stop, Step::Stop], vec![]);
    let (runtime, clock) = boundary_runtime(runtime, &model, true, 20);
    let mut results = runtime.subscribe_boundary_results();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    *runtime.shared.boundary.commit_hold.lock().unwrap() = Some(barrier.clone());
    let root = start(&runtime, Role::Worker, true);
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    clock.wait_for_sleepers(1).await;
    clock.advance(IDLE_DEBOUNCE);
    let meet = barrier.clone();
    tokio::task::spawn_blocking(move || {
        meet.wait();
    })
    .await
    .unwrap();

    // The input ends the idle period; its withdrawal cannot finish until the writer has. The
    // send itself stores a message through the same writer, so it runs on its own thread.
    let sending = {
        let runtime = runtime.clone();
        tokio::task::spawn_blocking(move || {
            runtime.send_message(root, "One more thing".into()).unwrap();
        })
    };
    let part = barrier.clone();
    tokio::task::spawn_blocking(move || {
        part.wait();
    })
    .await
    .unwrap();
    sending.await.unwrap();

    let task = admitted(&mut results).await;
    assert_eq!(table_count(&model, "learning_jobs"), 1);
    assert_eq!(table_count(&model, "learning_claims"), 1);
    assert_eq!(progress_revisions(&model, root), [1]);
    job_ended(&runtime, &task).await;
    phase(&mut events, root, AgentRunPhase::Running).await;
    phase(&mut events, root, AgentRunPhase::Waiting).await;
    runtime.stop(root, StopScope::SelfOnly).unwrap();
    runtime.wait(root).await.unwrap();
}
