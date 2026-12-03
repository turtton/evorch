//! The real predecessor DBs are copied verbatim. No successor code constructs
//! their saved history, capture digests, ToolSpecs or independent HTTP records.
use super::*;
use providers::ToolSpec;
use std::path::{Path, PathBuf};
use storage::recovery::restart::RestartMutation;

const RESTART: &str = "routed-wire";
const WIRES: [Wire; 3] = [Wire::ChatCompletions, Wire::Responses, Wire::Codex];
const REMOVED: [&str; 3] = ["task_claim", "task_complete", "finding_append"];

fn fixture(wire: Wire, mode: &str, file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/recovery_activation_cache/predecessor-team-removal")
        .join(wire.provider_type())
        .join(mode)
        .join(file)
}

fn recorded(wire: Wire, mode: &str) -> Vec<Value> {
    serde_json::from_slice(&std::fs::read(fixture(wire, mode, "requests.json")).unwrap()).unwrap()
}

fn harness_for(wire: Wire, script: Vec<ScriptedResponse>) -> Harness {
    harness_with_wire(
        wire,
        script,
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    )
}

fn resume_config() -> RunConfig {
    RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    }
}

fn copy_db(h: &Harness, mode: &str) -> storage::StorageConfig {
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("team-removal.db"),
        ..Default::default()
    };
    std::fs::copy(fixture(h.wire, mode, "run.sqlite"), &config.db_path).unwrap();
    config
}

fn sql_value(path: &Path, sql: &str) -> String {
    rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

fn bodies(h: &Harness) -> Vec<Value> {
    h.mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == h.wire.path())
        .map(|r| r.body)
        .collect()
}

fn legacy_exchange(wire: Wire, request: &Value) -> (&str, Vec<&str>) {
    if matches!(wire, Wire::ChatCompletions) {
        let messages = request["messages"].as_array().unwrap();
        let call = messages
            .iter()
            .find_map(|m| {
                m["tool_calls"]
                    .as_array()?
                    .iter()
                    .find(|c| c["id"] == "legacy-delegate")
            })
            .unwrap();
        assert_eq!(call["function"]["name"], "delegate");
        let results = messages
            .iter()
            .filter(|m| m["role"] == "tool" && m["tool_call_id"] == "legacy-delegate")
            .map(|m| m["content"].as_str().unwrap())
            .collect();
        (call["function"]["arguments"].as_str().unwrap(), results)
    } else {
        let items = request["input"].as_array().unwrap();
        let call = items
            .iter()
            .find(|m| m["type"] == "function_call" && m["call_id"] == "legacy-delegate")
            .unwrap();
        assert_eq!(call["name"], "delegate");
        let results = items
            .iter()
            .filter(|m| m["type"] == "function_call_output" && m["call_id"] == "legacy-delegate")
            .map(|m| m["output"].as_str().unwrap())
            .collect();
        (call["arguments"].as_str().unwrap(), results)
    }
}

pub(super) fn without_retired_task(schema: &Value) -> Value {
    let mut expected = schema.clone();
    assert!(
        expected["properties"]
            .as_object_mut()
            .unwrap()
            .remove("task")
            .is_some()
    );
    expected
}

fn delegate_wire(wire: Wire, request: &mut Value) -> &mut Value {
    request["tools"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find_map(|tool| {
            let tool = if matches!(wire, Wire::ChatCompletions) {
                &mut tool["function"]
            } else {
                tool
            };
            (tool["name"] == "delegate").then_some(tool)
        })
        .unwrap()
}

fn assert_wire(h: &Harness, mode: &str, all_events: &[Event], run: RunId) {
    let old = recorded(h.wire, mode);
    assert_eq!(old.len(), 2);
    assert_append_only(h.wire.protocol(), &old[0], &old[1]).unwrap();
    let requests = bodies(h);
    let [boundary, next] = requests.as_slice() else {
        panic!(
            "{} {mode}: expected two requests, got {}",
            h.wire.path(),
            requests.len()
        )
    };
    let (arguments, results) = legacy_exchange(h.wire, &old[1]);
    let parsed: Value = serde_json::from_str(arguments).unwrap();
    assert_eq!(parsed.get("task"), Some(&Value::Null));
    assert_eq!(results.len(), 1);
    for request in &requests {
        let (new_arguments, new_results) = legacy_exchange(h.wire, request);
        assert_eq!(arguments.as_bytes(), new_arguments.as_bytes());
        assert_eq!(
            results.iter().map(|r| r.as_bytes()).collect::<Vec<_>>(),
            new_results.iter().map(|r| r.as_bytes()).collect::<Vec<_>>()
        );
    }
    let mut expected_prefix = old[1].clone();
    let schema = &mut delegate_wire(h.wire, &mut expected_prefix)["parameters"];
    assert!(
        schema["properties"]
            .as_object_mut()
            .unwrap()
            .remove("task")
            .is_some()
    );
    let required = schema["required"].as_array_mut().unwrap();
    let old_count = required.len();
    required.retain(|field| field != "task");
    assert_eq!(
        old_count - required.len(),
        usize::from(matches!(h.wire, Wire::Codex))
    );
    assert_eq!(expected_prefix["tools"], boundary["tools"]);
    assert_eq!(boundary["tools"], next["tools"]);
    let history = if matches!(h.wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    };
    let prefix_len = expected_prefix[history].as_array().unwrap().len();
    // Exact independent comparison: no normalization of request metadata or history.
    for request in &requests {
        let mut sent = request.clone();
        sent[history].as_array_mut().unwrap().truncate(prefix_len);
        assert_eq!(
            serde_json::to_vec(&sent).unwrap(),
            serde_json::to_vec(&expected_prefix).unwrap()
        );
    }
    assert_append_only(h.wire.protocol(), boundary, next).unwrap();
    let usage = completed_requests(all_events, run);
    assert_eq!(usage.len(), 2);
    assert!(usage[0].0 > 0);
    assert_eq!(
        usage[1].1, usage[0].0,
        "next request must reuse the new prefix"
    );
    assert_eq!(h.mock.remaining_scripts(), 0);
}

#[tokio::test]
async fn previous_build_snapshot_migrates_and_resumes_with_only_the_delegate_schema_changed() {
    for wire in WIRES {
        let h = harness_for(
            wire,
            vec![text_response("boundary"), text_response("reuse")],
        );
        let config = copy_db(&h, "snapshot");
        let run: RunId = sql_value(
            &config.db_path,
            "SELECT run_id FROM run_contexts WHERE role='Orchestrator'",
        )
        .parse()
        .unwrap();
        let raw = sql_value(&config.db_path, "SELECT config_json FROM run_contexts");
        let value: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value.get("renewable_team"), Some(&Value::Null));
        let old_tools = sql_value(
            &config.db_path,
            "SELECT json_extract(payload, '$.provider_input.request.tools') FROM resume_intents",
        );
        let old_tools: Vec<ToolSpec> = serde_json::from_str(&old_tools).unwrap();
        assert_eq!(
            wait_schema::wire_tools(wire, &old_tools),
            recorded(wire, "snapshot")[1]["tools"]
        );
        let storage = storage::Storage::open(config.clone()).unwrap();
        let db = storage::Database::open(&config).unwrap();
        assert!(
            db.restart_transactions().unwrap().is_empty(),
            "snapshot path, not handoff"
        );
        assert_eq!(
            sql_value(
                &config.db_path,
                "SELECT CAST(count(*) AS TEXT) FROM sqlite_schema WHERE tbl_name='team_ledger'"
            ),
            "0"
        );
        let (runtime, _, mut events) =
            successor_process_with_read(&h, &settings(&h), &storage, &config, Arc::new(BulkRead));
        runtime.resume_chat(run, resume_config()).unwrap();
        let mut all_events = through_phase(&mut events, run, AgentRunPhase::Waiting).await;
        runtime
            .send_message(run, "continue the saved conversation".into())
            .unwrap();
        all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
        runtime
            .send_message(run, "after the schema boundary".into())
            .unwrap();
        all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
        assert_wire(&h, "snapshot", &all_events, run);
        runtime.cancel(run).unwrap();
        runtime.wait(run).await.unwrap();
        let saved = db.run_context(&run.to_string()).unwrap().unwrap();
        let written: Value = serde_json::from_str(&saved.config_json).unwrap();
        assert!(written.get("renewable_team").is_none());
    }
}

#[tokio::test]
async fn protocol_matched_planned_capture_accepts_the_old_null_recipe_and_consumes_tools_once() {
    for wire in WIRES {
        let h = harness_for(
            wire,
            vec![text_response("boundary"), text_response("reuse")],
        );
        let config = copy_db(&h, "planned");
        let captured = sql_value(&config.db_path, "SELECT record_json FROM recovery_members");
        let captured: Value = serde_json::from_str(&captured).unwrap();
        assert_eq!(captured["recipe"].get("team"), Some(&Value::Null));
        let storage = storage::Storage::open(config.clone()).unwrap();
        let db = storage::Database::open(&config).unwrap();
        let tx = db.restart_transaction(RESTART).unwrap().unwrap();
        let [member] = tx.expected.as_slice() else {
            panic!("one captured root")
        };
        let run: RunId = member.run_id.parse().unwrap();
        let evidence = || {
            db.restart_tools_evidence(RESTART, &member.run_id, &member.incarnation)
                .unwrap()
                .unwrap()
        };
        let old_snapshot = db
            .restart_tool_snapshot(RESTART, &member.run_id, &member.incarnation)
            .unwrap()
            .unwrap();
        let (runtime, _, mut events) =
            successor_process_with_read(&h, &settings(&h), &storage, &config, Arc::new(BulkRead));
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
                RestartMutation::Ready { at_ms: 123 },
            )
            .unwrap();
        let ownership = h._directory.path().join("ownership");
        let leases =
            storage::shared_with_wait(&config.db_path, &ownership, std::time::Duration::ZERO)
                .unwrap();
        let startup = leases
            .recovery_startup_complete(&config.db_path, &ownership)
            .unwrap();
        let plan = runtime.recovery_plan().unwrap();
        assert_eq!(plan.components.len(), 1, "{plan:?}");
        let mut paused = runtime
            .prepare_component(&plan.components[0], startup, &ownership)
            .unwrap();
        runtime
            .restore_relations_and_continuations(&mut paused)
            .unwrap();
        let authority = CurrentRecoveryAuthority {
            members: BTreeMap::from([(run, resume_config())]),
        };
        let models = runtime.pin_recovery_models(&authority);
        runtime
            .prepare_planned_component_tool_evidence(&paused, &authority, &models)
            .unwrap();
        let (prepared, consumed) = evidence();
        assert!(
            prepared.boundary && consumed,
            "{}: old effective {}, new effective {}, boundary {}, consumed {consumed}",
            h.wire.path(),
            prepared.old_effective_fingerprint,
            prepared.new_effective_fingerprint,
            prepared.boundary
        );
        assert_eq!(prepared.old, old_snapshot);
        assert_eq!(prepared.old_build, tx.metadata.old_build);
        assert_eq!(
            prepared.new_build,
            tx.metadata.planned_target().unwrap().successor_build
        );
        assert_ne!(prepared.old_build, prepared.new_build);
        assert_ne!(
            prepared.old_catalog_fingerprint,
            prepared.new_catalog_fingerprint
        );
        assert_ne!(
            prepared.old_effective_fingerprint,
            prepared.new_effective_fingerprint
        );
        assert_eq!(prepared.old.stable_context, prepared.new.stable_context);
        let reservation = runtime
            .reserve_automatic_activation(&paused.claim().manifest_id)
            .unwrap();
        let (activated, publication) = runtime
            .activate_component(paused, authority, reservation)
            .unwrap();
        assert_eq!(activated, [run]);
        publication.release();
        let mut all_events = through_phase(&mut events, run, AgentRunPhase::Waiting).await;
        runtime
            .send_message(run, "consume the planned tools boundary".into())
            .unwrap();
        all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
        assert_eq!(evidence(), (prepared.clone(), true));
        runtime
            .send_message(run, "reuse the new prefix".into())
            .unwrap();
        all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
        assert_eq!(evidence(), (prepared, true));
        assert_wire(&h, "planned", &all_events, run);
        let diagnoses = support::agent_diagnoses(&all_events);
        assert_eq!(
            diagnoses[0].as_ref().unwrap().boundaries,
            [event_bus::CacheBoundary::HandoffTools]
        );
        assert!(diagnoses[1].as_ref().unwrap().boundaries.is_empty());
        support::assert_no_unexpected_input(&all_events);
        runtime.cancel(run).unwrap();
        runtime.wait(run).await.unwrap();
    }
}

#[tokio::test]
async fn previous_team_runs_are_refused_and_old_tools_are_not_offered_or_executable() {
    let wire = Wire::ChatCompletions;
    let retired = recorded(wire, "team");
    let [coordinator, worker] = retired.as_slice() else {
        panic!("both old Team roles")
    };
    let mut coordinator = coordinator.clone();
    let old_delegate = delegate_wire(wire, &mut coordinator);
    let (normal_description, _) = old_delegate["description"]
        .as_str()
        .unwrap()
        .split_once(" In team mode ")
        .expect("old coordinator guidance");
    old_delegate["description"] = json!(normal_description);
    old_delegate["parameters"] = without_retired_task(&old_delegate["parameters"]);
    let catalog = |request: &Value| {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let old_worker = catalog(worker);
    for name in REMOVED {
        assert!(old_worker.iter().any(|tool| tool == name));
    }
    let h = harness_for(wire, [
        call("retired-null", "delegate", json!({"target":{"role":"worker"},"prompt":"no spawn","task":null})),
        call("retired-object", "delegate", json!({"target":{"role":"worker"},"prompt":"no spawn","task":{"id":"old", "paths":[]}})),
        text_response("coordinator done"),
    ].into_iter().chain(REMOVED.into_iter().map(|name| call(name, name, json!({"task_id":"old","generation":1,"content":"old","evidence":"test"})))).chain([text_response("worker done")]).collect());
    let config = copy_db(&h, "team");
    let storage = storage::Storage::open(config.clone()).unwrap();
    let (runtime, _, _) =
        process_with_read(&h, &settings(&h), &storage, &config, Arc::new(BulkRead));
    for (role, expected) in [
        ("Orchestrator", "Team runs cannot be restored"),
        ("Worker", "team_task"),
    ] {
        let id: RunId = sql_value(
            &config.db_path,
            &format!("SELECT run_id FROM run_contexts WHERE role='{role}'"),
        )
        .parse()
        .unwrap();
        let error = runtime
            .resume_chat(id, resume_config())
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{role}: {error}");
    }
    assert!(runtime.list_agents().is_empty());
    assert!(bodies(&h).is_empty());
    let root = runtime.delegate_background(
        Role::Orchestrator,
        "check catalog".into(),
        RunConfig::default(),
    );
    assert_eq!(runtime.wait(root).await.unwrap(), AgentRunPhase::Done);
    let child = runtime
        .delegate_background_as_child(root, Role::Worker, "check catalog", RunConfig::default())
        .unwrap();
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    assert_eq!(
        runtime.list_agents().len(),
        2,
        "new delegate calls with task must not spawn"
    );
    let new = bodies(&h);
    assert_eq!(coordinator["tools"], new[0]["tools"]);
    let new_worker = catalog(&new[3]);
    assert_eq!(
        old_worker
            .iter()
            .filter(|n| !REMOVED.contains(&n.as_str()))
            .cloned()
            .collect::<Vec<_>>(),
        new_worker
    );
    let tool_result = |body: &Value, id: &str| {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == id)
            .unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    for id in ["retired-null", "retired-object"] {
        let failure = tool_result(&new[2], id);
        assert!(failure.contains("unknown field `task`"), "{failure}");
    }
    for name in REMOVED {
        let failure = tool_result(new.last().unwrap(), name);
        let expected = runtime::ExecutionPolicy::for_role(Role::Worker)
            .authorize(name)
            .unwrap_err()
            .to_string();
        assert_eq!(failure, expected, "no Team-specific dispatch for {name}");
    }
}
