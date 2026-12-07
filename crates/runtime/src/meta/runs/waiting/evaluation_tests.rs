//! A run's targetless `wait` as seen with the evaluation groups it started.
//! Completion order is driven by the watch handles and polled futures; nothing waits on time.
use super::*;

async fn started() -> (AgentRuntime, LoopState, watch::Sender<RunInterrupt>) {
    let (cancel, receiver) = watch::channel(RunInterrupt::None);
    let (runtime, mut state) =
        crate::agent_loop::delegate_cleanup_tests::started_fixture(receiver).await;
    state.transition(AgentRunPhase::Running, None).unwrap();
    (runtime, state, cancel)
}

fn active_watch(runtime: &AgentRuntime, run: RunId, group: &str) -> crate::EvaluationGroupWatch {
    let mut watch = runtime.watch_evaluation_group(run, group).unwrap();
    watch.activate();
    watch
}

fn groups_of(result: &Value) -> Vec<String> {
    result["events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|event| event["kind"] == "evaluation_completed")
        .map(|event| event["group"].as_str().unwrap().to_owned())
        .collect()
}

fn text_of(dispatch: &DispatchResult) -> Value {
    serde_json::from_str(&dispatch.result.content).unwrap()
}

#[tokio::test]
async fn the_starter_blocks_while_its_group_runs_and_is_told_which_group_finished() {
    let (runtime, mut state, _cancel) = started().await;
    let starter = state.caller_run_id();
    let other =
        runtime.delegate_background(Role::Orchestrator, "other".into(), RunConfig::default());
    let watch = active_watch(&runtime, starter, "group-1");

    // Given: another run, and a starter before any group began, have no source.
    let other_result = events::poll(&runtime, other, &own_request(json!({})))
        .unwrap()
        .1;
    assert_eq!(other_result["status"], "no_wait_sources");

    // When: the starter waits while the group runs
    {
        let mut waiting = Box::pin(wait(&mut state, &runtime, json!({})));
        assert!(poll!(&mut waiting).is_pending());
        // Then: it stays blocked until the group is reported finished.
        watch.complete();
        let shown = waiting.await;
        let value = text_of(&shown);
        assert_eq!(value["status"], "ready");
        assert_eq!(groups_of(&value), ["group-1"]);
        assert!(value["note"].as_str().unwrap().contains("eval_report"));
        assert_eq!(shown.result.progress, Some(tools::Progress::Advanced));
        state.context.push_tool_result("shown", shown.result);
        shown.observations.presented(&mut state);
    }

    // Then: once shown, nothing is left to wait for, and the other run saw nothing.
    let after = wait(&mut state, &runtime, json!({})).await;
    assert_eq!(text_of(&after)["status"], "no_wait_sources");
    assert_eq!(after.result.progress, Some(tools::Progress::Stalled));
    cleanup(&runtime).await;
}

#[tokio::test]
async fn a_group_finished_before_the_wait_is_returned_and_a_dropped_result_returns_it_again() {
    let (runtime, mut state, _cancel) = started().await;
    let starter = state.caller_run_id();
    active_watch(&runtime, starter, "early").complete();

    let dropped = wait(&mut state, &runtime, json!({})).await;
    assert_eq!(groups_of(&text_of(&dropped)), ["early"]);
    assert_eq!(dropped.result.progress, Some(tools::Progress::Advanced));
    drop(dropped);

    // A result nobody saw is not an acknowledgement, and spends no progress.
    let again = wait(&mut state, &runtime, json!({})).await;
    assert_eq!(groups_of(&text_of(&again)), ["early"]);
    assert_eq!(again.result.progress, Some(tools::Progress::Advanced));
    state.context.push_tool_result("shown", again.result);
    again.observations.presented(&mut state);
    let last = wait(&mut state, &runtime, json!({})).await;
    assert_eq!(text_of(&last)["status"], "no_wait_sources");
    cleanup(&runtime).await;
}

#[tokio::test]
async fn one_finished_group_returns_and_the_other_stays_a_source() {
    let (runtime, mut state, _cancel) = started().await;
    let starter = state.caller_run_id();
    let first = active_watch(&runtime, starter, "first");
    let second = active_watch(&runtime, starter, "second");
    first.complete();

    let shown = wait(&mut state, &runtime, json!({})).await;
    assert_eq!(groups_of(&text_of(&shown)), ["first"]);
    state.context.push_tool_result("first", shown.result);
    shown.observations.presented(&mut state);

    let mut waiting = Box::pin(wait(&mut state, &runtime, json!({})));
    assert!(
        poll!(&mut waiting).is_pending(),
        "the second group still runs"
    );
    second.complete();
    let shown = waiting.await;
    assert_eq!(groups_of(&text_of(&shown)), ["second"]);
    assert_eq!(
        shown.result.progress,
        Some(tools::Progress::Advanced),
        "a different group is new progress"
    );
    cleanup(&runtime).await;
}

#[tokio::test]
async fn a_watch_dropped_without_finishing_releases_the_wait_without_inventing_a_completion() {
    let (runtime, mut state, _cancel) = started().await;
    let starter = state.caller_run_id();
    let watch = active_watch(&runtime, starter, "abandoned");

    let mut waiting = Box::pin(wait(&mut state, &runtime, json!({})));
    assert!(poll!(&mut waiting).is_pending());
    drop(watch);

    let value = text_of(&waiting.await);
    assert_eq!(value["status"], "no_wait_sources");
    assert!(groups_of(&value).is_empty());
    assert!(runtime.shared.evaluation_waits.is_empty());
    cleanup(&runtime).await;
}

#[tokio::test]
async fn a_group_that_never_started_a_process_is_no_source() {
    let (runtime, mut state, _cancel) = started().await;
    let starter = state.caller_run_id();
    // Prepared and then dropped: the launch failed before any process started.
    drop(
        runtime
            .watch_evaluation_group(starter, "never-started")
            .unwrap(),
    );
    let result = wait(&mut state, &runtime, json!({})).await;
    assert_eq!(text_of(&result)["status"], "no_wait_sources");
    cleanup(&runtime).await;
}

#[tokio::test]
async fn evaluation_progress_is_spent_only_once_it_is_presented() {
    let (runtime, mut state, _cancel) = started().await;
    let starter = state.caller_run_id();
    active_watch(&runtime, starter, "once").complete();

    let request = own_request(json!({}));
    let mut observations = Observations::default();
    let (_, result) = events::poll(&runtime, starter, &request).unwrap();
    assert!(events::observe_events(&state, &result, &mut observations));
    // Not presented yet: the same identity is still new.
    assert!(events::observe_events(
        &state,
        &result,
        &mut Observations::default()
    ));
    observations.presented(&mut state);
    assert!(
        !events::observe_events(&state, &result, &mut Observations::default()),
        "a presented identity is not progress again"
    );
    cleanup(&runtime).await;
}

#[tokio::test]
async fn explicit_targets_are_neither_held_nor_woken_by_a_group() {
    let (runtime, state, _cancel) = started().await;
    let starter = state.caller_run_id();
    let child = runtime
        .delegate_background_as_child(starter, Role::Worker, "blocked", RunConfig::default())
        .unwrap();
    let running = active_watch(&runtime, starter, "running");
    let request = own_request(json!({"run_id": child.to_string()}));
    assert!(!events::poll(&runtime, starter, &request).unwrap().0);

    running.complete();
    let (ready, result) = events::poll(&runtime, starter, &request).unwrap();
    assert!(!ready, "a finished group does not satisfy an explicit wait");
    assert!(groups_of(&result).is_empty());
    cleanup(&runtime).await;
}

#[tokio::test]
async fn host_input_keeps_the_finished_group_and_its_note() {
    let (runtime, state, _cancel) = started().await;
    let starter = state.caller_run_id();
    active_watch(&runtime, starter, "with-input").complete();
    let result = user_input_response(&runtime, starter, &own_request(json!({}))).unwrap();
    assert_eq!(result["user_input_ready"], true);
    assert_eq!(groups_of(&result.value), ["with-input"]);
    assert!(result["note"].as_str().unwrap().contains("eval_report"));

    // An unrelated input still arrives without a note.
    let other =
        runtime.delegate_background(Role::Orchestrator, "other".into(), RunConfig::default());
    let plain = user_input_response(&runtime, other, &own_request(json!({}))).unwrap();
    assert!(plain.value.get("note").is_none());
    cleanup(&runtime).await;
}

fn unpresented(runtime: &AgentRuntime, run: RunId) -> Vec<String> {
    runtime.shared.evaluation_waits.sources(run).unpresented
}

#[tokio::test]
async fn a_non_interactive_starter_learns_of_its_group_while_its_parent_reads_the_notice() {
    let (runtime, _) = fixture(None);
    let parent = runtime.delegate_background(
        Role::Orchestrator,
        "parent".into(),
        RunConfig {
            interactive: true,
            ..RunConfig::default()
        },
    );
    let starter = runtime
        .delegate_background_as_child(parent, Role::Evaluator, "first", RunConfig::default())
        .unwrap();
    let watch = active_watch(&runtime, starter, "g");

    let delivered = runtime.deliver_evaluation_notice(watch, "Evaluation group g finished");

    assert_eq!(
        delivered,
        Ok(parent),
        "the notice goes to the run that reads it"
    );
    assert_eq!(unpresented(&runtime, starter), ["g"]);
    assert!(unpresented(&runtime, parent).is_empty());
    cleanup(&runtime).await;
}

#[tokio::test]
async fn an_interactive_starter_receives_the_notice_and_the_group_is_finished_by_then() {
    let (runtime, _) = fixture(None);
    let starter = runtime.delegate_background(
        Role::Evaluator,
        "first".into(),
        RunConfig {
            interactive: true,
            ..RunConfig::default()
        },
    );
    let watch = active_watch(&runtime, starter, "g");

    let delivered = runtime.deliver_evaluation_notice(watch, "Evaluation group g finished");

    assert_eq!(delivered, Ok(starter));
    assert_eq!(unpresented(&runtime, starter), ["g"]);
    cleanup(&runtime).await;
}

#[tokio::test]
async fn a_notice_nobody_can_read_still_finishes_the_group_for_the_starter() {
    let (runtime, _) = fixture(None);
    let starter =
        runtime.delegate_background(Role::Evaluator, "first".into(), RunConfig::default());
    let watch = active_watch(&runtime, starter, "g");

    let delivered = runtime.deliver_evaluation_notice(watch, "Evaluation group g finished");

    assert!(matches!(delivered, Err(RuntimeError::RunTerminated { .. })));
    assert_eq!(unpresented(&runtime, starter), ["g"]);
    cleanup(&runtime).await;
}
