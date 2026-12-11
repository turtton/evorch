//! A Planner with a dedicated scratch (#1550) keeps its tool catalog, instructions and cache
//! prefix: across ordinary turns after a prototype, across a normal restore and across
//! verified planned handoffs. The saved mark alone decides, so the Planners a build before
//! the mark saved are the real captures in `predecessor-planner-scratch`.
use super::*;
use event_bus::{LifecycleEvent, ToolEvent};
use std::path::{Path, PathBuf};
use tools::tools::run_js::description as run_js_description;

const RESTART: &str = "routed-wire";
const WIRES: [Wire; 3] = [Wire::ChatCompletions, Wire::Responses, Wire::Codex];

fn enable_run_js(runtime: &AgentRuntime) {
    runtime.set_run_js_settings(config::RunJsConfig {
        enabled: true,
        scopes: vec!["planner".into()],
        ..config::RunJsConfig::default()
    });
}

struct DirectFactory;

impl runtime::SandboxFactory for DirectFactory {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        _: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

/// Builds every sandbox but the confined one of a Planner with a dedicated scratch.
struct FailsForPlanners;

impl runtime::SandboxFactory for FailsForPlanners {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        mounts: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        if mounts.scratch_only_writes {
            return Err(sandbox::SandboxError::BwrapUnavailable {
                detail: "no sandbox for a confined run in this test".into(),
            });
        }
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

/// The root the previous build's Planner was captured under: its System names the workspace, and
/// the cache diagnosis of a restored run compares with what that run saved.
const CAPTURE_ROOT: &str = "/tmp/evorch-planner-scratch-capture";

fn captured_root() -> Sandboxed {
    let root = PathBuf::from(CAPTURE_ROOT);
    std::fs::create_dir_all(&root).unwrap();
    Sandboxed {
        root,
        factory: Arc::new(DirectFactory),
    }
}

fn sandboxed(h: &Harness) -> Sandboxed {
    sandboxed_with(h, Arc::new(DirectFactory))
}

fn sandboxed_with(h: &Harness, factory: Arc<dyn runtime::SandboxFactory>) -> Sandboxed {
    let root = h._directory.path().join("planner-project");
    std::fs::create_dir_all(&root).unwrap();
    Sandboxed { root, factory }
}

fn tool_value<'a>(tool: &'a Value, key: &str) -> Option<&'a Value> {
    tool.get(key).or_else(|| tool["function"].get(key))
}

fn tool_names(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| {
            tool_value(tool, "name")
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

fn tool_description(request: &Value, name: &str) -> String {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool_value(tool, "name").and_then(Value::as_str) == Some(name))
        .and_then(|tool| tool_value(tool, "description"))
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{name} is not in the request's tools"))
        .to_owned()
}

/// The text of the ToolResult of `call_id` in `request`, whatever the wire.
fn result_text(request: &Value, call_id: &str) -> String {
    let history = request
        .get("messages")
        .or_else(|| request.get("input"))
        .and_then(Value::as_array)
        .unwrap();
    history
        .iter()
        .find_map(|item| {
            if item["role"] == "tool" && item["tool_call_id"] == call_id {
                return item["content"].as_str().map(str::to_owned);
            }
            if item["type"] == "function_call_output" && item["call_id"] == call_id {
                return item["output"].as_str().map(str::to_owned);
            }
            None
        })
        .unwrap_or_else(|| panic!("no result for {call_id}"))
}

fn history_key(wire: Wire) -> &'static str {
    if matches!(wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    }
}

/// What a request carries besides its history and tools: System, settings and affinity.
fn stable(wire: Wire, request: &Value) -> serde_json::Map<String, Value> {
    let mut object = request.as_object().unwrap().clone();
    object.remove(history_key(wire));
    object.remove("tools");
    object
}

fn bodies(h: &Harness) -> Vec<Value> {
    h.mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == h.wire.path())
        .map(|request| super::flat_tools_body(request.body))
        .collect()
}

/// A Planner's requests: they carry `shell` or `read` but never `delegate`.
fn planner_requests(requests: &[Value]) -> Vec<Value> {
    requests
        .iter()
        .filter(|request| {
            let names = tool_names(request);
            !names.iter().any(|name| name == "delegate")
        })
        .cloned()
        .collect()
}

fn run_id_of(path: &Path, role: &str) -> RunId {
    rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap()
        .query_row(
            "SELECT run_id FROM run_contexts WHERE role = ?1",
            [role],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
        .parse()
        .unwrap()
}

fn planner_diagnoses(events: &[Event], run: RunId) -> Vec<Option<event_bus::CacheInputDiagnosis>> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(event_bus::ProviderEvent::RequestStarted {
                purpose: Some(event_bus::RequestPurpose::Agent),
                cache_input,
                run_id: Some(id),
                ..
            }) if id == &run.to_string() => Some(cache_input.clone()),
            _ => None,
        })
        .collect()
}

fn started_tools(events: &[Event], run: RunId) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Tool(ToolEvent::ToolStarted {
                tool_name,
                run_id: Some(id),
                ..
            }) if id == &run.to_string() => Some(tool_name.clone()),
            _ => None,
        })
        .collect()
}

fn direct_calls(dir: &Path) -> Vec<ScriptedResponse> {
    vec![
        call(
            "direct-shell",
            "shell",
            json!({"command": format!("touch {}", dir.join("shell-marker").display())}),
        ),
        call(
            "direct-write",
            "write",
            json!({"path": dir.join("write-marker"), "content": "x"}),
        ),
        call(
            "direct-edit",
            "edit",
            json!({"path": dir.join("edit-marker"), "old_string": "a", "new_string": "b"}),
        ),
    ]
}

/// The tools a run asked for directly were never run: nothing started, nothing written.
fn assert_direct_calls_refused(events: &[Event], planner: RunId, dir: &Path, label: &str) {
    let started = started_tools(events, planner);
    for tool in ["shell", "write", "edit"] {
        assert!(!started.iter().any(|name| name == tool), "{label}: {tool}");
    }
    for marker in ["shell-marker", "write-marker", "edit-marker"] {
        assert!(!dir.join(marker).exists(), "{label}: {marker}");
    }
}

/// `next` carries the whole history of `previous` first, whatever happened to the tools.
fn assert_history_extends(wire: Wire, previous: &Value, next: &Value, label: &str) {
    let key = history_key(wire);
    let (old, new) = (
        previous[key].as_array().unwrap(),
        next[key].as_array().unwrap(),
    );
    assert!(new.len() > old.len(), "{label}: history grew");
    assert_eq!(&new[..old.len()], old.as_slice(), "{label}: history kept");
}

fn assert_one_prefix(wire: Wire, requests: &[Value], label: &str) {
    for request in requests {
        assert_eq!(request["tools"], requests[0]["tools"], "{label}: catalog");
        assert_eq!(
            stable(wire, request),
            stable(wire, &requests[0]),
            "{label}: stable"
        );
    }
    for pair in requests.windows(2) {
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
    }
}

/// What the host resolves for a member of a restored thread (`recovery_authority.rs`; its own
/// test holds this rule against the real provider): the root runs as a conversation, and any
/// other member runs its saved scratch mode and, not being a scoped Reviewer, neither interactive
/// nor kept alive. The mark is read from the run's own record, never set by the test.
fn production_authority(db: &storage::Database, run: RunId, root: RunId) -> RunConfig {
    let saved = db.run_context(&run.to_string()).unwrap().unwrap();
    let descriptor: Value = serde_json::from_str(&saved.config_json).unwrap();
    let flag = |key: &str| {
        descriptor
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    let scoped_reviewer = descriptor
        .get("review_basis")
        .is_some_and(|basis| !basis.is_null());
    RunConfig {
        interactive: run == root || (scoped_reviewer && flag("interactive")),
        keep_alive: run == root || (scoped_reviewer && flag("keep_alive")),
        planner_scratch: flag("planner_scratch"),
        ..Default::default()
    }
}

/// The three flags of a saved run, as its descriptor holds them.
fn saved_flags(db: &storage::Database, run: RunId) -> (bool, bool, bool) {
    let saved = db.run_context(&run.to_string()).unwrap().unwrap();
    let descriptor: Value = serde_json::from_str(&saved.config_json).unwrap();
    let flag = |key: &str| {
        descriptor
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    (
        flag("planner_scratch"),
        flag("interactive"),
        flag("keep_alive"),
    )
}

/// The run's model requests in the order they started, each matched by its request id with its
/// completion (what the input-derived mock reported): none without the other, none twice.
fn request_trace(events: &[Event], run: RunId) -> Vec<(String, u64, u64)> {
    let mut starts = Vec::new();
    let mut completed = std::collections::HashMap::new();
    for event in events {
        match &event.kind {
            EventKind::Provider(ProviderEvent::RequestStarted {
                request_id,
                run_id: Some(id),
                purpose,
                ..
            }) if id == &run.to_string() && *purpose != Some(RequestPurpose::Compaction) => {
                starts.push(request_id.clone());
            }
            EventKind::Provider(ProviderEvent::RequestCompleted {
                request_id,
                input_tokens,
                cache_read_tokens,
                run_id: Some(id),
                ..
            }) if id == &run.to_string() => {
                assert!(
                    completed
                        .insert(request_id.clone(), (*input_tokens, *cache_read_tokens))
                        .is_none(),
                    "{request_id} completed twice"
                );
            }
            _ => {}
        }
    }
    let distinct: std::collections::BTreeSet<_> = starts.iter().collect();
    assert_eq!(distinct.len(), starts.len(), "a request started twice");
    assert_eq!(
        starts.len(),
        completed.len(),
        "a start without its completion"
    );
    starts
        .into_iter()
        .map(|id| {
            let (input, cached) = completed[&id];
            (id, input, cached)
        })
        .collect()
}

/// Every request read its input (`cache_read <= input`, `input > 0`), and each one after the first
/// read at least the whole input of the one before it.
fn assert_cache_chain(trace: &[(String, u64, u64)], label: &str) {
    eprintln!(
        "TRACE {label}: (input, cache_read) {:?}",
        trace.iter().map(|(_, i, c)| (*i, *c)).collect::<Vec<_>>()
    );
    for (index, (id, input, cached)) in trace.iter().enumerate() {
        assert!(*input > 0 && cached <= input, "{label}: {id}: {trace:?}");
        if index > 0 {
            assert!(
                *cached >= trace[index - 1].1,
                "{label}: request {index} read {cached} of the {} the previous one processed: {trace:?}",
                trace[index - 1].1
            );
        }
    }
}

fn phase_of(event: &Event, run: RunId) -> Option<AgentRunPhase> {
    match &event.kind {
        EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. })
            if run_id == &run.to_string() =>
        {
            Some(*to)
        }
        _ => None,
    }
}

/// Events until the child the parent delegated has finished and the parent, having taken its
/// report, idles. The parent also idles while it waits for the child, which is not that point.
async fn until_report_taken(receiver: &mut EventReceiver, parent: RunId) -> (RunId, Vec<Event>) {
    let mut events = Vec::new();
    let mut child: Option<RunId> = None;
    let mut child_done = false;
    loop {
        let event = receiver.recv().await.unwrap();
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
            &event.kind
        {
            if run_id == &parent.to_string() {
                if child_done && *to == AgentRunPhase::Waiting {
                    events.push(event);
                    return (child.unwrap(), events);
                }
            } else {
                child = Some(run_id.parse().unwrap());
                child_done = *to == AgentRunPhase::Done;
            }
        }
        events.push(event);
    }
}

/// [`until_report_taken`] for a child that is already known.
async fn until_child_done_and_parent_idle(
    receiver: &mut EventReceiver,
    parent: RunId,
    child: RunId,
) -> Vec<Event> {
    let mut events = Vec::new();
    let mut child_done = false;
    loop {
        let event = receiver.recv().await.unwrap();
        child_done |= phase_of(&event, child) == Some(AgentRunPhase::Done);
        let idle = child_done && phase_of(&event, parent) == Some(AgentRunPhase::Waiting);
        events.push(event);
        if idle {
            return events;
        }
    }
}

fn delegate_planner() -> ScriptedResponse {
    call(
        "delegate-planner",
        "delegate",
        json!({"target": {"role": "planner"}, "prompt": "Plan it"}),
    )
}

fn parent_config() -> RunConfig {
    RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    }
}

// Given: an Orchestrator that delegates a Planner (the production decision gives it a
//        dedicated scratch), with `run_js` on for Planners
// When: the Planner prototypes with its shell and finishes, the core restarts onto a build with
//       other instructions, and the parent restores the Planner by a normal restore, twice
// Then: the first wire carries the `run_js` definition and its hints on `shell` and `edit`, the
//       prototype is judged by its ToolResult, the four requests of the Planner (first, after
//       the prototype's result, first after the restore, next) carry one catalog, System,
//       settings and affinity, history only grows, the dedicated note is sent once, and the
//       input-derived mock matches each request's start with its completion, every one reading
//       the whole input of the one before
#[tokio::test]
async fn a_delegated_planner_prototypes_and_a_normal_restore_reuses_one_prefix() {
    for wire in WIRES {
        let label = wire.path();
        let h = harness_with_wire(
            wire,
            vec![
                delegate_planner(),
                call(
                    "prototype-shell",
                    "shell",
                    json!({"command": "echo $((6*7))"}),
                ),
                text_response("plan v1"),
                text_response("parent done"),
                text_response("restored"),
                text_response("parent notes the restore"),
                text_response("after restore"),
                text_response("parent notes it again"),
            ],
            1_000_000,
            Arc::new(BulkRead),
            Vec::new(),
            None,
            0.9,
            |_| {},
        );
        let current = settings(&h);
        let config = storage::StorageConfig {
            db_path: h._directory.path().join("planner-scratch.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let (old, _, mut receiver) = build_process(
            &h,
            &current,
            &storage,
            &config,
            Arc::new(tools::Read),
            Vec::new(),
            None,
            contract_prompts(),
            Some(sandboxed(&h)),
            true,
        );
        enable_run_js(&old);
        let parent = old
            .delegate_chat(
                "planner-thread",
                Role::Orchestrator,
                "Coordinate".into(),
                parent_config(),
            )
            .unwrap();
        let (planner, mut events) = until_report_taken(&mut receiver, parent).await;
        old.stop(parent, runtime::StopScope::SelfOnly).unwrap();
        events.extend(through_phase(&mut receiver, parent, AgentRunPhase::Stopped).await);
        old.wait(parent).await.unwrap();
        super::super::plan_cache::age_record(&config, parent);

        let (new, _, mut receiver) = build_process(
            &h,
            &current,
            &storage,
            &config,
            Arc::new(tools::Read),
            Vec::new(),
            None,
            successor_prompts(),
            Some(sandboxed(&h)),
            true,
        );
        enable_run_js(&new);
        new.resume_chat(parent, parent_config()).unwrap();
        events.extend(through_phase(&mut receiver, parent, AgentRunPhase::Waiting).await);
        for text in ["After the restart", "Once more"] {
            new.send_agent_message(
                parent,
                planner,
                event_bus::AgentMessageKind::Send,
                text,
                None,
            )
            .unwrap();
            events.extend(through_phase(&mut receiver, planner, AgentRunPhase::Done).await);
            events.extend(through_phase(&mut receiver, parent, AgentRunPhase::Waiting).await);
        }

        let requests = planner_requests(&bodies(&h));
        assert_eq!(requests.len(), 4, "{label}");
        let names = tool_names(&requests[0]);
        for tool in ["shell", "write", "edit", "run_js"] {
            assert!(names.iter().any(|name| name == tool), "{label}: {tool}");
        }
        for tool in ["apply_patch", "submit_plan", "delegate"] {
            assert!(!names.iter().any(|name| name == tool), "{label}: {tool}");
        }
        // The first wire carries run_js and the hints it adds to shell and edit.
        assert!(!tool_description(&requests[0], "run_js").is_empty());
        assert!(tool_description(&requests[0], "shell").ends_with(run_js_description::SHELL_HINT));
        assert!(tool_description(&requests[0], "edit").ends_with(run_js_description::EDIT_HINT));
        // The prototype ran and answered: judged by its ToolResult, not by what was asked.
        assert!(
            result_text(&requests[1], "prototype-shell").contains("42"),
            "{label}"
        );
        assert_one_prefix(wire, &requests, label);
        for request in &requests {
            let text = request.to_string();
            assert!(text.contains(CONTRACT_BASELINE), "{label}");
            assert!(
                !text.contains(SUCCESSOR_BASELINE),
                "{label}: the restored run regenerated its instructions"
            );
            assert_eq!(
                text.matches("this run's own scratch").count(),
                1,
                "{label}: the dedicated scratch note is sent once"
            );
        }
        assert!(
            matches!(wire, Wire::ChatCompletions) || !requests[0]["prompt_cache_key"].is_null(),
            "{label}: the request carries an affinity key"
        );
        let trace = request_trace(&events, planner);
        assert_eq!(trace.len(), requests.len(), "{label}: {trace:?}");
        assert_cache_chain(&trace, label);
        assert_eq!(h.mock.remaining_scripts(), 0, "{label}");
        new.cancel(parent).unwrap();
        new.wait(parent).await.unwrap();
    }
}

// Given: a Planner saved with a dedicated scratch
// When: the core restarts and the parent restores it where there is no sandbox root, or where
//       the sandbox of a confined run cannot be built
// Then: the run ends in error before its model is asked and before any tool starts; it is
//       never run with a shared, writable or direct setup
#[tokio::test]
async fn a_saved_planner_with_a_dedicated_scratch_stops_before_model_and_tools_without_its_sandbox()
{
    for scenario in ["no sandbox root", "factory failure"] {
        let wire = Wire::ChatCompletions;
        let h = harness_with_wire(
            wire,
            vec![
                delegate_planner(),
                text_response("plan v1"),
                text_response("parent done"),
                text_response("parent notes the failure"),
                text_response("the planner must not ask for this"),
            ],
            1_000_000,
            Arc::new(BulkRead),
            Vec::new(),
            None,
            0.9,
            |_| {},
        );
        let current = settings(&h);
        let config = storage::StorageConfig {
            db_path: h._directory.path().join("planner-stop.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let (old, _, mut receiver) = build_process(
            &h,
            &current,
            &storage,
            &config,
            Arc::new(tools::Read),
            Vec::new(),
            None,
            contract_prompts(),
            Some(sandboxed(&h)),
            true,
        );
        let parent = old
            .delegate_chat(
                "planner-thread",
                Role::Orchestrator,
                "Coordinate".into(),
                parent_config(),
            )
            .unwrap();
        let (planner, _) = until_report_taken(&mut receiver, parent).await;
        let db = storage::Database::open(&config).unwrap();
        assert_eq!(
            saved_flags(&db, planner),
            (true, false, false),
            "the delegated Planner saved its mark, and is not interactive"
        );
        old.stop(parent, runtime::StopScope::SelfOnly).unwrap();
        through_phase(&mut receiver, parent, AgentRunPhase::Stopped).await;
        old.wait(parent).await.unwrap();
        super::super::plan_cache::age_record(&config, parent);
        let before = planner_requests(&bodies(&h)).len();

        let sandbox =
            (scenario == "factory failure").then(|| sandboxed_with(&h, Arc::new(FailsForPlanners)));
        let (new, _, mut receiver) = build_process(
            &h,
            &current,
            &storage,
            &config,
            Arc::new(tools::Read),
            Vec::new(),
            None,
            successor_prompts(),
            sandbox,
            true,
        );
        new.resume_chat(parent, parent_config()).unwrap();
        let mut events = through_phase(&mut receiver, parent, AgentRunPhase::Waiting).await;
        new.send_agent_message(
            parent,
            planner,
            event_bus::AgentMessageKind::Send,
            "Restore and run",
            None,
        )
        .unwrap();
        events.extend(through_phase(&mut receiver, planner, AgentRunPhase::Error).await);

        assert!(
            completed_requests(&events, planner).is_empty(),
            "{scenario}: the model was asked"
        );
        assert!(
            started_tools(&events, planner).is_empty(),
            "{scenario}: a tool started"
        );
        assert_eq!(
            planner_requests(&bodies(&h)).len(),
            before,
            "{scenario}: a Planner request was sent"
        );
        new.cancel(parent).unwrap();
        new.wait(parent).await.unwrap();
    }
}

/// The tools of the Planner the build before the question-group and wait changes saved, as the
/// build under test sends them: each tool those two changes rewrote is its fixed successor
/// definition (`ask_user_schema`, `evaluation_wait`), every other tool exactly as saved.
fn expected_old_planner_tools(wire: Wire, saved: &Value) -> Value {
    let mut expected = saved["tools"].clone();
    super::ask_user_schema::take_rewritten_wire(wire, &mut expected);
    assert_ne!(
        expected, saved["tools"],
        "the capture predates the two rewrites"
    );
    let changed: Vec<_> = expected
        .as_array()
        .unwrap()
        .iter()
        .zip(saved["tools"].as_array().unwrap())
        .filter(|(new, old)| new != old)
        .map(|(new, _)| {
            tool_value(new, "name")
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert!(
        changed.iter().all(|name| {
            super::ask_user_schema::CHANGED.contains(&name.as_str())
                || name == super::evaluation_wait::WAIT
        }),
        "only the two rewrites differ: {changed:?}"
    );
    // The capture's wire form is the previous build's; a Codex request now sends the strict-checker form.
    super::nullable_oracle::sent_now_all(expected)
}

// Given: the Planner the build before the mark saved (a real capture of a live, not interactive
//        child delegated by the production tool: descriptor without any mark, its catalog and
//        System), under its parent; this build runs sandboxed, as a new Planner would be given
//        a dedicated scratch
// When: this build restores it by a normal restore and the model asks directly for shell,
//       write and edit
// Then: its authority is the saved one: the three tools are not offered, none starts and
//       nothing is written; its catalog is the captured one but for the tools the question-group
//       and wait changes rewrote (compared whole, by their fixed definitions), only its first
//       request differs from the saved catalog, and System, settings and affinity are the
//       recorded ones, history only grows, no dedicated-scratch note is added, and every request
//       reads the input of the one before
#[tokio::test]
async fn a_planner_saved_before_the_mark_keeps_its_catalog_and_runs_no_added_tool() {
    for wire in WIRES {
        let label = wire.path();
        let dir = fixture_dir(wire, "snapshot");
        let marker_dir = tempfile::tempdir().unwrap();
        let mut script = direct_calls(marker_dir.path());
        script.extend([text_response("plan v2"), text_response("parent notes")]);
        let h = harness_with_wire(
            wire,
            script,
            1_000_000,
            Arc::new(BulkRead),
            Vec::new(),
            None,
            0.9,
            |_| {},
        );
        let config = copy_db(&h, &dir);
        let parent = run_id_of(&config.db_path, "Orchestrator");
        let planner = run_id_of(&config.db_path, "Planner");
        let saved = recorded(&dir);
        let recorded_planner = planner_requests(&saved);
        let last = recorded_planner.last().unwrap();
        assert!(
            !tool_names(last).iter().any(|name| name == "shell"),
            "{label}: the recorded Planner is read-only"
        );
        let expected_tools = expected_old_planner_tools(wire, last);
        let db = storage::Database::open(&config).unwrap();
        assert_eq!(
            saved_flags(&db, planner),
            (false, false, false),
            "{label}: no mark, not interactive, not kept alive"
        );
        assert!(
            !db.run_context(&planner.to_string())
                .unwrap()
                .unwrap()
                .config_json
                .contains("planner_scratch"),
            "{label}: the previous build saved no mark"
        );

        let storage = storage::Storage::open(config.clone()).unwrap();
        let (new, _, mut receiver) = build_process(
            &h,
            &settings(&h),
            &storage,
            &config,
            Arc::new(tools::Read),
            Vec::new(),
            None,
            successor_prompts(),
            Some(captured_root()),
            true,
        );
        new.resume_chat(parent, parent_config()).unwrap();
        let mut events = through_phase(&mut receiver, parent, AgentRunPhase::Waiting).await;
        new.send_agent_message(
            parent,
            planner,
            event_bus::AgentMessageKind::Send,
            "Follow up",
            None,
        )
        .unwrap();
        events.extend(through_phase(&mut receiver, planner, AgentRunPhase::Done).await);
        events.extend(through_phase(&mut receiver, parent, AgentRunPhase::Waiting).await);

        let requests = planner_requests(&bodies(&h));
        assert_eq!(requests.len(), 4, "{label}");
        for request in &requests {
            assert_eq!(request["tools"], expected_tools, "{label}: catalog");
            assert_eq!(
                stable(wire, request),
                stable(wire, last),
                "{label}: recorded System, settings and affinity"
            );
            let text = request.to_string();
            assert!(text.contains(CONTRACT_BASELINE), "{label}");
            assert!(!text.contains(SUCCESSOR_BASELINE), "{label}");
            assert!(!text.contains("this run's own scratch"), "{label}");
        }
        assert_history_extends(wire, last, &requests[0], label);
        for pair in requests.windows(2) {
            assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
        }
        assert_direct_calls_refused(&events, planner, marker_dir.path(), label);
        // The first request is the one the build change explains, then nothing changes.
        let diagnoses = planner_diagnoses(&events, planner);
        assert_eq!(diagnoses.len(), requests.len(), "{label}");
        for (index, diagnosis) in diagnoses.iter().enumerate() {
            let diagnosis = diagnosis.as_ref().expect("diagnosed");
            eprintln!("DIAG {label} {index}: {diagnosis:?}");
            assert!(diagnosis.unexplained.is_empty(), "{label}: {diagnosis:?}");
            if index > 0 {
                assert_eq!(
                    diagnosis.outcome,
                    event_bus::CacheInputOutcome::Stable,
                    "{label}: {diagnosis:?}"
                );
            }
        }
        let trace = request_trace(&events, planner);
        assert_eq!(trace.len(), requests.len(), "{label}");
        assert_cache_chain(&trace, label);
        assert_eq!(h.mock.remaining_scripts(), 0, "{label}");
        new.cancel(parent).unwrap();
        new.wait(parent).await.unwrap();
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Source {
    /// The pair the previous build captured: its Planner is mid-run, held at its second response.
    Previous,
    /// The pair this build saves the same way, its Planner holding a dedicated scratch.
    Current,
}

// Given: a parent and the not interactive Planner it delegated by the production tool, mid-run
//        (its response held until the quiesce began, so it parks before dispatching the tool
//        the response returned), saved by the previous build (a real capture) or by this one
// When: the core restarts by a verified planned handoff, each member's authority taken as the
//       host takes it (the root a conversation, the child its saved mark and neither interactive
//       nor kept alive), and the Planner then runs on
// Then: of the same build (old, target and adopted build are one), the Planner has the mark and
//       its pre-comparison finds no change, it carries its saved catalog exactly and no boundary,
//       runs its shell, and every request reads the whole input of the one before; of the
//       previous build, it has no mark, its three flags are false, the tools the other changes
//       rewrote are the only difference, it has one HandoffTools boundary at its first request,
//       the boundary request keeps history, System, settings and affinity and the next one
//       reads the boundary request's whole input; none of shell, write and edit is offered or run
#[tokio::test]
async fn planned_handoff_of_a_planner_follows_its_saved_mark() {
    for wire in WIRES {
        for source in [Source::Previous, Source::Current] {
            planned_handoff(wire, source).await;
        }
    }
}

async fn planned_handoff(wire: Wire, source: Source) {
    let current_build = source == Source::Current;
    let label = format!(
        "{} {}",
        wire.path(),
        if current_build {
            "same build"
        } else {
            "previous build"
        }
    );
    let marker_dir = tempfile::tempdir().unwrap();
    let (response_gate, arrived) = mock_openai::ResponseGate::new();
    let mut script = Vec::new();
    // The harness holds the script, so the reads are built from a root that exists before it.
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    std::fs::write(root.join("inside.txt"), "project file").unwrap();
    let read = |id: &str| call(id, "read", json!({"path": root.join("inside.txt")}));
    if current_build {
        script.extend([
            delegate_planner(),
            read("proto-1"),
            read("proto-2").with_gate(response_gate.clone()),
        ]);
        // After the handoff: the held response's tool is not dispatched, the Planner runs its
        // shell in its scratch, answers, and the parent takes the report.
        script.extend([
            call("proto-3", "shell", json!({"command": "echo $((6*7))"})),
            text_response("plan v2"),
            text_response("parent notes"),
        ]);
    } else {
        // After the handoff: the three tools asked for directly, the answer, the report.
        script.extend(direct_calls(marker_dir.path()));
        script.extend([text_response("plan v2"), text_response("parent notes")]);
    }
    let h = harness_with_wire(
        wire,
        script,
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let sandbox = || Sandboxed {
        root: root.clone(),
        factory: Arc::new(DirectFactory),
    };
    let current = settings(&h);
    let mut old_events = Vec::new();
    let (config, storage, recorded_last) = if current_build {
        let config = storage::StorageConfig {
            db_path: h._directory.path().join("planner-handoff.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let (old, _, mut events) = build_process(
            &h,
            &current,
            &storage,
            &config,
            Arc::new(tools::Read),
            Vec::new(),
            None,
            contract_prompts(),
            Some(sandbox()),
            true,
        );
        let parent = old
            .delegate_chat(
                "planner-thread",
                Role::Orchestrator,
                "Coordinate".into(),
                parent_config(),
            )
            .unwrap();
        // The child is the first other run to appear; its second response is held.
        let mut child = None;
        while child.is_none() {
            let event = events.recv().await.unwrap();
            if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, .. }) =
                &event.kind
                && run_id != &parent.to_string()
            {
                child = Some(run_id.parse::<RunId>().unwrap());
            }
            old_events.push(event);
        }
        let child = child.unwrap();
        tokio::task::spawn_blocking(move || arrived.recv())
            .await
            .unwrap()
            .unwrap();
        let release = response_gate.clone();
        capture_planned(&old, &storage, parent, child, move || release.release()).await;
        // The held response completed before the Planner parked: its completion is queued.
        let mut completed = 0;
        while completed < 2 {
            let event = events.recv().await.unwrap();
            completed += usize::from(matches!(
                &event.kind,
                EventKind::Provider(ProviderEvent::RequestCompleted { run_id: Some(id), .. })
                    if id == &child.to_string()
            ));
            old_events.push(event);
        }
        let last = planner_requests(&bodies(&h)).pop().unwrap();
        (config, storage, last)
    } else {
        let dir = fixture_dir(wire, "planned");
        let config = copy_db(&h, &dir);
        let storage = storage::Storage::open(config.clone()).unwrap();
        let last = planner_requests(&recorded(&dir)).pop().unwrap();
        (config, storage, last)
    };
    response_gate.release();
    let parent = run_id_of(&config.db_path, "Orchestrator");
    let planner = run_id_of(&config.db_path, "Planner");
    let db = storage::Database::open(&config).unwrap();
    let tx = db.restart_transaction(RESTART).unwrap().unwrap();
    assert_eq!(tx.expected.len(), 2, "{label}");
    // The builds: of this build the old build, the target and the adopted build are one.
    let target_build = tx
        .metadata
        .planned_target()
        .unwrap()
        .successor_build
        .clone();
    assert_eq!(
        tx.metadata.old_build == target_build,
        current_build,
        "{label}: {} -> {target_build}",
        tx.metadata.old_build
    );
    // The saved mark and flags of the child, and of its parent.
    assert_eq!(
        saved_flags(&db, planner),
        (current_build, false, false),
        "{label}: the Planner's mark, interactive and keep_alive"
    );
    assert_eq!(saved_flags(&db, parent), (false, true, true), "{label}");
    let before = bodies(&h).len();

    let (runtime, _, mut events) = build_process(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(tools::Read),
        Vec::new(),
        None,
        successor_prompts(),
        Some(sandbox()),
        true,
    );
    let proof = support::inherited_fixture_proof(&db, &storage.handle())
        .unwrap()
        .unwrap();
    let adopted_build = proof.successor_build().to_owned();
    assert_eq!(adopted_build, target_build, "{label}");
    assert_eq!(
        adopted_build == tx.metadata.old_build,
        current_build,
        "{label}: old build, target and adopted build"
    );
    runtime.adopt_restart_handoff(proof).unwrap();
    let adopted = db.restart_transaction(RESTART).unwrap().unwrap();
    storage
        .handle()
        .mutate_restart(
            RESTART.into(),
            Some(adopted.revision),
            storage::recovery::restart::RestartMutation::Ready { at_ms: 123 },
        )
        .unwrap();
    let ownership = h._directory.path().join("ownership");
    let leases =
        storage::shared_with_wait(&config.db_path, &ownership, std::time::Duration::ZERO).unwrap();
    let startup = leases
        .recovery_startup_complete(&config.db_path, &ownership)
        .unwrap();
    let plan = runtime.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 1, "{label}: {plan:?}");
    let mut paused = runtime
        .prepare_component(&plan.components[0], startup, &ownership)
        .unwrap();
    runtime
        .restore_relations_and_continuations(&mut paused)
        .unwrap();
    let authority = CurrentRecoveryAuthority {
        members: BTreeMap::from([
            (parent, production_authority(&db, parent, parent)),
            (planner, production_authority(&db, planner, parent)),
        ]),
    };
    let held = &authority.members[&planner];
    assert_eq!(
        (held.planner_scratch, held.interactive, held.keep_alive),
        (current_build, false, false),
        "{label}: the Planner's authority is its saved mark, neither interactive nor kept alive"
    );
    let models = runtime.pin_recovery_models(&authority);
    runtime
        .prepare_planned_component_tool_evidence(&paused, &authority, &models)
        .unwrap_or_else(|error| panic!("{label}: {error:?}"));
    // The pre-comparison ran for the child itself: its evidence exists (a missing input or
    // adoption would skip it without a sound).
    let evidence = |run: RunId| {
        let member = tx
            .expected
            .iter()
            .find(|member| member.run_id == run.to_string())
            .unwrap();
        db.restart_tools_evidence(RESTART, &member.run_id, &member.incarnation)
            .unwrap()
            .unwrap_or_else(|| panic!("{label}: no pre-comparison for {run}"))
            .0
    };
    let child_evidence = evidence(planner);
    assert_eq!(
        child_evidence.boundary, !current_build,
        "{label}: the Planner's pre-comparison"
    );
    assert_eq!(
        child_evidence.old_build == child_evidence.new_build,
        current_build,
        "{label}"
    );
    assert_eq!(
        child_evidence.old_effective_fingerprint == child_evidence.new_effective_fingerprint,
        current_build,
        "{label}: effective fingerprints"
    );
    assert_eq!(
        evidence(parent).boundary,
        !current_build,
        "{label}: the Orchestrator's pre-comparison"
    );
    let reservation = runtime
        .reserve_automatic_activation(&paused.claim().manifest_id)
        .unwrap();
    let (activated, publication) = runtime
        .activate_component(paused, authority, reservation)
        .unwrap();
    assert_eq!(
        activated
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>(),
        [parent, planner].into_iter().collect(),
        "{label}: the parent and the Planner are both activated"
    );
    publication.release();
    let new_events = until_child_done_and_parent_idle(&mut events, parent, planner).await;

    let after: Vec<Value> = bodies(&h).split_off(before);
    let requests = planner_requests(&after);
    let all_events: Vec<Event> = old_events.iter().cloned().chain(new_events).collect();
    let trace = request_trace(&all_events, planner);
    let diagnoses = planner_diagnoses(&all_events, planner);
    for (index, diagnosis) in diagnoses.iter().enumerate() {
        eprintln!("DIAG {label} {index}: {diagnosis:?}");
    }
    support::assert_no_unexpected_input(&all_events);
    let consumed = |run: RunId| {
        let member = tx
            .expected
            .iter()
            .find(|member| member.run_id == run.to_string())
            .unwrap();
        db.restart_tools_evidence(RESTART, &member.run_id, &member.incarnation)
            .unwrap()
            .unwrap()
    };
    if current_build {
        // A (the held request of this build) -> B (first after the handoff) -> C (next).
        assert_eq!(requests.len(), 2, "{label}");
        let chain = [vec![recorded_last.clone()], requests.clone()].concat();
        assert_eq!(chain.len(), 3, "{label}");
        for request in &chain {
            assert_eq!(request["tools"], recorded_last["tools"], "{label}: catalog");
            assert_eq!(
                stable(wire, request),
                stable(wire, &recorded_last),
                "{label}: System, settings and affinity"
            );
        }
        for pair in chain.windows(2) {
            assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
        }
        let names = tool_names(&requests[0]);
        for tool in ["shell", "write", "edit"] {
            assert!(names.iter().any(|name| name == tool), "{label}: {tool}");
        }
        // The held response's call ran once and its result is in the history the Planner resumes
        // with; the next call ran in its scratch.
        assert_eq!(
            result_text(&requests[0], "proto-2"),
            "project file",
            "{label}"
        );
        assert!(
            result_text(&requests[1], "proto-3").contains("42"),
            "{label}"
        );
        assert!(
            started_tools(&all_events, planner).contains(&"shell".to_owned()),
            "{label}"
        );
        // The Planner's first request, A, B and C.
        assert_eq!(trace.len(), 4, "{label}: {trace:?}");
        assert_cache_chain(&trace, &label);
        // No boundary: not at the handoff, not later.
        assert_eq!(diagnoses.len(), 4, "{label}");
        for diagnosis in &diagnoses[1..] {
            let diagnosis = diagnosis.as_ref().expect("diagnosed");
            assert_eq!(
                diagnosis.outcome,
                event_bus::CacheInputOutcome::Stable,
                "{label}: {diagnosis:?}"
            );
            assert!(diagnosis.boundaries.is_empty(), "{label}: {diagnosis:?}");
        }
        assert!(!consumed(planner).0.boundary, "{label}");
    } else {
        // The boundary request (B1) and the ones after it.
        assert_eq!(requests.len(), 4, "{label}");
        let expected_tools = expected_old_planner_tools(wire, &recorded_last);
        for request in &requests {
            assert_eq!(request["tools"], expected_tools, "{label}: catalog");
            assert_eq!(
                stable(wire, request),
                stable(wire, &recorded_last),
                "{label}: System, settings and affinity"
            );
            let names = tool_names(request);
            for tool in ["shell", "write", "edit"] {
                assert!(!names.iter().any(|name| name == tool), "{label}: {tool}");
            }
        }
        // The boundary keeps the whole history the previous build sent, and the held response's
        // call has its one result.
        assert_history_extends(wire, &recorded_last, &requests[0], &label);
        assert_eq!(
            result_text(&requests[0], "proto-2"),
            "project file",
            "{label}"
        );
        for pair in requests.windows(2) {
            assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
        }
        assert_direct_calls_refused(&all_events, planner, marker_dir.path(), &label);
        // One HandoffTools boundary, at the first request; the next request reads its input.
        assert_eq!(trace.len(), 4, "{label}: {trace:?}");
        assert_cache_chain(&trace, &label);
        assert_eq!(diagnoses.len(), 4, "{label}");
        let boundaries: Vec<_> = diagnoses
            .iter()
            .map(|diagnosis| diagnosis.as_ref().expect("diagnosed").boundaries.clone())
            .collect();
        assert_eq!(
            boundaries,
            vec![
                vec![event_bus::CacheBoundary::HandoffTools],
                vec![],
                vec![],
                vec![]
            ],
            "{label}: boundary position and count"
        );
        let first = diagnoses[0].as_ref().unwrap();
        assert!(first.unexplained.is_empty(), "{label}: {first:?}");
        // The saved Responses scope names the endpoint of the mock the fixture was captured
        // against (a dynamic port), which this process cannot reproduce.
        let scope: &[event_bus::CacheIncomparableReason] = if matches!(wire, Wire::ChatCompletions)
        {
            &[]
        } else {
            &[event_bus::CacheIncomparableReason::ResponsesScopeChanged]
        };
        assert_eq!(first.incomparable.as_slice(), scope, "{label}: {first:?}");
        for diagnosis in &diagnoses[1..] {
            let diagnosis = diagnosis.as_ref().unwrap();
            assert_eq!(
                diagnosis.outcome,
                event_bus::CacheInputOutcome::Stable,
                "{label}: {diagnosis:?}"
            );
        }
        let (planner_evidence, planner_consumed) = consumed(planner);
        assert!(planner_evidence.boundary && planner_consumed, "{label}");
        let (parent_evidence, parent_consumed) = consumed(parent);
        assert!(parent_evidence.boundary && parent_consumed, "{label}");
        assert_ne!(
            planner_evidence.old_catalog_fingerprint, planner_evidence.new_catalog_fingerprint,
            "{label}"
        );
        assert_ne!(
            planner_evidence.old_effective_fingerprint, planner_evidence.new_effective_fingerprint,
            "{label}"
        );
        assert_ne!(
            planner_evidence.old_build, planner_evidence.new_build,
            "{label}"
        );
    }
    assert_eq!(h.mock.remaining_scripts(), 0, "{label}");
    for run in [planner, parent] {
        runtime.cancel(run).unwrap();
        runtime.wait(run).await.unwrap();
    }
}

/// Commits a planned restart of both runs with the production expected-member, permissions and
/// tool snapshot paths, armed before adoption. `release` lets the held response of the child
/// through once the quiesce has begun.
async fn capture_planned(
    old: &AgentRuntime,
    storage: &storage::Storage,
    parent: RunId,
    planner: RunId,
    release: impl FnOnce(),
) {
    use storage::recovery::restart::RestartMutation;
    let recipe = || RecoveryRecipe {
        settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
        policy: ResumePolicy::CoreOwned,
        goal_id: None,
        lane: None,
        descriptor: None,
    };
    let recipes = BTreeMap::from([(parent, recipe()), (planner, recipe())]);
    old.begin_planned_restart_quiesce(&recipes).unwrap();
    release();
    old.wait_quiesced().await.unwrap();
    let fence = old.fence_dispatch_restart().await.unwrap();
    let gate = runtime::quiesce::HostRestartGate::default();
    assert!(gate.transition(1, runtime::quiesce::HostRestartPhase::Sealing));
    let sealed = gate.sealed(old, 1, fence).await.unwrap();
    // The restart is of the build that runs it: the fixture's old and successor build are one.
    let mut metadata = support::fixture_restart_metadata(RESTART);
    metadata.old_builtin_tool_names = old.restart_builtin_tool_names();
    assert_eq!(
        metadata.old_build,
        metadata.planned_target().unwrap().successor_build
    );
    let tx = storage
        .handle()
        .mutate_restart(
            RESTART.into(),
            None,
            RestartMutation::Create(Box::new(metadata)),
        )
        .unwrap();
    let mut session = sealed.begin_capture(old, &tx, recipes).unwrap();
    old.persist_restart_capture_expected(&mut session).unwrap();
    old.persist_restart_tool_snapshots(&mut session).unwrap();
    let committed = old.commit_restart_capture(&mut session).unwrap();
    storage
        .handle()
        .mutate_restart(
            RESTART.into(),
            Some(committed.revision),
            RestartMutation::Arm {
                nonce_hash: "fixture-nonce".into(),
            },
        )
        .unwrap();
}

fn fixture_dir(wire: Wire, mode: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/recovery_activation_cache/predecessor-planner-scratch")
        .join(wire.provider_type())
        .join(mode)
}

fn recorded(dir: &Path) -> Vec<Value> {
    serde_json::from_slice(&std::fs::read(dir.join("requests.json")).unwrap()).unwrap()
}

/// The captured database, copied verbatim into the test's own directory.
fn copy_db(h: &Harness, dir: &Path) -> storage::StorageConfig {
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("planner-capture.db"),
        ..Default::default()
    };
    std::fs::copy(dir.join("run.sqlite"), &config.db_path).unwrap();
    config
}
