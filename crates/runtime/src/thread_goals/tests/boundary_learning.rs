//! Learning at a conversation boundary: the idle debounce on an injected clock, the diff
//! between passes, what is skipped before any message is read, and how it meets a goal.
use super::*;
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
