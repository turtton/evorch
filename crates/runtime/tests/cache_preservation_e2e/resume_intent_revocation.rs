use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

const CHILD: &str = "EVORCH_RESUME_INTENT_REVOCATION_CHILD";

async fn through_phase(
    receiver: &mut EventReceiver,
    run: RunId,
    phase: AgentRunPhase,
) -> Vec<Event> {
    let mut events = Vec::new();
    loop {
        let event = receiver.recv().await.expect("lifecycle event available");
        let reached = match &event.kind {
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. })
                if run_id == &run.to_string() =>
            {
                assert!(
                    !matches!(
                        to,
                        AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                    ) || *to == phase,
                    "run terminated before expected lifecycle signal"
                );
                *to == phase
            }
            _ => false,
        };
        events.push(event);
        if reached {
            return events;
        }
    }
}

#[derive(Default)]
struct Effect(AtomicUsize);

#[async_trait::async_trait]
impl Tool for Effect {
    fn name(&self) -> &'static str {
        "grep"
    }

    fn schema(&self) -> Value {
        json!({"type": "object"})
    }

    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }

    async fn execute(&self, _: Value) -> Result<ToolResult, ToolError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(ToolResult::success("effect recorded"))
    }
}

// Hold the second inference response after the clean first tool round. Replace
// the exact input on disk with a legacy canonical call, without ever sending its
// argument. The next live write must recheck the same-incarnation old row.
struct LegacyRowGate(mock_openai::ResponseGate);

impl Drop for LegacyRowGate {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl LegacyRowGate {
    async fn seed(
        self,
        arrived: std::sync::mpsc::Receiver<()>,
        config: &storage::StorageConfig,
        run: RunId,
        sample: &str,
    ) {
        tokio::task::spawn_blocking(move || arrived.recv().expect("second request sent"))
            .await
            .expect("gate observer joins");
        let conn = rusqlite::Connection::open(&config.db_path).unwrap();
        let block = json!({"role":"assistant", "content":[{
            "type":"tool_use", "id":"legacy-call", "name":"read", "input":{"fixture":sample}
        }]});
        let updated = conn
            .execute(
                "UPDATE resume_intents SET payload=json_insert(payload,
                 '$.provider_input.request.messages[#]', json(?1))
             WHERE run_id=?2 AND json_type(payload, '$.provider_input.request.messages')='array'",
                rusqlite::params![block.to_string(), run.to_string()],
            )
            .expect("legacy row seeded");
        assert_eq!(
            updated, 1,
            "first request persisted before the second response"
        );
        let db = storage::Database::open(config).unwrap();
        let row = db.resume_intent(&run.to_string()).unwrap().unwrap();
        assert!(
            !storage::resume_intent::validate_replay(&row).unwrap(),
            "legacy row is rejected by current storage guard"
        );
        // Drop releases the gate only after the row has been validated.
    }
}

#[test]
fn rejects_exact_replay_without_interrupting_the_live_prefix() {
    let sample = ["fixture", "observed", "in", "provider", "history"].join("-");
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "resume_intent_revocation::rejects_exact_replay_without_interrupting_the_live_prefix",
            ])
            .env(CHILD, "1")
            .env("GH_TOKEN", &sample)
            .status()
            .expect("test child starts");
        assert!(status.success(), "test child failed");
        return;
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime starts")
        .block_on(live(sample));
}

async fn live(sample: String) {
    let (gate, arrived) = mock_openai::ResponseGate::new();
    let effect = Arc::new(Effect::default());
    let mut harness = harness_with_tools(
        vec![
            ScriptedResponse::tool_call(
                "first",
                MODEL,
                0,
                "first-call",
                "read",
                [json!({"index": 2}).to_string()],
            ),
            ScriptedResponse::tool_call("second", MODEL, 0, "second-call", "grep", ["{}"])
                .with_gate(gate.clone()),
            text_response("done"),
        ],
        1_000_000,
        Arc::new(BulkRead),
        vec![effect.clone()],
    );
    let legacy = LegacyRowGate(gate);
    let config = storage::StorageConfig {
        db_path: harness._directory.path().join("resume-intent.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).expect("test writer opens");
    harness.runtime = harness
        .runtime
        .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
    let run = harness
        .runtime
        .delegate_chat(
            "revoke",
            Role::Worker,
            "Check the result.".into(),
            RunConfig::default(),
        )
        .expect("run starts");
    legacy.seed(arrived, &config, run, &sample).await;
    let mut events = Vec::new();
    loop {
        let event = harness.receiver.recv().await.expect("lifecycle event");
        let terminal = match &event.kind {
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. })
                if run_id == &run.to_string()
                    && matches!(
                        to,
                        AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                    ) =>
            {
                Some(*to)
            }
            _ => None,
        };
        events.push(event);
        if let Some(phase) = terminal {
            assert!(
                phase == AgentRunPhase::Done,
                "live run terminated before completing the next tool round"
            );
            break;
        }
    }
    assert!(
        effect.0.load(Ordering::Relaxed) == 1,
        "next tool executed exactly once"
    );
    let db = storage::Database::open(&config).expect("test database reopens");
    let record = db.resume_intent(&run.to_string()).unwrap().unwrap();
    let value: Value = serde_json::from_str(&record.payload).expect("intent decodes");
    assert!(
        !record.payload.contains(&sample),
        "intent must not store sample"
    );
    assert!(
        value["replay_secret_detected"].as_bool() == Some(true),
        "revocation survives retirement"
    );
    assert!(value["provider_input"].is_null(), "replay input removed");
    assert!(
        !matches!(
            harness.runtime.quiesce_state(),
            runtime::quiesce::QuiesceState::Failed { .. }
        ),
        "revocation is not a storage failure"
    );
    let revision = db.resume_intent_revision(&run.to_string()).unwrap();
    let result = harness.runtime.resume_chat(run, RunConfig::default());
    assert!(
        matches!(
            result,
            Err(runtime::RuntimeError::RunRestoreFailed {
                reason: runtime::RunRestoreFailure::ReplaySecretDetected,
                ..
            })
        ),
        "explicit Continue is refused with a typed reason"
    );
    assert!(
        matches!(
            harness
                .runtime
                .continue_goal(run, "Actual followup".into(), RunConfig::default()),
            Err(runtime::RuntimeError::RunRestoreFailed {
                reason: runtime::RunRestoreFailure::ReplaySecretDetected,
                ..
            })
        ),
        "Followup also refuses the retired incarnation"
    );
    assert!(
        matches!(
            harness.runtime.delegate_chat(
                "revoke",
                Role::Worker,
                "Actual new submission".into(),
                RunConfig::default()
            ),
            Err(runtime::RuntimeError::RunRestoreFailed {
                reason: runtime::RunRestoreFailure::ReplaySecretDetected,
                ..
            })
        ),
        "same-thread delegation cannot manufacture a redacted history boundary"
    );
    assert!(
        db.resume_intent_revision(&run.to_string()).unwrap() == revision,
        "Continue did not change the row"
    );
    assert!(
        db.resume_intent(&run.to_string()).unwrap().as_ref() == Some(&record),
        "Continue did not change evidence"
    );
    let requests = chat_requests(&harness);
    assert!(requests.len() == 3, "expected three generation requests");
    assert!(
        requests
            .iter()
            .all(|request| !request.to_string().contains(&sample)),
        "only the test database receives the legacy sample"
    );
    assert!(
        assert_append_only(CacheProtocol::OpenAi, &requests[1], &requests[2]).is_ok(),
        "wire prefix and affinity unchanged"
    );
    // Check the input-derived cache independently from the wire comparator.
    let usage: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                input_tokens,
                cache_read_tokens,
                run_id: Some(id),
                ..
            }) if id == &run.to_string() => Some((*input_tokens, *cache_read_tokens)),
            _ => None,
        })
        .collect();
    assert!(usage.len() == 3, "observed all provider completions");
    assert!(
        usage[2].1 >= usage[1].0 && usage[1].0 > 0,
        "input-derived cache reuses the previous prefix"
    );
}

#[test]
fn failed_activity_ack_cannot_dispatch_after_replay_revocation() {
    const MODE: &str = "EVORCH_REPLAY_ACTIVITY_FAILURE";
    let sample = ["fixture", "activity", "write", "failure", "only"].join("-");
    if std::env::var_os(MODE).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "resume_intent_revocation::failed_activity_ack_cannot_dispatch_after_replay_revocation"])
            .env(MODE, "1").env("GH_TOKEN", &sample).status().expect("test child starts");
        assert!(status.success(), "test child failed");
        return;
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime starts")
        .block_on(async {
            let (gate, arrived) = mock_openai::ResponseGate::new();
            let effect = Arc::new(Effect::default());
            let mut h = harness_with_tools(
                vec![
                    ScriptedResponse::tool_call(
                        "observe",
                        MODEL,
                        0,
                        "observe-call",
                        "read",
                        [json!({"index":2}).to_string()],
                    ),
                    ScriptedResponse::tool_call("effect", MODEL, 0, "effect-call", "grep", ["{}"])
                        .with_gate(gate.clone()),
                ],
                1_000_000,
                Arc::new(BulkRead),
                vec![effect.clone()],
            );
            let legacy = LegacyRowGate(gate);
            let config = storage::StorageConfig {
                db_path: h._directory.path().join("activity-failure.db"),
                ..Default::default()
            };
            let storage = storage::Storage::open(config.clone()).expect("writer opens");
            let conn = rusqlite::Connection::open(&config.db_path).expect("fault database opens");
            conn.execute_batch(
                "CREATE TRIGGER reject_activity_ack BEFORE UPDATE ON resume_intents
                 WHEN json_extract(NEW.payload, '$.replay_secret_detected')=1
                  AND json_extract(NEW.payload, '$.active')=1
                  AND json_extract(NEW.payload, '$.wait.activity')='Tools'
                 BEGIN SELECT RAISE(ABORT, 'activity ACK rejected'); END;",
            )
            .expect("deterministic write fault installed");
            h.runtime = h.runtime.with_run_store(
                runtime::RunStore::open(&config, storage.handle()).expect("store attaches"),
            );
            let run = h
                .runtime
                .delegate_chat(
                    "fault",
                    Role::Worker,
                    "Execute once.".into(),
                    RunConfig::default(),
                )
                .expect("run starts");
            legacy.seed(arrived, &config, run, &sample).await;
            through_phase(&mut h.receiver, run, AgentRunPhase::Error).await;
            h.runtime.wait(run).await.expect("failed run finalizes");
            assert!(
                effect.0.load(Ordering::Relaxed) == 0,
                "unacknowledged update cannot dispatch"
            );
            assert!(
                chat_requests(&h).len() == 2,
                "failed run sends no following request"
            );
        });
}

#[test]
fn planned_restart_finishes_only_the_revoked_run_and_cancel_keeps_healthy_cache() {
    const MODE: &str = "EVORCH_REVOKED_RESTART_CHILD";
    let sample = ["fixture", "observed", "in", "provider", "history"].join("-");
    if std::env::var_os(MODE).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "resume_intent_revocation::planned_restart_finishes_only_the_revoked_run_and_cancel_keeps_healthy_cache"])
            .env(MODE, "1").env("GH_TOKEN", &sample).status().expect("test child starts");
        assert!(status.success(), "test child failed");
        return;
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime starts")
        .block_on(restart(sample));
}

async fn restart(sample: String) {
    use runtime::quiesce::{RecoveryRecipe, ResumePolicy};
    use std::collections::BTreeMap;
    let (gate, arrived) = mock_openai::ResponseGate::new();
    let effect = Arc::new(Effect::default());
    let mut h = harness_with_tools(
        vec![
            ScriptedResponse::tool_call(
                "first",
                MODEL,
                0,
                "first-call",
                "read",
                [json!({"index": 2}).to_string()],
            ),
            ScriptedResponse::tool_call("second", MODEL, 0, "second-call", "grep", ["{}"])
                .with_gate(gate.clone()),
            text_response("affected waiting"),
            read_response(3),
            text_response("healthy waiting"),
            text_response("healthy continued"),
        ],
        1_000_000,
        Arc::new(BulkRead),
        vec![effect.clone()],
    );
    let legacy = LegacyRowGate(gate);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("restart-revocation.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).expect("writer opens");
    h.runtime = h
        .runtime
        .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
    let authority = RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let affected = h
        .runtime
        .delegate_chat(
            "affected",
            Role::Worker,
            "Check once.".into(),
            authority.clone(),
        )
        .expect("affected starts");
    legacy.seed(arrived, &config, affected, &sample).await;
    let mut events = through_phase(&mut h.receiver, affected, AgentRunPhase::Waiting).await;
    let healthy = h
        .runtime
        .delegate_chat(
            "healthy",
            Role::Worker,
            "Continue independently.".into(),
            authority.clone(),
        )
        .expect("healthy starts");
    events.extend(through_phase(&mut h.receiver, healthy, AgentRunPhase::Waiting).await);
    let db = storage::Database::open(&config).expect("reader opens");
    let before = db.resume_intent(&affected.to_string()).unwrap().unwrap();
    let value: Value = serde_json::from_str(&before.payload).unwrap();
    assert!(
        value["active"].as_bool() == Some(true)
            && value["replay_secret_detected"].as_bool() == Some(true),
        "revoked live run remains registered"
    );
    let recipes = [affected, healthy]
        .into_iter()
        .map(|run| {
            (
                run,
                RecoveryRecipe {
                    settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                    policy: ResumePolicy::CoreOwned,
                    goal_id: None,
                    team: None,
                    lane: None,
                    descriptor: None,
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    let attempt = h
        .runtime
        .begin_planned_restart_quiesce(&recipes)
        .expect("planned restart accepts revoked run");
    h.runtime
        .wait_quiesced()
        .await
        .expect("real safe points settle");
    h.runtime
        .wait(affected)
        .await
        .expect("affected finalization completes");
    events.extend(through_phase(&mut h.receiver, affected, AgentRunPhase::Error).await);
    assert!(events.iter().any(|event| matches!(&event.kind,
        EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to: AgentRunPhase::Error, reason: Some(reason), .. })
            if run_id == &affected.to_string() && reason == storage::resume_intent::REPLAY_SECRET_REASON
    )), "restart publishes existing Error with fixed reason");
    let fence = h
        .runtime
        .fence_dispatch_restart()
        .await
        .expect("terminal dispatch drains");
    h.runtime
        .drain_dispatch_tails(&fence)
        .await
        .expect("drain completes");
    assert!(
        chat_requests(&h).len() == 5,
        "no replay request before cancellation"
    );
    h.runtime
        .cancel_restart_quiesce(&attempt)
        .expect("restart cancels");
    assert!(
        matches!(
            h.runtime.resume_chat(affected, authority.clone()),
            Err(runtime::RuntimeError::RunRestoreFailed {
                reason: runtime::RunRestoreFailure::ReplaySecretDetected,
                ..
            })
        ),
        "cancellation never revives terminal revoked run"
    );
    h.runtime
        .send_message(healthy, "Continue healthy run.".into())
        .expect("healthy inbox remains live");
    events.extend(through_phase(&mut h.receiver, healthy, AgentRunPhase::Waiting).await);
    let requests = chat_requests(&h);
    assert!(requests.len() == 6, "healthy suffix runs exactly once");
    assert!(
        assert_append_only(CacheProtocol::OpenAi, &requests[4], &requests[5]).is_ok(),
        "healthy wire prefix and affinity are retained"
    );
    let usage: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                input_tokens,
                cache_read_tokens,
                run_id: Some(id),
                ..
            }) if id == &healthy.to_string() => Some((*input_tokens, *cache_read_tokens)),
            _ => None,
        })
        .collect();
    assert!(
        usage.len() == 3 && usage[2].1 >= usage[1].0 && usage[1].0 > 0,
        "healthy input-derived cache reuses its prefix"
    );
    assert!(
        effect.0.load(Ordering::Relaxed) == 1,
        "affected effect was not repeated"
    );
    h.runtime
        .stop(healthy, runtime::StopScope::SelfOnly)
        .expect("healthy stops");
    h.runtime.wait(healthy).await.expect("healthy finalizes");
}

#[test]
fn current_guard_blocks_old_rows_before_adoption_and_healthy_recovery_reuses_cache() {
    const MODE: &str = "EVORCH_OLD_REPLAY_GUARD_STAGE";
    const ROOT: &str = "EVORCH_OLD_REPLAY_GUARD_ROOT";
    const RELATION: &str = "EVORCH_OLD_REPLAY_RELATION";
    const NAME: &str = "resume_intent_revocation::current_guard_blocks_old_rows_before_adoption_and_healthy_recovery_reuses_cache";
    let sample = ["fixture", "guard", "new", "process", "only"].join("-");
    let Some(stage) = std::env::var_os(MODE) else {
        let directory = tempfile::tempdir().expect("isolated test directory");
        for relation in ["independent", "parent-rejected", "child-rejected"] {
            let directory = directory.path().join(relation);
            std::fs::create_dir(&directory).expect("scenario directory created");
            for stage in ["seed", "read"] {
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args(["--exact", NAME])
                    .env(MODE, stage)
                    .env(ROOT, &directory)
                    .env(RELATION, relation);
                if stage == "seed" {
                    child.env_remove("GH_TOKEN");
                } else {
                    child.env("GH_TOKEN", &sample);
                }
                assert!(
                    child.status().expect("test child starts").success(),
                    "test child failed"
                );
            }
        }
        return;
    };
    let root = std::path::PathBuf::from(std::env::var_os(ROOT).unwrap());
    let relation = std::env::var(RELATION).expect("scenario relation");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime starts")
        .block_on(old_guard_stage(root, stage == "seed", sample, relation));
}

async fn old_guard_stage(root: std::path::PathBuf, seed: bool, sample: String, relation: String) {
    use runtime::quiesce::{RecoveryRecipe, ResumePolicy};
    use std::collections::BTreeMap;
    let script = if seed {
        let mut script = vec![
            ScriptedResponse::tool_call(
                "old",
                MODEL,
                0,
                "old-call",
                "read",
                [json!({"index": 2, "fixture": sample}).to_string()],
            ),
            text_response("affected waiting"),
            read_response(4),
            text_response("healthy waiting"),
        ];
        if relation == "child-rejected" {
            script.rotate_left(2);
        }
        script
    } else {
        vec![read_response(6), text_response("healthy recovered")]
    };
    let h = harness_with_tools(script, 1_000_000, Arc::new(BulkRead), vec![]);
    let settings = super::recovery_activation_cache::settings(&h);
    let config = storage::StorageConfig {
        db_path: root.join("old.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).expect("writer opens");
    let (runtime, _, mut receiver) = super::recovery_activation_cache::process_with_read(
        &h,
        &settings,
        &storage,
        &config,
        Arc::new(BulkRead),
    );
    let authority = RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    if seed {
        let first = runtime
            .delegate_chat(
                "old-root",
                Role::Worker,
                "Root task.".into(),
                authority.clone(),
            )
            .expect("old root starts");
        through_phase(&mut receiver, first, AgentRunPhase::Waiting).await;
        let second = if relation == "independent" {
            runtime
                .delegate_chat(
                    "old-second",
                    Role::Worker,
                    "Independent task.".into(),
                    authority.clone(),
                )
                .expect("old independent starts")
        } else {
            runtime
                .delegate_background_as_child(first, Role::Worker, "Child task.", authority.clone())
                .expect("old child starts")
        };
        through_phase(&mut receiver, second, AgentRunPhase::Waiting).await;
        let (affected, healthy) = if relation == "child-rejected" {
            (second, first)
        } else {
            (first, second)
        };
        let recipes = [affected, healthy]
            .into_iter()
            .map(|run| {
                (
                    run,
                    RecoveryRecipe {
                        settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE
                            .into(),
                        policy: ResumePolicy::CoreOwned,
                        goal_id: None,
                        team: None,
                        lane: None,
                        descriptor: None,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        runtime.request_quiesce();
        runtime
            .wait_quiesced()
            .await
            .expect("old safe points settle");
        let fence = runtime
            .fence_dispatch_restart()
            .await
            .expect("old dispatch drains");
        runtime
            .drain_dispatch_tails(&fence)
            .await
            .expect("old tails settle");
        let records = runtime
            .capture_recovery_records(&fence, &recipes)
            .expect("old cut captured");
        runtime
            .save_recovery_graph("old-guard", &records)
            .expect("old graph committed");
        let old_db = storage::Database::open(&config).expect("old proof reader");
        assert!(
            support::inherited_fixture_proof(&old_db, &storage.handle())
                .expect("old handoff prepared")
                .is_some(),
            "old process arms its own handoff"
        );
        let requests = chat_requests(&h);
        let healthy_wire = if relation == "child-rejected" { 1 } else { 3 };
        assert!(
            requests.len() == 4 && !requests[healthy_wire].to_string().contains(&sample),
            "healthy wire contains no sample"
        );
        std::fs::write(
            root.join("healthy-wire.json"),
            requests[healthy_wire].to_string(),
        )
        .expect("safe wire recorded");
        std::fs::write(
            root.join("identities.json"),
            json!([affected, healthy]).to_string(),
        )
        .expect("identities recorded");
        storage.handle().barrier().expect("old writer acknowledged");
        // Preserve the acknowledged crash image without running teardown.
        // Fixture directories do not contain that image and need not survive.
        drop(h);
        std::process::exit(0);
    }
    let ids: Vec<runtime::RunId> =
        serde_json::from_slice(&std::fs::read(root.join("identities.json")).unwrap()).unwrap();
    let (affected, healthy) = (ids[0], ids[1]);
    let db = storage::Database::open(&config).expect("reader opens");
    let proof = support::inherited_fixture_proof(&db, &storage.handle())
        .expect("original handoff readback")
        .expect("inherited planned proof");
    runtime
        .adopt_restart_handoff(proof)
        .expect("planned successor adopts original handoff");
    let original = db.resume_intent(&affected.to_string()).unwrap().unwrap();
    assert!(
        !storage::resume_intent::validate_replay(&original).unwrap(),
        "current guard rejects complete old payload"
    );
    let ownership = root.join("ownership");
    let leases = storage::shared_with_wait(&config.db_path, &ownership, std::time::Duration::ZERO)
        .expect("shared ownership acquired");
    let startup = leases
        .recovery_startup_complete(&config.db_path, &ownership)
        .expect("startup proof");
    let plan = runtime.recovery_plan().expect("read-only plan");
    let rejected = plan
        .components
        .iter()
        .find(|c| c.runs.contains(&affected))
        .expect("affected component");
    let paused = runtime
        .prepare_component(rejected, startup.try_clone().unwrap(), &ownership)
        .expect("reject old member durably");
    let released = matches!(
        paused.claim().state,
        runtime::quiesce::RecoveryClaimState::Released { .. }
    );
    assert!(
        released == (relation == "independent"),
        "only all-rejected component is Released"
    );
    assert!(
        chat_requests(&h).is_empty(),
        "rejected member sent no request"
    );
    if released {
        through_phase(&mut receiver, affected, AgentRunPhase::Error).await;
    }
    let row = db.resume_intent(&affected.to_string()).unwrap().unwrap();
    assert!(
        row.incarnation == original.incarnation && !row.payload.contains(&sample),
        "revocation preserves old identity without sample"
    );
    let revision = db.resume_intent_revision(&affected.to_string()).unwrap();
    assert!(
        matches!(
            runtime.resume_chat(affected, authority.clone()),
            Err(runtime::RuntimeError::RunRestoreFailed {
                reason: runtime::RunRestoreFailure::ReplaySecretDetected,
                ..
            })
        ),
        "cold Continue is refused before admission"
    );
    assert!(
        db.resume_intent_revision(&affected.to_string()).unwrap() == revision
            && db.resume_intent(&affected.to_string()).unwrap().as_ref() == Some(&row),
        "refusal is read-only"
    );
    let selected = plan
        .components
        .iter()
        .find(|c| c.runs.contains(&healthy))
        .expect("healthy component");
    let mut paused = if released {
        runtime
            .prepare_component(selected, startup, &ownership)
            .expect("healthy prepares")
    } else {
        paused
    };
    runtime
        .restore_relations_and_continuations(&mut paused)
        .expect("relations restored");
    let reservation = runtime
        .reserve_automatic_activation(&paused.claim().manifest_id)
        .expect("execution reservation");
    let current = runtime::CurrentRecoveryAuthority {
        members: BTreeMap::from([(healthy, authority)]),
    };
    let (activated, publication) = runtime
        .activate_component(paused, current, reservation)
        .expect("healthy activates once");
    assert!(activated == [healthy], "only healthy member activated");
    publication.release();
    let mut events = Vec::new();
    if relation != "child-rejected" {
        events.extend(through_phase(&mut receiver, healthy, AgentRunPhase::Waiting).await);
        runtime
            .send_message(healthy, "Actual healthy followup".into())
            .expect("healthy accepts actual followup");
    }
    let mut completions = 0;
    loop {
        let event = receiver.recv().await.expect("recovered lifecycle signal");
        if matches!(&event.kind, EventKind::Provider(ProviderEvent::RequestCompleted { run_id: Some(id), .. }) if id == &healthy.to_string())
        {
            completions += 1;
        }
        let settled = completions == 2
            && matches!(&event.kind,
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to: AgentRunPhase::Waiting, .. }) if run_id == &healthy.to_string());
        assert!(
            !matches!(&event.kind, EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to: AgentRunPhase::Error | AgentRunPhase::Stopped, .. }) if run_id == &healthy.to_string()),
            "healthy member remains live"
        );
        events.push(event);
        if settled {
            break;
        }
    }
    if !released {
        assert!(events.iter().any(|event| matches!(&event.kind, EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to: AgentRunPhase::Error, reason: Some(reason), .. }) if run_id == &affected.to_string() && reason == storage::resume_intent::REPLAY_SECRET_REASON)), "mixed rejected endpoint published after durable activation");
    }

    let requests = chat_requests(&h);
    let before: Value =
        serde_json::from_slice(&std::fs::read(root.join("healthy-wire.json")).unwrap()).unwrap();
    assert!(
        requests.len() == 2,
        "only healthy recovery emitted requests"
    );
    assert!(
        assert_append_only(CacheProtocol::OpenAi, &before, &requests[0]).is_ok(),
        "first restored request keeps independently recorded prefix"
    );
    assert!(
        assert_append_only(CacheProtocol::OpenAi, &requests[0], &requests[1]).is_ok(),
        "following wire prefix and affinity unchanged"
    );
    let usage: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                input_tokens,
                cache_read_tokens,
                run_id: Some(id),
                ..
            }) if id == &healthy.to_string() => Some((*input_tokens, *cache_read_tokens)),
            _ => None,
        })
        .collect();
    assert!(
        usage.len() == 2 && usage[1].1 >= usage[0].0 && usage[0].0 > 0,
        "recovery uses input-derived cache on following turn"
    );
    runtime
        .stop(healthy, runtime::StopScope::SelfOnly)
        .expect("healthy stops");
    runtime.wait(healthy).await.expect("healthy finalizes");
}
