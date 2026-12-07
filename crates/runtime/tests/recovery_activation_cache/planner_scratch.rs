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
        .map(|request| request.body)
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

async fn until_waiting(receiver: &mut EventReceiver, runs: &[RunId]) -> Vec<Event> {
    let mut pending: Vec<String> = runs.iter().map(ToString::to_string).collect();
    let mut events = Vec::new();
    while !pending.is_empty() {
        let event = receiver.recv().await.unwrap();
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id,
            to: AgentRunPhase::Waiting,
            ..
        }) = &event.kind
        {
            pending.retain(|id| id != run_id);
        }
        events.push(event);
    }
    events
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

/// A build later than the capture may reword a tool of the saved Planner (the `ask_user` text
/// changed on main after the capture); what this change must keep is which tools there are
/// and in which order.
fn assert_tool_names_kept(request: &Value, saved: &Value, label: &str) {
    assert_eq!(
        tool_names(request),
        tool_names(saved),
        "{label}: tool names"
    );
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

/// The saved descriptor is the source of a run's authority, as the host's recovery authority
/// copies it: the mark is read from the run's own record, never set by the test.
fn saved_authority(db: &storage::Database, run: RunId) -> RunConfig {
    let saved = db.run_context(&run.to_string()).unwrap().unwrap();
    let descriptor: Value = serde_json::from_str(&saved.config_json).unwrap();
    let flag = |key: &str| {
        descriptor
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    RunConfig {
        interactive: flag("interactive"),
        keep_alive: flag("keep_alive"),
        planner_scratch: flag("planner_scratch"),
        ..Default::default()
    }
}

// Given: an Orchestrator that delegates a Planner (the production decision gives it a
//        dedicated scratch), with `run_js` on for Planners
// When: the Planner prototypes with its shell, finishes, and the core restarts
//       onto a build with other instructions; the parent then restores it by a normal restore, twice
// Then: the first wire carries the `run_js` definition and its hints on `shell` and `edit`, the
//       prototype is judged by its ToolResult, every Planner request carries the same catalog,
//       System, settings and affinity, history only grows, the dedicated note is sent once,
//       the restore is not refused and no request is a cache boundary
#[tokio::test]
async fn a_delegated_planner_prototypes_and_a_normal_restore_reuses_one_prefix() {
    for wire in WIRES {
        let label = wire.path();
        let h = harness_with_wire(
            wire,
            vec![
                call(
                    "delegate-planner",
                    "delegate",
                    json!({"target": {"role": "planner"}, "prompt": "Plan it"}),
                ),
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
            Arc::new(BulkRead),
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
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let mut events = through_phase(&mut receiver, parent, AgentRunPhase::Waiting).await;
        let planner = run_id_of(&config.db_path, "Planner");
        old.stop(parent, runtime::StopScope::SelfOnly).unwrap();
        events.extend(through_phase(&mut receiver, parent, AgentRunPhase::Stopped).await);
        old.wait(parent).await.unwrap();
        super::super::plan_cache::age_record(&config, parent);

        let (new, _, mut receiver) = build_process(
            &h,
            &current,
            &storage,
            &config,
            Arc::new(BulkRead),
            Vec::new(),
            None,
            successor_prompts(),
            Some(sandboxed(&h)),
            true,
        );
        enable_run_js(&new);
        new.resume_chat(
            parent,
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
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
        let usage = completed_requests(&events, planner);
        assert!(usage.len() >= 2, "{label}: {usage:?}");
        for index in 1..usage.len() {
            assert!(
                usage[index].1 >= usage[index - 1].0,
                "{label}: request {index} must read the whole previous request: {usage:?}"
            );
        }
        assert_eq!(h.mock.remaining_scripts(), 0, "{label}");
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
                call(
                    "delegate-planner",
                    "delegate",
                    json!({"target": {"role": "planner"}, "prompt": "Plan it"}),
                ),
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
            Arc::new(BulkRead),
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
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        through_phase(&mut receiver, parent, AgentRunPhase::Waiting).await;
        let planner = run_id_of(&config.db_path, "Planner");
        let saved = storage::Database::open(&config)
            .unwrap()
            .run_context(&planner.to_string())
            .unwrap()
            .unwrap();
        assert!(
            saved.config_json.contains("\"planner_scratch\":true"),
            "the delegated Planner saved its mark: {}",
            saved.config_json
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
            Arc::new(BulkRead),
            Vec::new(),
            None,
            successor_prompts(),
            sandbox,
            true,
        );
        new.resume_chat(
            parent,
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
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

// Given: the Planner the build before the mark saved (a real capture: descriptor without any
//        mark, read-only catalog, its System), under its parent
// When: this build restores it by a normal restore and the model asks directly for shell,
//       write and edit
// Then: it is not refused, its catalog, System, settings and affinity are the recorded ones with
//       no dedicated-scratch note, history only grows, and none of the three tools starts or
//       leaves anything behind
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
        let saved_descriptor = storage::Database::open(&config)
            .unwrap()
            .run_context(&planner.to_string())
            .unwrap()
            .unwrap()
            .config_json;
        assert!(
            !saved_descriptor.contains("planner_scratch"),
            "{label}: the previous build saved no mark"
        );

        let storage = storage::Storage::open(config.clone()).unwrap();
        let (new, _, mut receiver) = build_process(
            &h,
            &settings(&h),
            &storage,
            &config,
            Arc::new(BulkRead),
            Vec::new(),
            None,
            successor_prompts(),
            None,
            true,
        );
        new.resume_chat(
            parent,
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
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
            assert_tool_names_kept(request, last, label);
            assert_eq!(
                request["tools"], requests[0]["tools"],
                "{label}: one catalog"
            );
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
        assert_eq!(h.mock.remaining_scripts(), 0, "{label}");
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Source {
    /// The pair the previous build captured.
    Previous,
    /// The pair this build saves, the Planner holding a dedicated scratch.
    Current,
}

// Given: a parent and an idle delegated Planner saved by the previous build (a real capture),
//        and the same pair saved by this build, the parent delegating an interactive Planner by
//        the production `delegate` tool, which gives it a dedicated scratch
// When: the core restarts by a verified planned handoff to a build of another identity, each
//       member's authority taken from its saved record, and the Planner is then asked for shell,
//       write and edit
// Then: both members are activated, the Planner has no tools-only boundary and keeps its saved
//       catalog (only the Orchestrator, whose `delegate` text changed, has one, and only against
//       the previous build); the previous build's Planner runs none of the three tools, this
//       build's runs its shell and is refused the files outside its scratch; the next turn
//       reuses the prefix
#[tokio::test]
async fn planned_handoff_of_a_planner_follows_its_saved_mark() {
    for wire in WIRES {
        for source in [Source::Previous, Source::Current] {
            planned_handoff(wire, source).await;
        }
    }
}

async fn planned_handoff(wire: Wire, source: Source) {
    let label = format!("{} {}", wire.path(), source == Source::Current);
    let marker_dir = tempfile::tempdir().unwrap();
    let current_build = source == Source::Current;
    let mut script = Vec::new();
    if current_build {
        // The parent delegates an interactive Planner by the production `delegate` tool, which
        // decides the Planner's dedicated scratch.
        script.extend([
            call(
                "delegate-planner",
                "delegate",
                json!({"target": {"role": "planner"}, "prompt": "Plan it", "interactive": true}),
            ),
            text_response("plan v1"),
            text_response("parent ready"),
        ]);
    }
    // After the handoff: the three tools asked for directly, the answer, one more turn.
    script.extend(direct_calls(marker_dir.path()));
    if current_build {
        // The delegated Planner ends each turn as Done and reports to its parent, which takes a turn.
        script.extend([
            text_response("plan v2"),
            text_response("parent notes v2"),
            text_response("reuse"),
            text_response("parent notes reuse"),
        ]);
    } else {
        script.extend([text_response("plan v2"), text_response("reuse")]);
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
    // A run of this build holds the real `read` its sandboxed executor builds; the fixture's is for the saved one.
    let read = || -> Arc<dyn Tool> {
        if current_build {
            Arc::new(tools::Read)
        } else {
            Arc::new(BulkRead)
        }
    };
    let current = settings(&h);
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
            read(),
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
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let planner = until_team_waiting(&mut events, parent).await;
        capture_planned(&old, &storage, parent, planner).await;
        let last = planner_requests(&bodies(&h)).pop().unwrap();
        (config, storage, last)
    } else {
        let dir = fixture_dir(wire, "planned");
        let config = copy_db(&h, &dir);
        let storage = storage::Storage::open(config.clone()).unwrap();
        let last = planner_requests(&recorded(&dir)).pop().unwrap();
        (config, storage, last)
    };
    let parent = run_id_of(&config.db_path, "Orchestrator");
    let planner = run_id_of(&config.db_path, "Planner");
    let db = storage::Database::open(&config).unwrap();
    let tx = db.restart_transaction(RESTART).unwrap().unwrap();
    assert_eq!(tx.expected.len(), 2, "{label}");
    let saved = db
        .run_context(&planner.to_string())
        .unwrap()
        .unwrap()
        .config_json;
    assert_eq!(
        saved.contains("\"planner_scratch\":true"),
        current_build,
        "{label}"
    );
    let before = bodies(&h).len();

    let (runtime, _, mut events) = build_process(
        &h,
        &current,
        &storage,
        &config,
        read(),
        Vec::new(),
        None,
        successor_prompts(),
        current_build.then(|| sandboxed(&h)),
        true,
    );
    let proof = support::inherited_fixture_proof(&db, &storage.handle())
        .unwrap()
        .unwrap();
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
            (parent, saved_authority(&db, parent)),
            (planner, saved_authority(&db, planner)),
        ]),
    };
    assert_eq!(
        authority.members[&planner].planner_scratch, current_build,
        "{label}: the authority carries the saved mark"
    );
    let models = runtime.pin_recovery_models(&authority);
    runtime
        .prepare_planned_component_tool_evidence(&paused, &authority, &models)
        .unwrap_or_else(|error| panic!("{label}: {error:?}"));
    let evidence = |run: RunId| {
        let member = tx
            .expected
            .iter()
            .find(|member| member.run_id == run.to_string())
            .unwrap();
        db.restart_tools_evidence(RESTART, &member.run_id, &member.incarnation)
            .unwrap()
            .unwrap()
            .0
    };
    {
        let planner_evidence = evidence(planner);
        let names = |tools: &[Value]| -> Vec<String> {
            tools
                .iter()
                .map(|tool| tool["name"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(
            names(&planner_evidence.old_wire.effective),
            names(&planner_evidence.new.effective),
            "{label}: the Planner's tools are the saved ones"
        );
        // A run of this build holds exactly its saved catalog; only text drift since the capture
        // of the previous build's Planner may show as a change.
        assert!(
            !current_build || !planner_evidence.boundary,
            "{label}: the Planner's catalog is the saved one"
        );
    }
    assert_eq!(
        evidence(parent).boundary,
        !current_build,
        "{label}: only the Orchestrator's changed `delegate` text, and only against the previous build"
    );
    let reservation = runtime
        .reserve_automatic_activation(&paused.claim().manifest_id)
        .unwrap();
    let (activated, publication) = runtime
        .activate_component(paused, authority, reservation)
        .unwrap();
    assert_eq!(activated.len(), 2, "{label}");
    publication.release();
    let mut all_events = until_waiting(&mut events, &[parent, planner]).await;
    for text in ["Try the tools", "Reuse the prefix"] {
        if current_build {
            runtime
                .send_agent_message(
                    parent,
                    planner,
                    event_bus::AgentMessageKind::Send,
                    text,
                    None,
                )
                .unwrap();
        } else {
            runtime.send_message(planner, text.into()).unwrap();
        }
        all_events.extend(through_idle(&mut events, planner).await);
        if current_build {
            all_events.extend(through_phase(&mut events, parent, AgentRunPhase::Waiting).await);
        }
    }

    let after: Vec<Value> = bodies(&h).split_off(before);
    let requests = planner_requests(&after);
    assert_eq!(requests.len(), 5, "{label}");
    for request in &requests {
        assert_tool_names_kept(request, &recorded_last, &label);
        assert_eq!(
            request["tools"], requests[0]["tools"],
            "{label}: one catalog"
        );
        if current_build {
            assert_eq!(request["tools"], recorded_last["tools"], "{label}: catalog");
        }
        assert_eq!(
            stable(wire, request),
            stable(wire, &recorded_last),
            "{label}: System, settings and affinity"
        );
    }
    assert_history_extends(wire, &recorded_last, &requests[0], &label);
    for pair in requests.windows(2) {
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
    }
    let names = tool_names(&requests[0]);
    for tool in ["shell", "write", "edit"] {
        assert_eq!(
            names.iter().any(|name| name == tool),
            current_build,
            "{label}: {tool}"
        );
    }
    if current_build {
        // Its shell runs; the file tools stay inside its scratch (covered with the runtime).
        assert!(started_tools(&all_events, planner).contains(&"shell".to_owned()));
    } else {
        assert_direct_calls_refused(&all_events, planner, marker_dir.path(), &label);
    }
    support::assert_no_unexpected_input(&all_events);
    let diagnoses = planner_diagnoses(&all_events, planner);
    assert_eq!(diagnoses.len(), requests.len(), "{label}");
    for (index, diagnosis) in diagnoses.iter().enumerate() {
        let diagnosis = diagnosis.as_ref().expect("diagnosed");
        assert!(diagnosis.unexplained.is_empty(), "{label}: {diagnosis:?}");
        if index == 0 {
            // The request after the handoff: nothing but the wording of a tool of the previous build's
            // Planner changed (a Planner of this build keeps its catalog exactly). A
            // captured Responses scope names the old mock's endpoint, which cannot be reproduced.
            let allowed: &[event_bus::CacheInputComponent] = if current_build {
                &[]
            } else {
                &[event_bus::CacheInputComponent::Tools]
            };
            assert!(
                diagnosis
                    .changed
                    .iter()
                    .all(|component| allowed.contains(component)),
                "{label}: {diagnosis:?}"
            );
            let scope = [event_bus::CacheIncomparableReason::ResponsesScopeChanged];
            assert!(
                diagnosis.incomparable.is_empty()
                    || (!current_build && diagnosis.incomparable == scope),
                "{label}: {diagnosis:?}"
            );
        } else {
            assert_eq!(
                diagnosis.outcome,
                event_bus::CacheInputOutcome::Stable,
                "{label}: {diagnosis:?}"
            );
        }
    }
    assert_eq!(h.mock.remaining_scripts(), 0, "{label}");
    for run in [planner, parent] {
        runtime.cancel(run).unwrap();
        runtime.wait(run).await.unwrap();
    }
}

/// Commits a planned restart of both runs with the production expected-member, permissions and
/// tool snapshot paths, armed before adoption (`predecessor-planner-scratch/capture.patch`).
async fn capture_planned(
    old: &AgentRuntime,
    storage: &storage::Storage,
    parent: RunId,
    planner: RunId,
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
    old.wait_quiesced().await.unwrap();
    let fence = old.fence_dispatch_restart().await.unwrap();
    let gate = runtime::quiesce::HostRestartGate::default();
    assert!(gate.transition(1, runtime::quiesce::HostRestartPhase::Sealing));
    let sealed = gate.sealed(old, 1, fence).await.unwrap();
    let mut metadata = support::fixture_restart_metadata(RESTART);
    metadata.old_builtin_tool_names = old.restart_builtin_tool_names();
    metadata.planned_target_mut().unwrap().successor_build = "different-fixture-build".into();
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

/// The parent delegates an interactive child and, once the child idles, takes its report and idles
/// too: waits for the second idle of the parent and returns the child, which is Waiting by then.
async fn until_team_waiting(receiver: &mut EventReceiver, parent: RunId) -> RunId {
    let mut child = None;
    let mut child_waiting = false;
    let mut parent_waits = 0;
    while parent_waits < 2 || !child_waiting {
        let event = receiver.recv().await.unwrap();
        let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
            &event.kind
        else {
            continue;
        };
        let waiting = *to == AgentRunPhase::Waiting;
        if run_id == &parent.to_string() {
            parent_waits += usize::from(waiting);
        } else {
            child = Some(run_id.parse::<RunId>().unwrap());
            child_waiting = waiting;
        }
    }
    child.unwrap()
}

/// Until `run` ends its turn: a delegated Planner idles as Waiting while it is alive and as Done once
/// restored without a keep-alive, and either is the end of the turn.
async fn through_idle(receiver: &mut EventReceiver, run: RunId) -> Vec<Event> {
    let mut events = Vec::new();
    loop {
        let event = receiver.recv().await.unwrap();
        let idle = matches!(
            &event.kind,
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to: AgentRunPhase::Waiting | AgentRunPhase::Done,
                ..
            }) if run_id == &run.to_string()
        );
        events.push(event);
        if idle {
            return events;
        }
    }
}
