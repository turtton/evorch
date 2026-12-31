//! A planned handoff of a Codex run whose state the previous build saved.
//!
//! `predecessor-codex-nullable-run/` holds the database of a run that `origin/main` 8b5ddf5f
//! carried to the point a planned restart is armed (it had sent a tool call and its ToolResult,
//! then a final answer), and the two HTTP bodies it sent. This build opens that database as it
//! is: the saved `ProviderInput` and the saved `ToolSnapshot` are never rebuilt here. The run is
//! adopted, restored and activated through the production path, which compares the saved tools
//! with this build's catalog.
use super::*;
use storage::recovery::restart::RestartMutation;

const RESTART: &str = "routed-wire";

fn fixture(name: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-codex-nullable-run")
        .join(name)
}

/// A column of the saved database, as the previous build's writer stored it.
fn stored(db: &std::path::Path, sql: &str) -> String {
    rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

fn mentions_the_mark(value: &Value) -> bool {
    value.to_string().contains("codex_nullable_closed_v1")
}

// Read the actual predecessor rows independently of any right to activate the run.
#[test]
fn previous_codex_sqlite_preserves_provider_input_result_and_tool_snapshot() {
    let sent: [Value; 2] =
        serde_json::from_slice(&std::fs::read(fixture("requests.json")).unwrap()).unwrap();
    let [first, last] = &sent;
    assert_append_only(Wire::Codex.protocol(), first, last).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("activation.db"),
        ..Default::default()
    };
    std::fs::copy(fixture("activation.sqlite"), &config.db_path).unwrap();
    let db = storage::Database::open(&config).unwrap();
    let tx = db.restart_transaction(RESTART).unwrap().unwrap();
    assert_eq!(tx.expected.len(), 1);
    let member = &tx.expected[0];
    let row = db.resume_intent(&member.run_id).unwrap().unwrap();
    assert_eq!(row.incarnation, member.incarnation);
    let intent: Value = serde_json::from_str(&row.payload).unwrap();
    let saved = &intent["provider_input"];
    assert!(!mentions_the_mark(saved));
    let input: runtime::quiesce::ProviderInput = serde_json::from_value(saved.clone()).unwrap();
    let tools = &saved["request"]["tools"];
    assert!(input.request.tools.len() > 10);
    assert_eq!(serde_json::to_value(&input.request.tools).unwrap(), *tools);
    assert_eq!(
        input.request.tools.len(),
        last["tools"].as_array().unwrap().len()
    );
    let messages = serde_json::to_value(&input.request.messages).unwrap();
    assert_eq!(messages, saved["request"]["messages"]);
    assert!(messages.as_array().unwrap().len() >= 3);
    assert!(messages.to_string().contains("tool_use"));
    let result = messages
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().unwrap())
        .find(|part| part["type"] == "tool_result")
        .unwrap();
    let output = last["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .unwrap();
    assert_eq!(result["tool_call_id"], output["call_id"]);
    assert_eq!(result["content"][0]["text"], output["output"]);
    assert!(output["output"].as_str().unwrap().contains("result-0"));

    let raw = stored(
        &config.db_path,
        &format!(
            "SELECT old_snapshot_json FROM restart_run_tools WHERE run_id = '{}' AND incarnation = '{}'",
            member.run_id, member.incarnation
        ),
    );
    let snapshot = db
        .restart_tool_snapshot(RESTART, &member.run_id, &member.incarnation)
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.stable_context.len(), 64);
    let decoded = serde_json::to_value(snapshot).unwrap();
    assert_eq!(decoded, serde_json::from_str::<Value>(&raw).unwrap());
    assert!(!mentions_the_mark(&decoded));
    assert_eq!(decoded["effective"], *tools);
}

// Given: the database a build without strict-compatible Codex schemas saved at Arm, and the
// two requests it sent
// When: this build adopts it, restores the run and sends the follow-up and one more request
// Then: the saved rows are read as they were written (history with its ToolResult, unmarked
// tools, the old snapshot); the boundary evidence's old side is that snapshot; the first request
// changes only the tool definitions the strict-compatible form changes; and the next request
// reuses the boundary request's whole prefix
#[tokio::test]
async fn a_planned_handoff_reads_the_run_the_previous_build_saved() {
    let sent: Vec<Value> =
        serde_json::from_slice(&std::fs::read(fixture("requests.json")).unwrap()).unwrap();
    assert_eq!(sent.len(), 2, "a tool call and the final answer");
    let (first, last) = (&sent[0], &sent[1]);
    let h = harness_with_catalog(
        Wire::Codex,
        MODEL,
        None,
        vec![text_response("followup"), text_response("reuse")],
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let mut current = settings(&h);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("activation.db"),
        ..Default::default()
    };
    std::fs::copy(fixture("activation.sqlite"), &config.db_path).unwrap();
    let storage = storage::Storage::open(config.clone()).unwrap();
    let db = storage::Database::open(&config).unwrap();

    // 1. Before anything of this build runs: what the previous build saved.
    let tx = db.restart_transaction(RESTART).unwrap().unwrap();
    assert_eq!(tx.expected.len(), 1);
    let (run_id, incarnation) = (
        tx.expected[0].run_id.clone(),
        tx.expected[0].incarnation.clone(),
    );
    let run: runtime::RunId = run_id.parse().unwrap();
    let payload = stored(
        &config.db_path,
        &format!("SELECT payload FROM resume_intents WHERE run_id = '{run_id}'"),
    );
    let intent: Value = serde_json::from_str(&payload).unwrap();
    let saved_input = &intent["provider_input"];
    let saved_tools = saved_input["request"]["tools"].as_array().unwrap();
    assert!(saved_tools.len() > 10);
    assert!(
        !mentions_the_mark(saved_input),
        "the previous build knew no Codex mark"
    );
    let saved_messages = saved_input["request"]["messages"].as_array().unwrap();
    assert!(
        saved_messages.len() >= 3,
        "the task, the tool call and its result"
    );
    let history = serde_json::to_string(saved_messages).unwrap();
    assert!(history.contains("tool_result") && history.contains("tool_use"));
    assert!(history.contains("result-0"), "the saved ToolResult");
    let snapshot_json = stored(
        &config.db_path,
        &format!(
            "SELECT old_snapshot_json FROM restart_run_tools WHERE run_id = '{run_id}' AND incarnation = '{incarnation}'"
        ),
    );
    let snapshot_value: Value = serde_json::from_str(&snapshot_json).unwrap();
    assert!(!mentions_the_mark(&snapshot_value));
    assert_eq!(
        snapshot_value["effective"].as_array().unwrap(),
        saved_tools,
        "the saved snapshot lists the saved input's tools"
    );
    let old_snapshot = db
        .restart_tool_snapshot(RESTART, &run_id, &incarnation)
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(&old_snapshot).unwrap(),
        snapshot_value,
        "read back as saved"
    );
    assert_eq!(old_snapshot.stable_context.len(), 64, "the old digest");
    assert_eq!(last["tools"].as_array().unwrap().len(), saved_tools.len());

    // 2. This build takes the run over.
    for models in current.model_tool_descriptions.values_mut() {
        for tools in models.values_mut() {
            for text in tools.values_mut() {
                *text = "Must not reselect during restart".into();
            }
        }
    }
    let (restarted, model, mut events) = process_with_prompts(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        successor_prompts(),
    );
    let proof = support::inherited_fixture_proof(&db, &storage.handle())
        .unwrap()
        .unwrap();
    restarted.adopt_restart_handoff(proof).unwrap();
    let tx = db.restart_transaction(RESTART).unwrap().unwrap();
    storage
        .handle()
        .mutate_restart(
            RESTART.into(),
            Some(tx.revision),
            RestartMutation::Ready { at_ms: 123 },
        )
        .unwrap();
    let ownership = h._directory.path().join("ownership");
    let leases =
        storage::shared_with_wait(&config.db_path, &ownership, std::time::Duration::ZERO).unwrap();
    let startup = leases
        .recovery_startup_complete(&config.db_path, &ownership)
        .unwrap();
    let plan = restarted.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 1, "{plan:?}");
    let mut paused = restarted
        .prepare_component(&plan.components[0], startup, &ownership)
        .unwrap();
    restarted
        .restore_relations_and_continuations(&mut paused)
        .unwrap();
    let authority = || CurrentRecoveryAuthority {
        members: BTreeMap::from([(
            run,
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )]),
    };
    // The core prepares the planned tool evidence at this point of startup, before the ACK.
    let models = restarted.pin_recovery_models(&authority());
    restarted
        .prepare_planned_component_tool_evidence(&paused, &authority(), &models)
        .unwrap();
    let (activated, publication) = {
        let reservation = restarted
            .reserve_automatic_activation(&paused.claim().manifest_id)
            .unwrap();
        restarted
            .activate_component(paused, authority(), reservation)
            .unwrap()
    };
    assert_eq!(activated, [run]);
    publication.release();
    let mut all_events = through_phase(&mut events, run, AgentRunPhase::Waiting).await;
    assert!(!model.route_pins(&run_id).is_empty());
    restarted
        .send_message(run, "Actual followup".into())
        .unwrap();
    all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    restarted
        .send_message(run, "After schema boundary".into())
        .unwrap();
    all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    restarted.cancel(run).unwrap();
    restarted.wait(run).await.unwrap();

    // 4. The requests this build sent, against the ones the previous build sent.
    let requests: Vec<Value> = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == h.wire.path())
        .map(|r| super::flat_tools_body(r.body))
        .collect();
    assert_eq!(requests.len(), 2, "the boundary request and the next one");
    let (boundary, next) = (&requests[0], &requests[1]);
    // The tool schema is the only thing the boundary changes: expected from the previous
    // build's own request, by the independent oracle.
    let mut expected_tools = super::nullable_oracle::sent_now_all(last["tools"].clone());
    // Rewritten later by the question-group change, proven by `ask_user_schema`.
    super::ask_user_schema::take_rewritten_wire(h.wire, &mut expected_tools);
    super::planner_delegate_description::take_rewritten_wire(&mut expected_tools);
    crate::module_fix_delegate_fixture::take_rewritten_wire(&mut expected_tools);
    assert_eq!(boundary["tools"], expected_tools);
    assert_ne!(boundary["tools"], last["tools"]);
    let names = |tools: &Value| {
        tools
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                let rewritten = t["name"].as_str().is_some_and(|n| {
                    super::ask_user_schema::CHANGED.contains(&n)
                        || n == super::evaluation_wait::WAIT
                });
                let description = if rewritten {
                    Value::Null
                } else {
                    t["description"].clone()
                };
                (t["name"].clone(), description)
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&boundary["tools"]), names(&last["tools"]));
    // History, ToolResults, instructions, settings and affinity are the ones already sent.
    let sent_history = last["input"].as_array().unwrap();
    assert_eq!(
        &boundary["input"].as_array().unwrap()[..sent_history.len()],
        sent_history
    );
    assert_eq!(
        &boundary["input"].as_array().unwrap()[..first["input"].as_array().unwrap().len()],
        first["input"].as_array().unwrap(),
        "the history of the first request is still the prefix"
    );
    let result = sent_history
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .expect("the ToolResult the previous build sent");
    assert!(boundary["input"].as_array().unwrap().contains(result));
    for key in [
        "model",
        "temperature",
        "max_tokens",
        "max_output_tokens",
        "tool_choice",
        "instructions",
        "reasoning",
        "service_tier",
        "prompt_cache_key",
    ] {
        assert_eq!(boundary[key], last[key], "changed {key}");
    }
    assert_system_kept(&requests);
    assert_append_only(h.wire.protocol(), boundary, next).unwrap();
    assert_eq!(boundary["tools"], next["tools"], "one tools-only boundary");
    // The input-derived mock: the next request reads the boundary request's whole input.
    let usage: Vec<_> = all_events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                input_tokens,
                cache_read_tokens,
                ..
            }) => Some((*input_tokens, *cache_read_tokens)),
            _ => None,
        })
        .collect();
    assert_eq!(usage.len(), 2);
    assert!(usage[0].0 > 0);
    assert_eq!(
        usage[1].1, usage[0].0,
        "the next request reuses the new prefix"
    );

    // 3. The boundary evidence, durably consumed once, holds the old snapshot as it was saved.
    let (evidence, consumed) = db
        .restart_tools_evidence(RESTART, &run_id, &incarnation)
        .unwrap()
        .unwrap();
    assert!(evidence.boundary && consumed);
    assert_eq!(
        evidence.old, old_snapshot,
        "the predecessor snapshot, whole"
    );
    assert_ne!(evidence.old_build, evidence.new_build);
    assert_ne!(
        evidence.old_catalog_fingerprint,
        evidence.new_catalog_fingerprint
    );
    assert_ne!(
        evidence.old_effective_fingerprint,
        evidence.new_effective_fingerprint
    );
    assert_eq!(evidence.old.stable_context, evidence.new.stable_context);
    assert!(!mentions_the_mark(
        &serde_json::to_value(&evidence.old).unwrap()
    ));
    // The comparison form of the new side is the old side with the independent projection.
    assert_eq!(evidence.old.effective.len(), evidence.new.effective.len());
    let mut changed = 0;
    for (old, new) in evidence.old.effective.iter().zip(&evidence.new.effective) {
        assert_eq!(old["name"], new["name"]);
        // Rewritten after this record by the question-group change: held to its fixed
        // definition (see `ask_user_schema`), not to this record.
        if let Some((description, parameters)) = old["name"].as_str().and_then(|name| {
            super::ask_user_schema::fixed_words(name)
                .or_else(|| super::evaluation_wait::fixed_words(name))
        }) {
            assert_eq!(new["description"], description, "{}", old["name"]);
            assert_eq!(new["input_schema"], parameters, "{}", old["name"]);
            continue;
        }
        assert_eq!(old["description"], new["description"]);
        assert_eq!(
            new["input_schema"],
            super::nullable_oracle::project(&old["input_schema"]),
            "{}",
            old["name"]
        );
        changed += usize::from(old != new);
    }
    assert!(changed > 5, "{changed} tools change");

    let diagnoses = support::agent_diagnoses(&all_events);
    support::assert_no_unexpected_input(&all_events);
    let boundary_diagnosis = diagnoses[0].as_ref().expect("diagnosed");
    assert_eq!(
        boundary_diagnosis.boundaries,
        [event_bus::CacheBoundary::HandoffTools],
        "the planned handoff is the boundary the request is explained by"
    );
    // The saved Responses scope names the endpoint of the mock the fixture was captured
    // against (a dynamic port), which this process cannot reproduce: the request is, for that
    // reason alone, not comparable with the saved one, so the classifier reports no change.
    assert_eq!(
        boundary_diagnosis.incomparable,
        [event_bus::CacheIncomparableReason::ResponsesScopeChanged]
    );
    assert!(boundary_diagnosis.unexplained.is_empty());
    let next_diagnosis = diagnoses[1].as_ref().expect("diagnosed");
    assert_eq!(
        next_diagnosis.outcome,
        event_bus::CacheInputOutcome::Stable,
        "{next_diagnosis:?}"
    );
}
