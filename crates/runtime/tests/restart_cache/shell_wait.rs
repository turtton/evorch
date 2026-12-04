//! C10-C12: real Worker/tool execution, real FIFO-controlled processes, and
//! input-derived cache accounting plus independent assertions on all three wires.
use super::*;
use runtime::quiesce::{RestartAttempt, RestartAttemptState, RestartBlockerKind};
use std::sync::atomic::Ordering;

struct WaitingShell {
    _directory: tempfile::TempDir,
    _storage: storage::Storage,
    config: storage::StorageConfig,
    h: Harness,
    shell: Arc<GatedShell>,
    fifo: std::path::PathBuf,
    run: RunId,
    parent: Option<RunId>,
    events: Vec<Event>,
}

fn wait_call(id: &str, input: Value) -> ScriptedResponse {
    ScriptedResponse::tool_call(id, MODEL, 0, id, "wait", [input.to_string()])
}

async fn waiting_shell(wire: Wire, form: usize) -> WaitingShell {
    let explicit = form != 0;
    let directory = tempfile::tempdir().unwrap();
    let fifo = directory.path().join("release");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let config = storage::StorageConfig {
        db_path: directory.path().join("wait.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let shell = Arc::new(GatedShell::new());
    let parent_read = Arc::new(GatedRead {
        started: Notify::new(),
        release: Notify::new(),
        child_started: Notify::new(),
    });
    // A separate, still-live parent makes an explicit target remain unfinished.
    // This also proves shell completion interrupts a run-completion predicate.
    parent_read.release.notify_one();
    let mut h = harness_with_wire(
        wire,
        Vec::new(),
        1_000_000,
        parent_read.clone(),
        vec![shell.clone()],
        None,
        0.9,
        |_| {},
    );
    h.runtime = h
        .runtime
        .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
    let parent = if explicit {
        h.mock.enqueue([read_response(1)]);
        let parent = h.runtime.delegate_background(
            Role::Orchestrator,
            "remain alive".into(),
            RunConfig::default(),
        );
        parent_read.child_started.notified().await;
        loop {
            let event = h.receiver.recv().await.unwrap();
            if matches!(&event.kind, EventKind::Tool(event_bus::ToolEvent::ToolStarted { run_id: Some(id), .. }) if id == &parent.to_string())
            {
                break;
            }
        }
        Some(parent)
    } else {
        None
    };
    let command = json!({"command":format!("IFS= read -r line < '{}'; printf 'normal:%s' \"$line\"", fifo.display()),"yield_ms":0});
    h.mock.enqueue([
        read_response(0),
        ScriptedResponse::tool_call(
            "start-response",
            MODEL,
            0,
            "shell-start",
            "shell",
            [command.to_string()],
        ),
    ]);
    let config_run = RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let run = match parent {
        Some(parent) => h
            .runtime
            .delegate_background_as_child(parent, Role::Worker, "wait on shell", config_run)
            .unwrap(),
        None => h
            .runtime
            .delegate_background(Role::Worker, "wait on shell".into(), config_run),
    };
    shell.started.notified().await;
    h.mock.enqueue([wait_call(
        "shell-wait",
        parent.map_or_else(
            || json!({}),
            |p| match form {
                1 => json!({"run_id":p.to_string()}),
                2 => json!({"run_ids":[p.to_string()],"mode":"any"}),
                3 => json!({"run_ids":[p.to_string()],"mode":"all"}),
                _ => json!({}),
            },
        ),
    )]);
    shell.release.add_permits(1);
    let events = through_phase(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    assert_eq!(
        shell.shell_job_snapshots(&run.to_string())[0].state,
        tools::ShellJobState::Running
    );
    WaitingShell {
        _directory: directory,
        _storage: storage,
        config,
        h,
        shell,
        fifo,
        run,
        parent,
        events,
    }
}

async fn blocker(h: &Harness, run: RunId, kind: RestartBlockerKind) {
    let mut changes = h.runtime.subscribe_restart_state();
    loop {
        assert!(!h.runtime.restart_blockers().is_empty());
        if h.runtime
            .restart_blockers()
            .iter()
            .any(|b| b.run == run && b.kind == kind)
        {
            return;
        }
        changes.changed().await.unwrap();
    }
}

async fn release_job(f: &WaitingShell) {
    release_job_for_call(f, "shell-start").await;
}

async fn release_job_for_call(f: &WaitingShell, call: &str) {
    use std::io::Write;
    let fifo = f.fifo.clone();
    let writer = tokio::task::spawn_blocking(move || {
        std::fs::OpenOptions::new()
            .write(true)
            .open(fifo)
            .unwrap()
            .write_all(b"released\n")
            .unwrap();
    });
    let identity = f
        .shell
        .shell_job_snapshots(&f.run.to_string())
        .into_iter()
        .find(|j| j.call_id.as_deref() == Some(call))
        .unwrap()
        .identity;
    f.shell.wait_shell_job_terminal(&identity).await.unwrap();
    writer.await.unwrap();
}

fn snapshot(f: &WaitingShell) -> storage::RunContextRecord {
    storage::Database::open(&f.config)
        .unwrap()
        .run_context(&f.run.to_string())
        .unwrap()
        .unwrap()
}

async fn assert_no_safety_ack(f: &WaitingShell, attempt: &RestartAttempt) {
    assert_eq!(
        f.h.runtime.restart_attempt_state(attempt),
        RestartAttemptState::Active
    );
    assert!(
        f.h.runtime
            .restart_blockers()
            .iter()
            .any(|b| b.run == f.run)
    );
    let mut quiesced = Box::pin(f.h.runtime.wait_quiesced());
    assert!(futures_util::poll!(quiesced.as_mut()).is_pending());
}

// Independent of provider encoders: inspect the external protocol's own fields.
fn wire_result<'a>(wire: Wire, body: &'a Value, id: &str) -> &'a Value {
    let entries = match wire {
        Wire::ChatCompletions => &body["messages"],
        _ => &body["input"],
    }
    .as_array()
    .unwrap();
    let results: Vec<_> = entries
        .iter()
        .filter(|entry| match wire {
            Wire::ChatCompletions => entry["role"] == "tool" && entry["tool_call_id"] == id,
            _ => entry["type"] == "function_call_output" && entry["call_id"] == id,
        })
        .collect();
    assert_eq!(results.len(), 1, "one result per original call: {id}");
    results[0]
}

fn assert_wire(f: &WaitingShell) {
    assert_wire_at(f, "shell-wait");
}

fn assert_wire_at(f: &WaitingShell, shell_call: &str) {
    let all_requests: Vec<_> =
        f.h.mock
            .recorded_requests()
            .into_iter()
            .filter(|r| r.path == f.h.wire.path())
            .map(|r| r.body)
            .collect();
    let requests = if f.parent.is_some() {
        &all_requests[1..]
    } else {
        &all_requests[..]
    };
    if f.parent.is_none() {
        verify_trace_of(&f.h, f.run, &f.events, 0, requests);
    } else {
        // The parent has warmed a common static prefix, so the child's first
        // request may legitimately be warm. Every later child request must
        // still reuse its own entire preceding input, not merely that prefix.
        let mut starts = Vec::new();
        let mut completed = std::collections::HashMap::new();
        for event in &f.events {
            match &event.kind {
                EventKind::Provider(ProviderEvent::RequestStarted {
                    request_id,
                    run_id: Some(id),
                    ..
                }) if id == &f.run.to_string() => starts.push(request_id),
                EventKind::Provider(ProviderEvent::RequestCompleted {
                    request_id,
                    run_id: Some(id),
                    input_tokens,
                    cache_read_tokens,
                    ..
                }) if id == &f.run.to_string() => {
                    completed.insert(request_id, (*input_tokens, *cache_read_tokens));
                }
                EventKind::Diagnostic(d) => assert_ne!(d.code, "CacheRegression", "{d:?}"),
                EventKind::Compaction(CompactionEvent::Compacted { .. }) => {
                    panic!("unexpected history boundary")
                }
                _ => {}
            }
        }
        assert_eq!(starts.len(), requests.len());
        assert_eq!(completed.len(), requests.len());
        assert!(requests.len() >= 3);
        let parent = &all_requests[0];
        let child = &requests[0];
        let parent_settings = wire_settings_bytes(parent);
        let child_settings = wire_settings_bytes(child);
        assert_ne!(
            parent_settings, child_settings,
            "different role tool scopes"
        );
        let shared = parent_settings
            .iter()
            .zip(&child_settings)
            .take_while(|(a, b)| a == b)
            .count();
        assert!(shared > 0);
        assert_eq!(&parent_settings[..shared], &child_settings[..shared]);
        assert_ne!(parent_settings.get(shared), child_settings.get(shared));
        let same_affinity = parent["prompt_cache_key"] == child["prompt_cache_key"]
            && parent["model"] == child["model"];
        assert_eq!(
            completed[starts[0]].1,
            if same_affinity { shared as u64 } else { 0 },
            "first child hit must come from the independently checked parent wire prefix"
        );
        for (i, request) in requests.iter().enumerate() {
            let (input, cached) = completed[starts[i]];
            assert!(input > 0 && cached <= input);
            if i > 0 {
                assert_append_only(f.h.wire.protocol(), &requests[i - 1], request).unwrap();
                assert!(
                    cached >= completed[starts[i - 1]].0,
                    "child must reuse its full preceding input"
                );
            }
        }
    }
    assert_eq!(f.h.mock.remaining_scripts(), 0);
    let last = requests.last().unwrap();
    wire_result(f.h.wire, last, "shell-start");
    let result = wire_result(f.h.wire, last, shell_call);
    let output = match f.h.wire {
        Wire::ChatCompletions => &result["content"],
        _ => &result["output"],
    }
    .as_str()
    .unwrap();
    let wait: Value = serde_json::from_str(output).unwrap();
    assert_eq!(wait["shell_jobs"].as_array().unwrap().len(), 1);
    assert_eq!(wait["shell_jobs"][0]["call_id"], "shell-start");
    assert_eq!(wait["shell_jobs"][0]["exit_code"], 0);
    assert!(
        wait["shell_jobs"][0]["content"]
            .as_str()
            .unwrap()
            .contains("normal:released")
    );
    assert_eq!(last.to_string().matches("normal:released").count(), 1);
    assert!(
        !last
            .to_string()
            .contains("Shell job terminal result (original call:")
    );
    assert!(
        !last.to_string().contains("Shell job completed:"),
        "no post-tools completion notice after presentation"
    );
    let entries = match f.h.wire {
        Wire::ChatCompletions => &last["messages"],
        _ => &last["input"],
    }
    .as_array()
    .unwrap();
    let use_index = entries
        .iter()
        .position(|entry| match f.h.wire {
            Wire::ChatCompletions => entry["tool_calls"]
                .as_array()
                .is_some_and(|calls| calls.iter().any(|c| c["id"] == shell_call)),
            _ => entry["type"] == "function_call" && entry["call_id"] == shell_call,
        })
        .unwrap();
    assert_eq!(
        &entries[use_index + 1],
        result,
        "no injected user message in an open batch"
    );
    let again = wire_result(f.h.wire, last, "after-shell");
    let output = match f.h.wire {
        Wire::ChatCompletions => &again["content"],
        _ => &again["output"],
    }
    .as_str()
    .unwrap();
    let again: Value = serde_json::from_str(output).unwrap();
    assert!(again["shell_jobs"].as_array().unwrap().is_empty());
    assert_eq!(again["status"], "no_wait_sources");
    assert!(f.shell.shell_job_snapshots(&f.run.to_string())[0].observed);
}

fn followups(f: &WaitingShell) {
    f.h.mock.enqueue([
        wait_call("after-shell", json!({})),
        text_response("complete"),
    ]);
}

async fn finish(f: &mut WaitingShell) {
    // The first Waiting transition is the second tool wait, the next is the
    // completed interactive turn. A live parent alone must not hold that tool.
    f.events
        .extend(through_phase(&mut f.h.receiver, f.run, AgentRunPhase::Waiting).await);
    f.events
        .extend(through_phase(&mut f.h.receiver, f.run, AgentRunPhase::Waiting).await);
    assert_wire(f);
    f.h.runtime
        .stop(f.run, runtime::StopScope::SelfOnly)
        .unwrap();
    f.h.runtime.wait(f.run).await.unwrap();
    if let Some(parent) = f.parent {
        f.h.runtime
            .stop(parent, runtime::StopScope::SelfOnly)
            .unwrap();
        f.h.runtime.wait(parent).await.unwrap();
    }
}

#[tokio::test]
async fn running_shell_wait_quiesces_only_after_its_tool_result_on_every_wire() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        for form in 0..5 {
            let mut f = waiting_shell(wire, form).await;
            let attempt = f.h.runtime.begin_restart_quiesce().unwrap();
            blocker(&f.h, f.run, RestartBlockerKind::ShellRunning).await;
            assert_no_safety_ack(&f, &attempt).await;
            release_job(&f).await;
            if form != 0 {
                // The parent's deliberately in-flight read is a separate safety
                // blocker; wait for this Worker's own durable boundary only.
                let mut changes = f.h.runtime.subscribe_restart_state();
                loop {
                    if f.h.runtime.resume_intents().unwrap().iter().any(|i| {
                        i.run_id == f.run
                            && i.checkpoint.as_ref().is_some_and(|c| {
                                c.boundary == runtime::checkpoint::CheckpointBoundary::ToolsApplied
                            })
                    }) {
                        break;
                    }
                    changes.changed().await.unwrap();
                }
            } else {
                f.h.runtime.wait_quiesced().await.unwrap();
            }
            let intent =
                f.h.runtime
                    .resume_intents()
                    .unwrap()
                    .into_iter()
                    .find(|i| i.run_id == f.run)
                    .unwrap();
            assert_eq!(
                intent.checkpoint.unwrap().boundary,
                runtime::checkpoint::CheckpointBoundary::ToolsApplied
            );
            assert_eq!(
                snapshot(&f)
                    .messages_json
                    .matches("normal:released")
                    .count(),
                1
            );
            followups(&f);
            f.h.runtime.cancel_restart_quiesce(&attempt).unwrap();
            finish(&mut f).await;
            if form == 0 {
                restore_and_wait_again(&mut f).await;
            }
        }
    }
}

// M1/C12: successful ACK cannot depend on the process-local registry retaining
// its identity. Exercise the real 32-job limit, not a fake snapshot or result.
// The 33 real launches make each wire's history (and every durable resume
// intent update) grow, so one wire alone takes tens of seconds in a debug build.
// Keep each wire its own test: the runner's hang timeout then bounds one wire
// rather than the sum of three.
async fn acknowledged_shell_eviction_allows_provider_progress_and_restart(wire: Wire) {
    let mut f = waiting_shell(wire, 0).await;
    let mut presented = std::collections::BTreeSet::new();
    for index in 0..33 {
        let call = if index == 0 {
            "shell-start".to_owned()
        } else {
            let call = format!("shell-start-{index}");
            let command = json!({
                "command": format!("IFS= read -r line < '{}'; printf 'normal:%s' \"$line\"", f.fifo.display()),
                "yield_ms": 0,
            });
            f.h.mock.enqueue([
                ScriptedResponse::tool_call(
                    &format!("start-response-{index}"),
                    MODEL,
                    0,
                    &call,
                    "shell",
                    [command.to_string()],
                ),
                wait_call(&format!("shell-wait-{index}"), json!({})),
            ]);
            f.h.runtime
                .send_message(f.run, format!("start job {index}"))
                .unwrap();
            f.shell.started.notified().await;
            let jobs = f.shell.shell_job_snapshots(&f.run.to_string());
            if index == 32 {
                assert_eq!(presented.len(), 32);
                assert_eq!(jobs.len(), 32);
                assert!(
                    presented
                        .iter()
                        .any(|id| { !jobs.iter().any(|job| job.identity.id() == id) }),
                    "the 33rd real launch must evict an ACKed identity"
                );
            }
            f.shell.release.add_permits(1);
            // An erroneous retry emits a failure signal: no test timeout is
            // needed to distinguish it from reaching the next provider call.
            let events = tokio::select! {
                events = through_phase(&mut f.h.receiver, f.run, AgentRunPhase::Waiting) => events,
                _ = f.shell.ack_attempted.notified() => panic!("retried an already ACKed, evicted shell job"),
            };
            f.events.extend(events);
            call
        };
        let (gate, arrived) = mock_openai::ResponseGate::new();
        f.h.mock
            .enqueue([text_response("job observed").with_gate(gate.clone())]);
        release_job_for_call(&f, &call).await;
        tokio::select! {
            result = tokio::task::spawn_blocking(move || arrived.recv().unwrap()) => result.unwrap(),
            _ = f.shell.ack_attempted.notified() => panic!("shell ACK failed after presentation"),
        }
        let jobs = f.shell.shell_job_snapshots(&f.run.to_string());
        let current = jobs
            .iter()
            .find(|job| job.call_id.as_deref() == Some(call.as_str()))
            .unwrap();
        assert!(current.observed);
        assert_eq!(current.state, tools::ShellJobState::Terminal);
        assert!(current.teardown_confirmed);
        assert!(presented.insert(current.identity.id().to_owned()));
        assert_eq!(f.shell.ack_attempts.load(Ordering::SeqCst), index + 1);
        gate.release();
        f.events
            .extend(through_phase(&mut f.h.receiver, f.run, AgentRunPhase::Waiting).await);
    }
    let attempt = f.h.runtime.begin_restart_quiesce().unwrap();
    f.h.runtime.wait_quiesced().await.unwrap();
    assert_eq!(
        snapshot(&f)
            .messages_json
            .matches("normal:released")
            .count(),
        33
    );
    assert_eq!(f.shell.ack_attempts.load(Ordering::SeqCst), 33);
    f.h.runtime.cancel_restart_quiesce(&attempt).unwrap();
    f.h.runtime
        .stop(f.run, runtime::StopScope::SelfOnly)
        .unwrap();
    f.h.runtime.wait(f.run).await.unwrap();
    // The restored registry is empty: persisted history, not another ACK or
    // command launch, must retain all 33 outcomes exactly once.
    restore_and_wait_again_with_count(&mut f, 33).await;
}

#[tokio::test]
async fn acknowledged_shell_eviction_allows_provider_progress_and_restart_on_chat_completions() {
    acknowledged_shell_eviction_allows_provider_progress_and_restart(Wire::ChatCompletions).await;
}

#[tokio::test]
async fn acknowledged_shell_eviction_allows_provider_progress_and_restart_on_responses() {
    acknowledged_shell_eviction_allows_provider_progress_and_restart(Wire::Responses).await;
}

#[tokio::test]
async fn acknowledged_shell_eviction_allows_provider_progress_and_restart_on_codex() {
    acknowledged_shell_eviction_allows_provider_progress_and_restart(Wire::Codex).await;
}

#[tokio::test]
async fn cancelling_before_shell_presentation_does_not_ack_or_duplicate_on_every_wire() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        let mut f = waiting_shell(wire, 0).await;
        let attempt = f.h.runtime.begin_restart_quiesce().unwrap();
        blocker(&f.h, f.run, RestartBlockerKind::ShellRunning).await;
        followups(&f);
        f.h.runtime.cancel_restart_quiesce(&attempt).unwrap();
        assert!(!f.shell.shell_job_snapshots(&f.run.to_string())[0].observed);
        release_job(&f).await;
        finish(&mut f).await;
    }
}

#[tokio::test]
async fn presented_shell_ack_failure_is_retryable_without_safety_ack_on_every_wire() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        let mut f = waiting_shell(wire, 0).await;
        let attempt = f.h.runtime.begin_restart_quiesce().unwrap();
        blocker(&f.h, f.run, RestartBlockerKind::ShellRunning).await;
        let before = snapshot(&f);
        f.shell.ack_blocked.store(true, Ordering::SeqCst);
        release_job(&f).await;
        blocker(&f.h, f.run, RestartBlockerKind::ShellResultUnobserved).await;
        assert_no_safety_ack(&f, &attempt).await;
        assert_eq!(
            snapshot(&f),
            before,
            "failed ACK cannot commit a checkpoint"
        );
        assert!(!f.shell.shell_job_snapshots(&f.run.to_string())[0].observed);
        f.shell.allow_ack();
        f.h.runtime.wait_quiesced().await.unwrap();
        assert_eq!(
            snapshot(&f)
                .messages_json
                .matches("normal:released")
                .count(),
            1
        );
        followups(&f);
        f.h.runtime.cancel_restart_quiesce(&attempt).unwrap();
        finish(&mut f).await;
    }
}

#[tokio::test]
async fn cancelling_after_shell_presentation_before_save_retains_receipt_on_every_wire() {
    use futures_util::FutureExt;
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        let mut f = waiting_shell(wire, 0).await;
        let attempt = f.h.runtime.begin_restart_quiesce().unwrap();
        blocker(&f.h, f.run, RestartBlockerKind::ShellRunning).await;
        let before = snapshot(&f);
        f.shell.ack_blocked.store(true, Ordering::SeqCst);
        release_job(&f).await;
        blocker(&f.h, f.run, RestartBlockerKind::ShellResultUnobserved).await;
        assert_no_safety_ack(&f, &attempt).await;
        assert_eq!(snapshot(&f), before);
        followups(&f);
        let _ = f.shell.ack_attempted.notified().now_or_never();
        f.h.runtime.cancel_restart_quiesce(&attempt).unwrap();
        f.shell.ack_attempted.notified().await;
        assert_eq!(
            f.h.mock
                .recorded_requests()
                .iter()
                .filter(|r| r.path == wire.path())
                .count(),
            3,
            "resuming while ACK still fails must not send a duplicate notice"
        );
        f.shell.allow_ack();
        finish(&mut f).await;
    }
}

#[tokio::test]
async fn another_owners_terminal_job_cannot_wake_or_ack_worker_wait_on_every_wire() {
    use futures_util::FutureExt;
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        let mut f = waiting_shell(wire, 0).await;
        let foreign = tools::ToolExecutionContext {
            run_id: "foreign-shell-owner".into(),
            call_id: Some("foreign-call".into()),
            ..Default::default()
        };
        f.shell
            .shell
            .execute_with_context(
                &foreign,
                json!({"command":"printf foreign-output", "yield_ms":0}),
            )
            .await
            .unwrap();
        let identity = f.shell.shell_job_snapshots(&foreign.run_id)[0]
            .identity
            .clone();
        f.shell
            .shell
            .wait_shell_job_terminal(&identity)
            .await
            .unwrap();
        // Cause a fresh predicate pass after the foreign terminal event. Its
        // completion must leave this wait unresolved until the caller's job ends.
        let _ = f.shell.snapshot_checked.notified().now_or_never();
        f.shell.ack_changes.send_modify(|v| *v += 1);
        f.shell.snapshot_checked.notified().await;
        assert_eq!(f.shell.ack_attempts.load(Ordering::SeqCst), 0);
        assert!(!f.shell.shell.shell_job_snapshots(&foreign.run_id)[0].observed);
        followups(&f);
        release_job(&f).await;
        finish(&mut f).await;
        assert!(!f.shell.shell.shell_job_snapshots(&foreign.run_id)[0].observed);
        assert!(
            f.h.mock
                .recorded_requests()
                .iter()
                .all(|r| !r.body.to_string().contains("foreign-output"))
        );
        f.shell.shell.release_shell_jobs(&foreign.run_id).unwrap();
    }
}

#[tokio::test]
async fn terminal_without_teardown_cannot_wake_or_ack_until_confirmed_on_every_wire() {
    use futures_util::FutureExt;
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        let mut f = waiting_shell(wire, 0).await;
        f.shell.teardown_blocked.store(true, Ordering::SeqCst);
        release_job(&f).await;
        let _ = f.shell.snapshot_checked.notified().now_or_never();
        f.shell.ack_changes.send_modify(|v| *v += 1);
        f.shell.snapshot_checked.notified().await;
        assert_eq!(f.shell.ack_attempts.load(Ordering::SeqCst), 0);
        assert!(!f.shell.shell.shell_job_snapshots(&f.run.to_string())[0].observed);
        let (gate, arrived) = mock_openai::ResponseGate::new();
        f.h.mock
            .enqueue([wait_call("confirmed-shell", json!({})).with_gate(gate.clone())]);
        f.h.runtime
            .send_message(f.run, "host input, not shell completion".into())
            .unwrap();
        tokio::task::spawn_blocking(move || arrived.recv().unwrap())
            .await
            .unwrap();
        let requests = f.h.mock.recorded_requests();
        let last = requests
            .iter()
            .rev()
            .find(|r| r.path == wire.path())
            .unwrap();
        let result = wire_result(wire, &last.body, "shell-wait");
        let output = match wire {
            Wire::ChatCompletions => &result["content"],
            _ => &result["output"],
        }
        .as_str()
        .unwrap();
        let result: Value = serde_json::from_str(output).unwrap();
        assert_eq!(result["user_input_ready"], true);
        assert!(result["shell_jobs"].as_array().unwrap().is_empty());
        assert_eq!(f.shell.ack_attempts.load(Ordering::SeqCst), 0);
        followups(&f);
        f.shell.teardown_blocked.store(false, Ordering::SeqCst);
        f.shell.ack_changes.send_modify(|v| *v += 1);
        gate.release();
        // confirmed-shell wait, after-shell wait, then interactive idle.
        for _ in 0..3 {
            f.events
                .extend(through_phase(&mut f.h.receiver, f.run, AgentRunPhase::Waiting).await);
        }
        assert_wire_at(&f, "confirmed-shell");
        f.h.runtime
            .stop(f.run, runtime::StopScope::SelfOnly)
            .unwrap();
        f.h.runtime.wait(f.run).await.unwrap();
    }
}

// Checkpoint presentation happens at a closed ToolsApplied boundary in this
// fixture, unlike the open-wait cases above. Both use the same receipt map.
async fn checkpoint_first(wire: Wire, another_running: bool) {
    use futures_util::FutureExt;
    use std::io::Write;
    let ShellFixture {
        _directory,
        _storage,
        config,
        h,
        shell,
        fifo,
        run,
        attempt,
    } = started_shell(wire, false).await;
    let mut f = WaitingShell {
        _directory,
        _storage,
        config,
        h,
        shell,
        fifo,
        run,
        parent: None,
        events: Vec::new(),
    };
    let before = snapshot(&f);
    let pending = if another_running {
        let fifo = f._directory.path().join("other-release");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let ctx = tools::ToolExecutionContext {
            run_id: run.to_string(),
            call_id: Some("not-presented-yet".into()),
            ..Default::default()
        };
        f.shell.shell.execute_with_context(&ctx, json!({"command":format!("IFS= read -r line < '{}'; printf 'other:%s' \"$line\"", fifo.display()),"yield_ms":0})).await.unwrap();
        let job = f
            .shell
            .shell
            .shell_job_snapshots(&run.to_string())
            .into_iter()
            .find(|j| j.call_id.as_deref() == Some("not-presented-yet"))
            .unwrap();
        Some((fifo, job.identity))
    } else {
        f.shell.ack_blocked.store(true, Ordering::SeqCst);
        None
    };
    let original = f
        .shell
        .shell
        .shell_job_snapshots(&run.to_string())
        .into_iter()
        .find(|j| j.call_id.as_deref() == Some("shell-start"))
        .unwrap()
        .identity;
    release_job(&f).await;
    if another_running {
        let mut changes = f.shell.shell.subscribe_shell_job_changes().unwrap();
        loop {
            if f.shell
                .shell
                .shell_job_snapshots(&run.to_string())
                .iter()
                .any(|j| j.identity == original && j.observed)
            {
                break;
            }
            changes.changed().await.unwrap();
        }
        blocker(&f.h, run, RestartBlockerKind::ShellRunning).await;
        assert!(
            !f.shell
                .shell
                .shell_job_snapshots(&run.to_string())
                .iter()
                .find(|j| j.call_id.as_deref() == Some("not-presented-yet"))
                .unwrap()
                .observed
        );
    } else {
        blocker(&f.h, run, RestartBlockerKind::ShellResultUnobserved).await;
    }
    assert_no_safety_ack(&f, &attempt).await;
    assert_eq!(
        snapshot(&f),
        before,
        "another blocker or failed ACK still forbids storage"
    );
    f.h.mock.enqueue([
        wait_call("checkpoint-wait", json!({})),
        text_response("complete after checkpoint presentation"),
    ]);
    let _ = f.shell.ack_attempted.notified().now_or_never();
    f.h.runtime.cancel_restart_quiesce(&attempt).unwrap();
    if !another_running {
        f.shell.ack_attempted.notified().await;
        assert_eq!(
            f.h.mock
                .recorded_requests()
                .iter()
                .filter(|r| r.path == wire.path())
                .count(),
            2,
            "checkpoint-presented text must not be re-notified while ACK is failing"
        );
    }
    f.shell.allow_ack();
    f.events
        .extend(through_phase(&mut f.h.receiver, run, AgentRunPhase::Waiting).await);
    if let Some((fifo, identity)) = pending {
        // The old completion is already presented; only this unpresented job
        // can complete the new wait. Cancellation did not acknowledge it.
        assert!(
            !f.shell
                .shell
                .shell_job_snapshots(&run.to_string())
                .iter()
                .find(|j| j.identity == identity)
                .unwrap()
                .observed
        );
        let writer = tokio::task::spawn_blocking(move || {
            std::fs::OpenOptions::new()
                .write(true)
                .open(fifo)
                .unwrap()
                .write_all(b"released\n")
                .unwrap();
        });
        f.shell
            .shell
            .wait_shell_job_terminal(&identity)
            .await
            .unwrap();
        writer.await.unwrap();
    }
    f.events
        .extend(through_phase(&mut f.h.receiver, run, AgentRunPhase::Waiting).await);
    verify_trace(&f.h, run, &f.events, 0);
    let requests = f.h.mock.recorded_requests();
    let last = &requests
        .iter()
        .rev()
        .find(|r| r.path == wire.path())
        .unwrap()
        .body;
    wire_result(wire, last, "shell-start");
    let result = wire_result(wire, last, "checkpoint-wait");
    let output = match wire {
        Wire::ChatCompletions => &result["content"],
        _ => &result["output"],
    }
    .as_str()
    .unwrap();
    let result: Value = serde_json::from_str(output).unwrap();
    let jobs = result["shell_jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), usize::from(another_running));
    if another_running {
        assert_eq!(jobs[0]["call_id"], "not-presented-yet");
    }
    assert!(jobs.iter().all(|job| job["job_id"] != original.id()));
    assert_eq!(
        last.to_string()
            .matches("Shell job terminal result (original call:")
            .count(),
        1
    );
    assert_eq!(last.to_string().matches("normal:released").count(), 1);
    assert!(!last.to_string().contains("Shell job completed:"));
    assert!(
        f.shell
            .shell
            .shell_job_snapshots(&run.to_string())
            .iter()
            .all(|j| j.observed)
    );
    f.h.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    f.h.runtime.wait(run).await.unwrap();
}

#[tokio::test]
async fn checkpoint_first_presentation_survives_cancellation_before_save_on_every_wire() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        checkpoint_first(wire, false).await;
    }
}

#[tokio::test]
async fn checkpoint_first_presentation_with_another_blocker_leaves_other_results_unread_on_every_wire()
 {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        checkpoint_first(wire, true).await;
    }
}

async fn restore_and_wait_again(f: &mut WaitingShell) {
    restore_and_wait_again_with_count(f, 1).await;
}

async fn restore_and_wait_again_with_count(f: &mut WaitingShell, presented: usize) {
    let root = f.h._directory.path();
    let current = Config::load(&LoadOptions {
        project_dir: Some(root.into()),
        user_config_dir: Some(root.join(config::PROJECT_CONFIG_DIR)),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    let bus = Arc::new(EventBus::new(1024));
    f.h.receiver = bus.subscribe();
    let mut executor = ToolExecutor::new(bus.clone());
    executor.register(Arc::new(BulkRead)).unwrap();
    // A new process-local shell registry has no old jobs. The saved context,
    // not replaying commands, is the evidence for already-presented results.
    executor.register(Arc::new(GatedShell::new())).unwrap();
    let credentials = Arc::new(FileCredentialStore::open(root.join("credentials")).unwrap());
    let source = match f.h.wire {
        Wire::Codex => ModelSource::Fixed(codex_model(
            &current,
            &credentials,
            &bus,
            &f.h.mock.codex_base_url(),
        )),
        _ => ModelSource::Configured,
    };
    f.h.runtime = runtime::compose_runtime_with_catalog_cache(
        RuntimeComposition {
            model_catalog_dir: Some(test_support::model_catalog_dir()),
            user_config_dir: Some(root.join("empty-user-config")),
            config: &current,
            bus,
            executor: Arc::new(executor),
            credential_store: credentials,
            env: Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")])),
            model_source: source,
            workspace: None,
        },
        Arc::new(providers::CodexCatalogCache::new()),
    )
    .unwrap()
    .runtime
    .with_system_prompts(contract_prompts())
    .with_compaction(current.compaction.clone())
    .with_run_store(runtime::RunStore::open(&f.config, f._storage.handle()).unwrap());
    f.h.mock.enqueue([
        wait_call("restored-wait", json!({})),
        text_response("restored complete"),
    ]);
    f.h.runtime
        .resume_chat(
            f.run,
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    f.events
        .extend(through_phase(&mut f.h.receiver, f.run, AgentRunPhase::Waiting).await);
    f.h.runtime
        .send_message(f.run, "wait after restoring the closed batch".into())
        .unwrap();
    for _ in 0..2 {
        f.events
            .extend(through_phase(&mut f.h.receiver, f.run, AgentRunPhase::Waiting).await);
    }
    verify_trace(&f.h, f.run, &f.events, 0);
    let requests = f.h.mock.recorded_requests();
    let last = &requests
        .iter()
        .rev()
        .find(|r| r.path == f.h.wire.path())
        .unwrap()
        .body;
    wire_result(f.h.wire, last, "shell-start");
    wire_result(f.h.wire, last, "shell-wait");
    let result = wire_result(f.h.wire, last, "restored-wait");
    let output = match f.h.wire {
        Wire::ChatCompletions => &result["content"],
        _ => &result["output"],
    }
    .as_str()
    .unwrap();
    let result: Value = serde_json::from_str(output).unwrap();
    assert!(result["shell_jobs"].as_array().unwrap().is_empty());
    assert_eq!(
        last.to_string().matches("normal:released").count(),
        presented
    );
    f.h.runtime
        .stop(f.run, runtime::StopScope::SelfOnly)
        .unwrap();
    f.h.runtime.wait(f.run).await.unwrap();
}

// Inspect canonical wire settings only, independently of provider encoders and
// the mock cache. Different role tool sets diverge here, before either history.
fn wire_settings_bytes(request: &Value) -> Vec<u8> {
    fn ordered(value: &Value) -> Value {
        match value {
            Value::Object(fields) => serde_json::to_value(
                fields
                    .iter()
                    .map(|(k, v)| (k, ordered(v)))
                    .collect::<std::collections::BTreeMap<_, _>>(),
            )
            .unwrap(),
            Value::Array(items) => Value::Array(items.iter().map(ordered).collect()),
            _ => value.clone(),
        }
    }
    let mut settings = request.clone();
    for field in ["messages", "input", "stream", "stream_options"] {
        settings.as_object_mut().unwrap().remove(field);
    }
    serde_json::to_vec(&ordered(&settings)).unwrap()
}
