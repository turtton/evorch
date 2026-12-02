//! Durable delivery boundaries never authorize replacing an already-sent prefix.
use super::*;

// A broken delivery boundary must fail rather than waiting forever for Error.
async fn through_phase(
    receiver: &mut EventReceiver,
    run: RunId,
    phase: AgentRunPhase,
) -> Vec<Event> {
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        super::through_phase(receiver, run, phase),
    )
    .await
    .expect("receipt scenario did not reach its expected phase")
}

fn attach_store(harness: &mut Harness) -> (storage::Storage, storage::StorageConfig) {
    let config = storage::StorageConfig {
        db_path: harness._directory.path().join("host-receipts.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    harness.runtime = harness
        .runtime
        .clone()
        .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
    (storage, config)
}

fn receipt(harness: &Harness, id: &str) -> storage::HostInputReceipt {
    harness
        .runtime
        .host_input_receipts(&[id.into()])
        .unwrap()
        .pop()
        .unwrap()
}

fn chat_config(id: &str, keep_alive: bool) -> RunConfig {
    RunConfig {
        initial_prompt_id: Some(id.into()),
        conversation: true,
        interactive: keep_alive,
        keep_alive,
        ..Default::default()
    }
}

#[tokio::test]
async fn done_resume_records_new_prompt_without_changing_the_wire_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        let mut harness = harness_with_wire(
            wire,
            vec![
                text_response("first answer"),
                text_response("next answer"),
                text_response("cache reused"),
            ],
            1_000_000,
            Arc::new(BulkRead),
            vec![],
            None,
            0.5,
            |_| {},
        );
        let (_storage, config) = attach_store(&mut harness);
        let run = harness
            .runtime
            .delegate_chat(
                "receipts",
                Role::Worker,
                "initial".into(),
                chat_config("first", false),
            )
            .unwrap();
        let mut events = through_phase(&mut harness.receiver, run, AgentRunPhase::Done).await;
        assert_eq!(
            receipt(&harness, "first").status,
            storage::HostInputStatus::Delivered
        );
        harness
            .runtime
            .continue_goal(run, "new input only".into(), chat_config("second", false))
            .unwrap();
        // The prompt is delivered by the restore transaction before spawn.
        assert_eq!(
            receipt(&harness, "second").status,
            storage::HostInputStatus::Delivered
        );
        events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await);

        let record = storage::Database::open(&config)
            .unwrap()
            .run_context(&run.to_string())
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&record.host_inputs_json).unwrap(),
            ["first", "second"]
        );
        harness
            .runtime
            .send_user_input(run, "verify cache reuse".into(), Some("third".into()))
            .unwrap();
        events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await);
        harness
            .runtime
            .stop(run, runtime::StopScope::SelfOnly)
            .unwrap();
        events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Stopped).await);
        verify_trace(&harness, run, &events, 0);
    }
}

#[tokio::test]
async fn stopped_unread_input_is_dropped_then_only_the_resent_input_is_appended() {
    let gated = Arc::new(GatedRead {
        started: Notify::new(),
        release: Notify::new(),
        child_started: Notify::new(),
    });
    let mut harness = harness_with_read(
        vec![
            read_response(0),
            text_response("resent answer"),
            text_response("cache reused"),
        ],
        1_000_000,
        gated.clone(),
    );
    let (_storage, config) = attach_store(&mut harness);
    let run = harness
        .runtime
        .delegate_chat(
            "receipts",
            Role::Worker,
            "initial".into(),
            chat_config("first", false),
        )
        .unwrap();
    gated.started.notified().await;
    harness
        .runtime
        .send_user_input(run, "edit and resend".into(), Some("dropped".into()))
        .unwrap();
    harness
        .runtime
        .stop(run, runtime::StopScope::SelfOnly)
        .unwrap();
    let mut events = through_phase(&mut harness.receiver, run, AgentRunPhase::Stopped).await;
    assert_eq!(
        receipt(&harness, "dropped").status,
        storage::HostInputStatus::Dropped
    );
    harness
        .runtime
        .continue_goal(run, "edit and resend".into(), chat_config("resent", false))
        .unwrap();
    events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await);

    let record = storage::Database::open(&config)
        .unwrap()
        .run_context(&run.to_string())
        .unwrap()
        .unwrap();
    let ids: Vec<String> = serde_json::from_str(&record.host_inputs_json).unwrap();
    assert_eq!(ids, ["first", "resent"]);
    assert_eq!(record.messages_json.matches("edit and resend").count(), 1);
    harness
        .runtime
        .send_user_input(run, "verify cache reuse".into(), Some("third".into()))
        .unwrap();
    events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await);
    harness
        .runtime
        .stop(run, runtime::StopScope::SelfOnly)
        .unwrap();
    events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Stopped).await);
    verify_trace(&harness, run, &events, 0);
}

#[tokio::test]
async fn failed_snapshot_unknown_then_resend_preserves_the_wire_prefix() {
    let mut harness = harness(
        vec![
            text_response("first answer"),
            text_response("resent answer"),
            text_response("cache reused"),
        ],
        1_000_000,
    );
    let (_storage, config) = attach_store(&mut harness);
    let run = harness
        .runtime
        .delegate_chat(
            "receipts",
            Role::Worker,
            "initial".into(),
            chat_config("first", true),
        )
        .unwrap();
    let mut events = through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await;
    let conn = rusqlite::Connection::open(&config.db_path).unwrap();
    conn.execute_batch("CREATE TRIGGER fail_snapshot BEFORE UPDATE ON run_contexts BEGIN SELECT RAISE(FAIL, 'injected snapshot failure'); END;").unwrap();
    harness
        .runtime
        .send_user_input(run, "uncertain input".into(), Some("unknown".into()))
        .unwrap();
    events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Error).await);
    assert_eq!(
        receipt(&harness, "unknown").status,
        storage::HostInputStatus::Unknown
    );
    assert!(!events.iter().any(|event| matches!(&event.kind, EventKind::Lifecycle(LifecycleEvent::HostInputDelivered { prompt_id, .. }) if prompt_id == "unknown")));
    conn.execute_batch("DROP TRIGGER fail_snapshot;").unwrap();
    harness
        .runtime
        .continue_goal(run, "uncertain input".into(), chat_config("resent", false))
        .unwrap();
    events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await);

    let record = storage::Database::open(&config)
        .unwrap()
        .run_context(&run.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(record.messages_json.matches("uncertain input").count(), 1);
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&record.host_inputs_json).unwrap(),
        ["first", "resent"]
    );
    harness
        .runtime
        .send_user_input(run, "verify cache reuse".into(), Some("third".into()))
        .unwrap();
    events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await);
    harness
        .runtime
        .stop(run, runtime::StopScope::SelfOnly)
        .unwrap();
    events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Stopped).await);
    verify_trace(&harness, run, &events, 0);
}

/// Who ends the shell wait: the user, or the run's direct parent.
#[derive(Clone)]
enum Wake {
    Host,
    Parent(event_bus::AgentMessageKind),
}

const WAKE_TEXT: &str = "unique shell wake input";
const WAKE_NOTICE: &str = "A message arrived, so this wait ended";

fn fifo(directory: &std::path::Path, name: &str) -> std::path::PathBuf {
    let path = directory.join(name);
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    path
}

/// Blocks until the other end of `fifo` is opened: the process on that end is
/// then known to be running, with no marker file to poll.
async fn read_fifo(fifo: std::path::PathBuf) {
    tokio::task::spawn_blocking(move || std::fs::read(fifo).unwrap())
        .await
        .unwrap();
}

async fn write_fifo(fifo: std::path::PathBuf) {
    use std::io::Write;
    tokio::task::spawn_blocking(move || {
        std::fs::OpenOptions::new()
            .write(true)
            .open(fifo)
            .unwrap()
            .write_all(b"go\n")
            .unwrap();
    })
    .await
    .unwrap();
}

/// Collects events up to the start of tool call `call_id`.
async fn through_tool_start(receiver: &mut EventReceiver, call_id: &str) -> Vec<Event> {
    let mut events = Vec::new();
    loop {
        let event = receiver.recv().await.unwrap();
        let started = matches!(
            &event.kind,
            EventKind::Tool(event_bus::ToolEvent::ToolStarted { call_id: id, .. }) if id == call_id
        );
        events.push(event);
        if started {
            return events;
        }
    }
}

/// A model starts a shell command and a message ends that wait: the start
/// returns the running job's handle as an ordinary tool result, the message is
/// presented once after it, and the model polls the same job to its end. Every
/// step appends to the previous request on all three wires.
async fn shell_wake_scenario(wire: Wire, wake: Wake) {
    let directory = tempfile::tempdir().unwrap();
    let ready = fifo(directory.path(), "ready");
    let release = fifo(directory.path(), "release");
    let command = format!(
        "printf s > '{}'; IFS= read -r _ < '{}'; printf finished",
        ready.display(),
        release.display()
    );
    let shell = Arc::new(tools::tools::Shell::new(Arc::new(
        sandbox::DirectSandbox::new_unchecked(),
    )));
    let gated = Arc::new(GatedRead {
        started: Notify::new(),
        release: Notify::new(),
        child_started: Notify::new(),
    });
    let mut script = Vec::new();
    if matches!(wake, Wake::Parent(_)) {
        // The parent stays in a read that never ends, so it makes no further request.
        script.push(read_response(1));
    }
    script.push(ScriptedResponse::tool_call(
        "shell-start",
        MODEL,
        0,
        "shell-start",
        "shell",
        [json!({"command":command}).to_string()],
    ));
    script.push(read_response(0));
    let mut harness = harness_with_wire(
        wire,
        script,
        1_000_000,
        gated.clone(),
        vec![shell.clone()],
        None,
        0.5,
        |_| {},
    );
    let (run, parent, config) = match wake.clone() {
        Wake::Host => {
            let (_storage, config) = attach_store(&mut harness);
            let run = harness
                .runtime
                .delegate_chat(
                    "shell-wake",
                    Role::Worker,
                    "initial".into(),
                    chat_config("initial", true),
                )
                .unwrap();
            (run, None, Some((_storage, config)))
        }
        Wake::Parent(_) => {
            let parent = harness.runtime.delegate_background(
                Role::Orchestrator,
                "Coordinate".into(),
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..RunConfig::default()
                },
            );
            gated.child_started.notified().await;
            let run = harness
                .runtime
                .delegate_background_as_child(
                    parent,
                    Role::Worker,
                    "Run the command",
                    RunConfig::default(),
                )
                .unwrap();
            (run, Some(parent), None)
        }
    };
    // The command opens its end of the FIFO only once it runs, so the wake
    // below arrives while the start is waiting.
    read_fifo(ready).await;
    match (wake.clone(), parent) {
        (Wake::Host, _) => {
            harness
                .runtime
                .send_user_input(run, WAKE_TEXT.into(), Some("wake".into()))
                .unwrap();
        }
        (Wake::Parent(kind), Some(parent)) => {
            harness
                .runtime
                .send_agent_message(parent, run, kind, WAKE_TEXT, None)
                .unwrap();
        }
        (Wake::Parent(_), None) => unreachable!(),
    }
    // The next request holds the start's result and the message; its tool then
    // pauses, which is when the job handle is read from the wire.
    gated.started.notified().await;
    let requests = |harness: &Harness| -> Vec<Value> {
        let mut requests: Vec<_> = harness
            .mock
            .recorded_requests()
            .into_iter()
            .filter(|r| r.path == wire.path())
            .map(|r| r.body)
            .collect();
        if parent.is_some() {
            requests.remove(0);
        }
        requests
    };
    let handle = requests(&harness)[1]
        .to_string()
        .split("shell job: ")
        .nth(1)
        .unwrap()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .next()
        .unwrap()
        .to_owned();
    harness.mock.enqueue([
        ScriptedResponse::tool_call(
            "poll-response",
            MODEL,
            0,
            "poll-call",
            "shell",
            [json!({"action":"poll","job_id":handle}).to_string()],
        ),
        text_response("cache reuse after the wake"),
    ]);
    gated.release.notify_one();
    let mut events = through_tool_start(&mut harness.receiver, "poll-call").await;
    // Let the command end only once the model's own poll waits for it.
    write_fifo(release).await;
    let last = if parent.is_some() {
        AgentRunPhase::Done
    } else {
        AgentRunPhase::Waiting
    };
    events.extend(through_phase(&mut harness.receiver, run, last).await);

    let requests = requests(&harness);
    assert_eq!(requests.len(), 4);
    for later in &requests[1..] {
        assert_wake_history(wire, later, &handle, false);
    }
    assert_wake_history(wire, &requests[3], &handle, true);
    if let Some((_storage, config)) = config {
        assert_eq!(
            receipt(&harness, "wake").status,
            storage::HostInputStatus::Delivered
        );
        let record = storage::Database::open(&config)
            .unwrap()
            .run_context(&run.to_string())
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&record.host_inputs_json).unwrap(),
            ["initial", "wake"]
        );
        harness
            .runtime
            .stop(run, runtime::StopScope::SelfOnly)
            .unwrap();
        events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Stopped).await);
        verify_trace(&harness, run, &events, 0);
    } else {
        assert_eq!(harness.mock.remaining_scripts(), 0);
        // The parent's request already warmed the shared mock cache with the
        // common instructions, so the child's first request is not cold.
        let usage = events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Provider(ProviderEvent::RequestCompleted {
                    run_id: Some(id),
                    input_tokens,
                    cache_read_tokens,
                    ..
                }) if id == &run.to_string() => Some((*input_tokens, *cache_read_tokens)),
                EventKind::Diagnostic(diagnostic) if diagnostic.code == "CacheRegression" => {
                    panic!("{diagnostic:?}")
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(usage.len(), requests.len());
        for index in 1..requests.len() {
            assert_append_only(wire.protocol(), &requests[index - 1], &requests[index]).unwrap();
            assert!(
                usage[index].1 >= usage[index - 1].0,
                "request {index}: {usage:?}"
            );
        }
        let parent = parent.unwrap();
        harness.runtime.cancel(parent).unwrap();
        assert_eq!(
            harness.runtime.wait(parent).await.unwrap(),
            AgentRunPhase::Error
        );
    }
}

#[tokio::test]
async fn shell_host_input_wake_is_once_only_and_preserves_the_wire_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        shell_wake_scenario(wire, Wake::Host).await;
    }
}

#[tokio::test]
async fn shell_parent_message_wake_is_once_only_and_preserves_the_wire_prefix() {
    for (wire, kind) in [
        (Wire::ChatCompletions, event_bus::AgentMessageKind::Send),
        (Wire::Responses, event_bus::AgentMessageKind::Steering),
        (Wire::Codex, event_bus::AgentMessageKind::Send),
    ] {
        shell_wake_scenario(wire, Wake::Parent(kind)).await;
    }
}

/// One history item as the provider received it, whatever the wire shape.
#[derive(Debug)]
enum WireItem {
    Call { id: String, arguments: String },
    Result { id: String, body: String },
    User(String),
}

fn wire_items(wire: Wire, request: &Value) -> Vec<WireItem> {
    let mut items = Vec::new();
    if matches!(wire, Wire::ChatCompletions) {
        for message in request["messages"].as_array().unwrap() {
            for call in message["tool_calls"].as_array().into_iter().flatten() {
                items.push(WireItem::Call {
                    id: call["id"].as_str().unwrap().into(),
                    arguments: call["function"]["arguments"].as_str().unwrap().into(),
                });
            }
            match message["role"].as_str() {
                Some("tool") => items.push(WireItem::Result {
                    id: message["tool_call_id"].as_str().unwrap().into(),
                    body: message["content"].to_string(),
                }),
                Some("user") => items.push(WireItem::User(message.to_string())),
                _ => {}
            }
        }
    } else {
        for item in request["input"].as_array().unwrap() {
            match item["type"].as_str() {
                Some("function_call") => items.push(WireItem::Call {
                    id: item["call_id"].as_str().unwrap().into(),
                    arguments: item["arguments"].as_str().unwrap().into(),
                }),
                Some("function_call_output") => items.push(WireItem::Result {
                    id: item["call_id"].as_str().unwrap().into(),
                    body: item["output"].to_string(),
                }),
                _ if item["role"] == "user" => items.push(WireItem::User(item.to_string())),
                _ => {}
            }
        }
    }
    items
}

/// The history a wake leaves, read as structure: the start's own call has one
/// early-return result naming the job, the message follows it once, and once
/// the model polls that job, that poll's own call has the one terminal result.
fn assert_wake_history(wire: Wire, request: &Value, handle: &str, polled: bool) {
    let items = wire_items(wire, request);
    let only = |matching: &dyn Fn(&WireItem) -> bool, what: &str| {
        let found: Vec<_> = items
            .iter()
            .enumerate()
            .filter(|(_, item)| matching(item))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(found.len(), 1, "{what}: {items:#?}");
        found[0]
    };
    let call = |wanted: &'static str| move |item: &WireItem| matches!(item, WireItem::Call { id, .. } if id == wanted);
    let result = |wanted: &'static str| move |item: &WireItem| matches!(item, WireItem::Result { id, .. } if id == wanted);
    let body = |index: usize| match &items[index] {
        WireItem::Result { body, .. } => body.clone(),
        other => panic!("{other:?}"),
    };
    let start_call = only(&call("shell-start"), "the start call");
    let start_result = only(&result("shell-start"), "the start's result");
    let early = body(start_result);
    assert!(early.contains(WAKE_NOTICE), "{early}");
    assert!(early.contains("status: running"), "{early}");
    assert!(early.contains(&format!("action:poll with job_id:{handle}")));
    assert!(
        !early.contains(WAKE_TEXT),
        "the result never carries the body"
    );
    let wake = only(
        &|item| matches!(item, WireItem::User(text) if text.contains(WAKE_TEXT)),
        "the message body",
    );
    assert!(start_call < start_result && start_result < wake);
    if !polled {
        return;
    }
    let poll_call = only(&call("poll-call"), "the poll call");
    let poll_result = only(&result("poll-call"), "the poll's result");
    let WireItem::Call { arguments, .. } = &items[poll_call] else {
        unreachable!()
    };
    let arguments: Value = serde_json::from_str(arguments).unwrap();
    assert_eq!(arguments["action"], "poll");
    assert_eq!(arguments["job_id"], handle);
    assert!(wake < poll_call && poll_call < poll_result);
    let end = body(poll_result);
    assert!(
        end.contains("status: completed") && end.contains("finished"),
        "{end}"
    );
    assert!(!end.contains(WAKE_NOTICE), "{end}");
    let terminal = items
        .iter()
        .filter(|item| matches!(item, WireItem::Result { body, .. } if body.contains("status: completed")))
        .count();
    assert_eq!(
        terminal, 1,
        "only the poll's call carries the terminal result"
    );
}
