//! A run's targetless `wait` also waits on the evaluation groups it started, and the Evaluator's
//! `eval_start` and `eval_report` descriptions tell it to wait for the group instead of polling.
//! A conversation that already ran a read-only tool under the previous descriptions resumes on a
//! build whose catalog differs only in those three texts, and whose instruction catalog differs
//! too: one tools-only, one-request cache boundary on the Evaluator path, not a history
//! replacement. Starting, waiting for and finishing an evaluation is no boundary of its own; the
//! runtime's own tests cover that. The real Evaluator tools supply the new descriptions; only
//! catalog selection of the predecessor is emulated, as for the other catalog changes in this suite.
use super::*;
use eval::evaluator::{EvaluatorContext, EvaluatorHost};
use providers::ToolSpec;

pub(super) const WAIT: &str = "wait";
const START: &str = "eval_start";
const REPORT: &str = "eval_report";

/// `wait` as the build before evaluation groups became a source described it, written out
/// rather than derived from the successor.
const PREDECESSOR_WAIT: &str = "Wait without a deadline. Explicit targets are direct parent/children only; terminal targets return immediately. Give run_id, run_ids, both or neither; when both are given the targets are their union (deduplicated, at most 8). Waiting alone isn't completion; status=turn_completed means an interactive turn finished. With no targets (mode any/all is ignored), discovers children, reviews/admissions, own questions, lanes and own shells; a live parent alone is not a source. any/all applies only to run completion; messages/replies, questions/answers, host input, lanes, parent termination and shell teardown interrupt either. Returns structured event runs and bounded correlated messages for both run_id and run_ids. Completed child snapshots include bounded output (4096 UTF-8 bytes) or reason. When present, output_ref and output_bytes identify the original output; use run_output to read it. Presentation ACKs returned child snapshots/messages only. Parent questions/idle/output excluded. Lane bodies/answers/input follow tools. Running shells stay sources; completion cites original call ID, no duplicate ToolResult. Non-error no_wait_sources explains absence: report status, don't poll.";
const PREDECESSOR_START: &str = "Start an evaluation of a candidate overlay on a pinned sample, optionally with other samples as regression checks. It needs no user approval: it starts at once, and its result carries user_cost_summary (the cost estimate, the budget's conversion to money, what is billed outside it and the stop conditions), which you tell the user in the conversation. Each sample replays in the background, and a notice arrives when all have ended. Defaults: repeat eval.repeat_target for the sample, eval.repeat_regression for regression samples.";
const PREDECESSOR_REPORT: &str = "Without arguments, list recent evaluations with their state and progress, and the groups eval_start launched. With group, show each of that group's evaluations with its state, progress or one-line result, and a per-thread table. With dir, summarize that evaluation's report: per-aspect results with the judge's reasons, run statuses and metrics, costs, warnings and the process analysis. Only directories under the evaluation directory can be read.";

/// `wait` as this change defines it, written down in `successor-evaluation-wait-tools.json` and
/// not read back from the build under test: the boundary test pins the current catalog to it, and
/// the tests of older predecessors take it as the expectation for `wait`, so a later edit to its
/// words or schema fails them instead of being copied into the expectation.
pub(super) fn fixed_successor() -> Vec<ToolSpec> {
    serde_json::from_str(include_str!("successor-evaluation-wait-tools.json")).unwrap()
}

/// For the tests of older predecessors: `wait` in `expected` becomes the fixed definition,
/// marked as the independent Codex oracle says the current build marks it.
pub(super) fn take_rewritten(expected: &mut [ToolSpec]) {
    let fixed = fixed_successor();
    for tool in expected.iter_mut().filter(|t| t.name == WAIT) {
        *tool = super::nullable_oracle::expected(fixed[0].clone());
    }
}

/// (description, parameters) of `name` by the fixed definition, after the Codex projection.
pub(super) fn fixed_words(name: &str) -> Option<(String, Value)> {
    fixed_successor()
        .into_iter()
        .find(|tool| tool.name == name)
        .map(|tool| {
            let parameters = super::nullable_oracle::project(&tool.input_schema);
            (tool.description, parameters)
        })
}

/// The same for the tools as sent on `wire`.
pub(super) fn take_rewritten_wire(wire: Wire, expected: &mut Value) {
    let name = |tool: &Value| {
        tool["name"]
            .as_str()
            .or_else(|| tool["function"]["name"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let fixed = super::nullable_oracle::expected_all(&fixed_successor());
    let in_wire = wait_schema::wire_tools(wire, &fixed);
    for tool in expected.as_array_mut().unwrap() {
        if name(tool) == WAIT {
            *tool = in_wire.as_array().unwrap()[0].clone();
        }
    }
}

/// The catalog of the build before this change: the successor's with the three descriptions of
/// that build, nothing else.
pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let mut old = successor.to_vec();
    for (name, text) in [
        (WAIT, PREDECESSOR_WAIT),
        (START, PREDECESSOR_START),
        (REPORT, PREDECESSOR_REPORT),
    ] {
        // Only the Evaluator offers the evaluation tools.
        if let Some(tool) = old.iter_mut().find(|tool| tool.name == name) {
            tool.description = text.into();
            tool.description_overridden = false;
        }
    }
    old
}

/// `wait` (and, on the Evaluator's catalog, `eval_start` and `eval_report`) are the only tools whose
/// words changed, and `wait` changed to exactly the fixed definition; nothing but the tool
/// definitions differs across the boundary.
pub(super) fn assert_transition(
    wire: Wire,
    requests: &[Value],
    boundary: usize,
    old: &[ToolSpec],
    new: &[ToolSpec],
) {
    let previous = &requests[boundary - 1];
    let current = &requests[boundary];
    assert_eq!(previous["tools"], wait_schema::wire_tools(wire, old));
    assert_eq!(current["tools"], wait_schema::wire_tools(wire, new));
    let mut expected = super::nullable_oracle::predecessor(old_tools(new));
    assert_eq!(old, expected);
    let mut changed = Vec::new();
    for (old, new) in expected.iter_mut().zip(new) {
        if old.description != new.description {
            changed.push(old.name.clone());
            old.description.clone_from(&new.description);
        }
    }
    // The Evaluator's catalog also carries the two tools that talk about waiting for a group.
    let mut expected_changed: Vec<&str> = [WAIT, START, REPORT]
        .into_iter()
        .filter(|name| new.iter().any(|tool| tool.name == *name))
        .collect();
    expected_changed.sort_unstable();
    changed.sort_unstable();
    assert_eq!(changed, expected_changed);
    // Only the expectation carries the mark the current build gives these tools.
    assert_eq!(super::nullable_oracle::expected_all(&expected), new);
    let wait = new.iter().find(|tool| tool.name == WAIT).unwrap();
    assert_eq!(
        *wait,
        super::nullable_oracle::expected(fixed_successor()[0].clone()),
        "the current `wait` is the definition written down for this change"
    );
    let history = if matches!(wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    };
    let stable = |request: &Value| {
        let mut request = request.as_object().unwrap().clone();
        request.remove(history);
        request.remove("tools");
        request
    };
    let prefix = previous[history].as_array().unwrap();
    assert_eq!(
        &current[history].as_array().unwrap()[..prefix.len()],
        prefix
    );
    assert_eq!(stable(current), stable(previous));
    for sample in [&requests[..boundary], &requests[boundary..]] {
        for pair in sample.windows(2) {
            assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
            assert_eq!(pair[0]["tools"], pair[1]["tools"]);
        }
    }
}

#[tokio::test]
async fn planned_unchanged_wait_description_catalog_is_not_a_boundary() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        recover_case(
            false,
            true,
            true,
            false,
            wire,
            SchemaCase::EvaluationWaitUnchanged,
        )
        .await;
    }
}

#[tokio::test]
async fn non_handoff_wait_description_change_preserves_history_and_reuses_prefix() {
    wait_liveness::non_handoff_catalog(wait_liveness::Predecessor::EvaluationWait, false).await;
}

#[tokio::test]
async fn planned_unchanged_evaluator_description_catalog_is_not_a_boundary() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        recover_case(
            false,
            true,
            true,
            false,
            wire,
            SchemaCase::EvaluationWaitEvaluatorUnchanged,
        )
        .await;
    }
}

/// The cache affinity key in the run's saved provider input. A conversation's key is derived from
/// its thread, not from the run ID.
pub(super) fn affinity_key(runtime: &AgentRuntime, run: RunId) -> String {
    let intent = runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .unwrap();
    let key = intent.provider_input.unwrap().affinity_key;
    assert!(!key.is_empty());
    key
}

/// Request `boundary` is the one expected tools-only boundary of a non-handoff restart; every
/// other request after the first is diagnosed stable, and none has unexpected input.
pub(super) fn assert_restart_tools_diagnoses(events: &[Event], count: usize, boundary: usize) {
    support::assert_no_unexpected_input(events);
    let diagnoses = support::agent_diagnoses(events);
    assert_eq!(diagnoses.len(), count, "every Agent request is diagnosed");
    for (index, diagnosis) in diagnoses.iter().enumerate().skip(1) {
        let diagnosis = diagnosis.as_ref().expect("diagnosed");
        if index == boundary {
            assert_eq!(diagnosis.outcome, event_bus::CacheInputOutcome::Expected);
            assert_eq!(
                diagnosis.boundaries,
                [event_bus::CacheBoundary::RestartTools]
            );
            assert_eq!(diagnosis.changed, [event_bus::CacheInputComponent::Tools]);
        } else {
            assert_eq!(
                diagnosis.outcome,
                event_bus::CacheInputOutcome::Stable,
                "request {index}: {diagnosis:?}"
            );
        }
    }
}

/// The Evaluator's tools, as the production composition builds them.
pub(super) fn evaluator_tools(
    h: &Harness,
    storage: &storage::Storage,
    config: &storage::StorageConfig,
) -> Vec<Arc<dyn Tool>> {
    let user = h._directory.path().join("evaluator-user");
    std::fs::create_dir_all(&user).unwrap();
    eval::evaluator::tools(EvaluatorContext {
        database: config.db_path.clone(),
        storage: storage.handle(),
        user_config_dir: user,
        catalog_dir: None,
        bus: Arc::new(EventBus::new(16)),
        host: Arc::new(NoHost),
        cli: None,
    })
}

struct NoHost;
impl EvaluatorHost for NoHost {
    fn deliver_notice(&self, _: &str, _: &str) -> Result<String, String> {
        Err("no run receives notices in this test".into())
    }
    fn reload_config(&self) -> Result<(), String> {
        Ok(())
    }
}

/// The wire definition of `name` among the request's tools, on any wire.
fn definition<'a>(request: &'a Value, name: &str) -> &'a Value {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == name || tool["function"]["name"] == name)
        .unwrap_or_else(|| panic!("{name} is not in the request's tools"))
}

fn description(definition: &Value) -> &str {
    definition["description"]
        .as_str()
        .or_else(|| definition["function"]["description"].as_str())
        .unwrap()
}

/// The Evaluator path: a conversation that ran a read-only tool under the previous
/// descriptions of `wait`, `eval_start` and `eval_report` resumes on this build, whose
/// instructions differ too. The catalog change is one tools-only, one-request boundary; sent
/// history, its ToolResult, the instructions of the build that sent them, settings and cache
/// affinity are untouched, and the next turn reuses the new prefix.
#[tokio::test]
async fn evaluator_wait_descriptions_are_one_tools_only_boundary_and_reuse_the_new_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        non_handoff(wire).await;
    }
}

async fn non_handoff(wire: Wire) {
    let h = harness_with_wire(
        wire,
        vec![
            wait_liveness::legacy_call(),
            read_response(0),
            text_response("saved"),
            text_response("resumed"),
            text_response("reuse"),
        ],
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let mut current = settings(&h);
    let route = current.routing.routes["orchestrator"].clone();
    current.routing.routes.insert("evaluator".into(), route);
    current.agents.roles.evaluator.generation.temperature = Some(0.25);
    current.agents.roles.evaluator.generation.max_tokens = Some(321);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("evaluator-wait.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let user = h._directory.path().join("evaluator-user");
    std::fs::create_dir_all(&user).unwrap();
    let tools = eval::evaluator::tools(EvaluatorContext {
        database: config.db_path.clone(),
        storage: storage.handle(),
        user_config_dir: user,
        catalog_dir: None,
        bus: Arc::new(EventBus::new(16)),
        host: Arc::new(NoHost),
        cli: None,
    });
    let predecessor = Arc::new(wait_schema::PredecessorCatalog {
        evaluation_wait: true,
        ..Default::default()
    });
    let (old, _, mut old_receiver) = process_with_tools_and_catalog(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        tools.clone(),
        Some(predecessor.clone()),
    );
    let run = old
        .delegate_chat(
            "evaluator-wait",
            Role::Evaluator,
            "Why did the reviewer miss it?".into(),
            RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    let mut events = through_phase(&mut old_receiver, run, AgentRunPhase::Waiting).await;
    let affinity = affinity_key(&old, run);
    old.stop(run, runtime::StopScope::SelfOnly).unwrap();
    events.extend(through_phase(&mut old_receiver, run, AgentRunPhase::Stopped).await);
    old.wait(run).await.unwrap();
    super::super::plan_cache::age_record(&config, run);

    let (new, _, mut receiver) = process_with_prompts(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        tools.clone(),
        None,
        successor_prompts(),
    );
    new.resume_chat(
        run,
        RunConfig {
            conversation: true,
            interactive: true,
            keep_alive: true,
            ..Default::default()
        },
    )
    .unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Continue after the catalog update".into())
        .unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Continue to verify prefix reuse".into())
        .unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    assert_eq!(affinity_key(&new, run), affinity);
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();

    let requests = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == wire.path())
        .map(|request| super::flat_tools_body(request.body))
        .collect::<Vec<_>>();
    // legacy call asked, read asked, before, boundary, reuse
    assert_eq!(requests.len(), 5);
    let (sent, before, after, reuse) = (&requests[1], &requests[2], &requests[3], &requests[4]);
    let history = if matches!(wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    };

    // The previous build's requests carried the old `wait` call and the read-only result; both
    // are in the sent prefix.
    assert!(
        before.to_string().contains("result-0: 日本語とASCII"),
        "the first request after the tool call carries its result"
    );
    assert!(before[history].to_string().contains("old-wait"));
    assert_ne!(sent[history], before[history]);

    // The whole catalog on the wire, before and after, is the expected one.
    let successor = predecessor.successor_tools.lock().unwrap().clone();
    let old_wire_catalog = super::nullable_oracle::predecessor(old_tools(&successor));
    assert_transition(wire, &requests, 3, &old_wire_catalog, &successor);
    assert!(before[history].as_array().unwrap().len() < after[history].as_array().unwrap().len());
    for name in [START, REPORT] {
        assert!(successor.iter().any(|tool| tool.name == name), "{name}");
    }

    // Exactly the three descriptions differ, each side carrying its build's text: the previous
    // one written out above, the new one what the production tools declare, and `wait` the
    // definition written down for this change.
    let production = |name: &str| {
        tools
            .iter()
            .find(|tool| tool.name() == name)
            .map(|tool| tool.description().to_owned())
    };
    let wait_text = |request: &Value| description(definition(request, WAIT)).to_owned();
    for (name, old_text) in [(START, PREDECESSOR_START), (REPORT, PREDECESSOR_REPORT)] {
        assert_eq!(description(definition(before, name)), old_text);
        assert_eq!(
            description(definition(after, name)),
            production(name).unwrap()
        );
        assert_ne!(old_text, production(name).unwrap());
    }
    assert_eq!(wait_text(before), PREDECESSOR_WAIT);
    assert_eq!(wait_text(after), fixed_successor()[0].description);
    assert_ne!(wait_text(before), wait_text(after));
    // The instructions of the build that sent the history stay although the successor's catalog
    // says otherwise.
    for request in &requests {
        let wire_text = request.to_string();
        assert!(wire_text.contains(CONTRACT_BASELINE), "{wire_text}");
        assert!(
            !wire_text.contains(SUCCESSOR_BASELINE),
            "a resumed run regenerated its instructions"
        );
    }

    // The wire key is that affinity on every request. Chat Completions sends none, so the saved
    // key above is its only evidence.
    let wire_key = (!matches!(wire, Wire::ChatCompletions)).then_some(affinity.as_str());
    for request in &requests {
        assert_eq!(request["prompt_cache_key"].as_str(), wire_key);
    }
    let stable = |request: &Value| {
        let mut object = request.as_object().unwrap().clone();
        object.remove("tools");
        object.remove(history);
        object
    };
    assert_eq!(stable(before), stable(after));

    // The next turn reuses the new prefix.
    assert_eq!(reuse["tools"], after["tools"]);
    assert_append_only(wire.protocol(), after, reuse).unwrap();
    for pair in requests[..3].windows(2) {
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
    }

    // The input-derived cache agrees: only the boundary request is cold, and the next one
    // reads the whole previous request.
    let usage = completed_requests(&events, run);
    assert_eq!(usage.len(), requests.len());
    for at in 1..3 {
        assert_eq!(
            usage[at].1,
            usage[at - 1].0,
            "the old build reuses its prefix"
        );
    }
    assert!(
        usage[3].1 < usage[2].0,
        "the changed catalog is a one-request cold boundary"
    );
    assert_eq!(usage[4].1, usage[3].0);
    assert_restart_tools_diagnoses(&events, requests.len(), 3);
    assert_eq!(h.mock.remaining_scripts(), 0);
}

/// `parameters` without the `uniqueItems` keyword, which Responses Lite does not send.
pub(super) fn without_unique_items(mut parameters: Value) -> Value {
    match &mut parameters {
        Value::Object(map) => {
            map.remove("uniqueItems");
            map.values_mut()
                .for_each(|value| *value = without_unique_items(value.take()));
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|value| *value = without_unique_items(value.take())),
        _ => {}
    }
    parameters
}

/// For a catalog digest taken before this change: `wait` in `tools` (as sent on `wire`) is put
/// back to the description of the build before, so the digest of the result is the old one
/// exactly when nothing else changed.
pub(super) fn put_back_wire(wire: Wire, tools: &mut Value) {
    let mut old = fixed_successor();
    old[0].description = PREDECESSOR_WAIT.into();
    let in_wire = wait_schema::wire_tools(wire, &super::nullable_oracle::expected_all(&old));
    for tool in tools.as_array_mut().unwrap() {
        let name = tool["name"]
            .as_str()
            .or_else(|| tool["function"]["name"].as_str());
        if name == Some(WAIT) {
            *tool = in_wire.as_array().unwrap()[0].clone();
        }
    }
}

/// Stands in for `eval_start`: a tool the Evaluator calls to start a group, which registers a
/// real group for the calling run through the runtime and returns an ordinary ToolResult. It is
/// registered under the name `read`, the read-only tool this suite's scripts already use.
struct StartsGroup {
    runtime: std::sync::OnceLock<runtime::WeakAgentRuntime>,
    watch: std::sync::Mutex<Option<runtime::EvaluationGroupWatch>>,
}

#[async_trait::async_trait]
impl Tool for StartsGroup {
    fn name(&self) -> &'static str {
        "read"
    }
    fn schema(&self) -> Value {
        BulkRead.schema()
    }
    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }
    async fn execute(&self, _: Value) -> Result<ToolResult, ToolError> {
        unreachable!("the run id comes with the execution context")
    }
    async fn execute_with_context(
        &self,
        ctx: &tools::ToolExecutionContext,
        _: Value,
    ) -> Result<ToolResult, ToolError> {
        let runtime = self.runtime.get().unwrap().upgrade().unwrap();
        let mut watch = runtime
            .watch_evaluation_group(ctx.run_id.parse().unwrap(), "group-1")
            .unwrap();
        watch.activate();
        *self.watch.lock().unwrap() = Some(watch);
        Ok(ToolResult::success("started group-1"))
    }
}

/// Starting a group, waiting for it and its completion arriving as a ToolResult is an ordinary
/// turn sequence: the tools, the sent prefix, the instructions and the cache affinity do not move,
/// and every request reads the whole previous one from the cache.
#[tokio::test]
async fn starting_waiting_for_and_finishing_an_evaluation_is_no_cache_boundary() {
    for wire in [Wire::Responses, Wire::Codex] {
        let h = harness_with_wire(
            wire,
            vec![
                read_response(0),
                call("wait-1", WAIT, json!({})),
                text_response("summarised"),
            ],
            1_000_000,
            Arc::new(BulkRead),
            Vec::new(),
            None,
            0.9,
            |_| {},
        );
        let mut current = settings(&h);
        let route = current.routing.routes["orchestrator"].clone();
        current.routing.routes.insert("evaluator".into(), route);
        let config = storage::StorageConfig {
            db_path: h._directory.path().join("evaluation-flow.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let starts = Arc::new(StartsGroup {
            runtime: Default::default(),
            watch: Default::default(),
        });
        let (runtime, _, mut receiver) = process_with_prompts(
            &h,
            &current,
            &storage,
            &config,
            starts.clone(),
            evaluator_tools(&h, &storage, &config),
            None,
            successor_prompts(),
        );
        assert!(starts.runtime.set(runtime.downgrade()).is_ok());
        let run = runtime
            .delegate_chat(
                "evaluation-flow",
                Role::Evaluator,
                "Evaluate the candidate".into(),
                RunConfig {
                    conversation: true,
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap();

        // The first Waiting is the Evaluator blocked in `wait` on its running group; finishing the
        // group is what ends it, and the second Waiting is the idle turn after the summary.
        let mut events = through_phase(&mut receiver, run, AgentRunPhase::Waiting).await;
        let watch = starts
            .watch
            .lock()
            .unwrap()
            .take()
            .expect("the group was started");
        watch.complete();
        events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
        runtime.cancel(run).unwrap();
        runtime.wait(run).await.unwrap();

        let requests = h
            .mock
            .recorded_requests()
            .into_iter()
            .filter(|request| request.path == wire.path())
            .map(|request| super::flat_tools_body(request.body))
            .collect::<Vec<_>>();
        assert_eq!(requests.len(), 3);
        assert!(
            requests[2].to_string().contains("evaluation_completed")
                && requests[2].to_string().contains("group-1"),
            "the completion reached the model as the wait's ToolResult"
        );
        let stable = |request: &Value| {
            let mut object = request.as_object().unwrap().clone();
            object.remove("input");
            object
        };
        for pair in requests.windows(2) {
            assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
            assert_eq!(
                stable(&pair[0]),
                stable(&pair[1]),
                "tools, settings, affinity"
            );
        }
        let usage = completed_requests(&events, run);
        assert_eq!(usage.len(), requests.len());
        for pair in usage.windows(2) {
            assert!(pair[1].1 >= pair[0].0, "{usage:?}");
        }
        for diagnosis in support::agent_diagnoses(&events).iter().skip(1) {
            assert_eq!(
                diagnosis.as_ref().expect("diagnosed").outcome,
                event_bus::CacheInputOutcome::Stable
            );
        }
        assert_eq!(h.mock.remaining_scripts(), 0);
    }
}
