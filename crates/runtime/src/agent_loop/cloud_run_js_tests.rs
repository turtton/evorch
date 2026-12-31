//! The calls a `run_js` program of a cloud run makes, through the agent loop, with the real
//! journal, a scripted environment and a `sh` worker in place of the JS engine. Every wait is
//! for the run's own end, for a call to reach a point in the dispatch, or for the worker to
//! read the line that lets it go on.

use remote_exec::protocol::WireResult;
use remote_exec::session::recovery::NOTICE_HEADER;
use remote_exec::session::{Refusal, UnknownReason};
use tools::tools::run_js::WorkerLauncher;

use super::notices::{delivered_bodiless, notice_receipts, notices_in};
use super::*;

/// A file the environment says it kept, which no program can reach.
const REMOTE_PATH: &str = "/remote/artifacts/out.txt";
const NOT_WHOLE: &str = "This call ran in the cloud environment, but run_js could not get its \
     whole output or where it continues";
const EARLIER_UNCONFIRMED: &str =
    "Not sent: an earlier cloud call of this run may still be running";
const RUN_STOPPED: &str = "run_js could not confirm that what it started has stopped";

fn launcher(script: &str) -> WorkerLauncher {
    WorkerLauncher::injected(
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
        "sh".into(),
        vec!["-c".into(), format!("read -r run\n{script}")],
    )
}

/// Where a program writes every reply it gets.
struct Log(tempfile::TempDir);

impl Log {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn file(&self) -> PathBuf {
        self.0.path().join("replies.jsonl")
    }

    fn program(&self) -> Program {
        Program {
            script: String::new(),
            log: self.file(),
            sent: 0,
        }
    }

    /// What the program was told for each call, in the order it read the replies.
    fn replies(&self) -> Vec<Value> {
        std::fs::read_to_string(self.file())
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap()["result"].clone())
            .collect()
    }
}

struct Program {
    script: String,
    log: PathBuf,
    sent: u32,
}

impl Program {
    fn send(mut self, name: &str, args: Value) -> Self {
        self.sent += 1;
        let message = json!({"type": "tool_call", "id": self.sent, "name": name, "args": args});
        self.script
            .push_str(&format!("printf '%s\\n' '{message}'\n"));
        self
    }

    fn receive(mut self) -> Self {
        self.script.push_str(&format!(
            "IFS= read -r reply\nprintf '%s\\n' \"$reply\" >> '{}'\n",
            self.log.display()
        ));
        self
    }

    fn call(self, name: &str, args: Value) -> Self {
        self.send(name, args).receive()
    }

    fn then(mut self, lines: &str) -> Self {
        self.script.push_str(lines);
        self
    }

    fn done(self) -> WorkerLauncher {
        launcher(&format!(
            "{}printf '%s\\n' '{{\"type\":\"done\",\"value\":null}}'\n",
            self.script
        ))
    }
}

/// `setup` with `run_js` driven by `worker`.
fn with_program(worker: WorkerLauncher, setup: Setup) -> Setup {
    Setup {
        extra: Some(Arc::new(tools::RunJs::with_launcher(worker))),
        ..setup
    }
}

fn enable(harness: &Harness) {
    harness.runtime.set_run_js_settings(config::RunJsConfig {
        enabled: true,
        scopes: vec!["worker".into()],
        ..Default::default()
    });
}

fn cloud(worker: WorkerLauncher, setup: Setup) -> Harness {
    let harness = Harness::new(with_program(worker, setup));
    enable(&harness);
    harness
}

fn run_js(id: &str) -> (&str, &str, Value) {
    (id, "run_js", json!({"code": "// the worker is scripted"}))
}

/// A batch of one program and, after it, a call of its own wave.
fn program_then_shell() -> ChatResponse {
    calls(&[run_js("js-1"), ("c2", "shell", json!({"command": "true"}))])
}

fn wire(content: impl Into<String>) -> WireResult {
    WireResult {
        content: content.into(),
        is_error: false,
        images: Vec::new(),
        detail: None,
        whole_text: None,
    }
}

fn completed(result: WireResult, settled: bool) -> RemoteOutcome {
    RemoteOutcome::Completed {
        result,
        settled,
        recovered: false,
    }
}

const FOOTER: &str = "\n\n[Output truncated (range limit: 300 lines / 16384 bytes). Continue \
                      with read({}).]";

/// A page of a file as the environment's `read` returns it.
fn read_page(body: &str, at: (u64, u64), next: Option<(u64, u64)>) -> WireResult {
    let mut result = wire(format!("{body}{}", next.map_or("", |_| FOOTER)));
    result.detail = Some(json!({
        "path": "/remote/file",
        "offset": at.0,
        "byte_offset": at.1,
        "bytes_returned": body.len(),
        "truncated": next.is_some(),
        "next_offset": next.map(|next| next.0),
        "next_byte_offset": next.map(|next| next.1),
    }));
    result
}

fn page() -> RemoteOutcome {
    completed(read_page("remote body", (1, 0), None), true)
}

fn reply(with: impl Fn(&RemoteCall) -> RemoteOutcome + Send + Sync + 'static) -> Reply {
    Box::new(with)
}

fn attempted(harness: &Harness) -> Vec<String> {
    harness
        .dispatch
        .attempts()
        .into_iter()
        .map(|attempt| attempt.call_id)
        .collect()
}

fn saved_history(harness: &Harness, run: RunId) -> Vec<Message> {
    let store = harness.runtime.shared.run_store.get().unwrap();
    let record = store.restore_record(run).unwrap().unwrap();
    serde_json::from_str(&record.messages_json).unwrap()
}

#[tokio::test]
async fn a_program_call_is_journaled_under_its_run_js_call_and_sent_once() {
    let log = Log::new();
    let worker = log
        .program()
        .call("read", json!({"path": "src/lib.rs"}))
        .done();
    let harness = cloud(
        worker,
        Setup {
            responses: vec![calls(&[run_js("js-1")])],
            reply: reply(|_| page()),
            ..Default::default()
        },
    );

    let run = harness.run().await;

    let sent = harness.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].call_id, "js-1/1");
    assert_eq!(sent[0].parent_call_id.as_deref(), Some("js-1"));
    assert_eq!(sent[0].args, json!({"path": "src/lib.rs"}));
    let ledger = harness.descriptor(run).cloud_interruptions.unwrap();
    assert_eq!(ledger.calls.keys().collect::<Vec<_>>(), ["js-1"]);
    let attempts = harness.dispatch.attempts();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].interruption, ledger.calls["js-1"]);
    let rows = harness
        .storage
        .handle()
        .cloud_dispatches_of_run(run.to_string())
        .unwrap();
    let [CloudDispatchRead::Readable(row)] = rows.as_slice() else {
        panic!("one row: {rows:?}");
    };
    assert_eq!(
        (row.call_id.as_str(), row.parent_call_id.as_deref()),
        ("js-1/1", Some("js-1"))
    );
    assert_eq!(row.interruption, ledger.calls["js-1"]);
    let [told] = &log.replies()[..] else {
        panic!("one reply");
    };
    assert_eq!(
        (&told["ok"], &told["text"], &told["next"]),
        (&json!(true), &json!("remote body"), &Value::Null)
    );
}

#[tokio::test]
async fn a_program_gets_the_whole_output_that_the_preview_does_not_show() {
    let secret = ["gh", "p_", &"a".repeat(36)].concat();
    let whole = format!("exit_code: 0\nONLY-IN-THE-WHOLE\n{secret}\nlast line");
    let log = Log::new();
    let worker = log
        .program()
        .call("shell", json!({"command": "true"}))
        .done();
    let harness = cloud(
        worker,
        Setup {
            responses: vec![calls(&[run_js("js-1")])],
            reply: reply(move |_| {
                let mut result = wire(format!(
                    "last line\n[Output artifact: {REMOTE_PATH}; captured 9 of 9 bytes; complete]"
                ));
                result.detail = Some(json!({"shell": {"exit_code": 0, "header": false},
                                            "output_artifact": {"path": REMOTE_PATH}}));
                result.whole_text = Some(whole.clone());
                completed(result, true)
            }),
            ..Default::default()
        },
    );

    harness.run().await;

    let [told] = &log.replies()[..] else {
        panic!("one reply");
    };
    let text = told["text"].as_str().unwrap();
    assert!(text.contains("ONLY-IN-THE-WHOLE"), "{text}");
    assert!(!told.to_string().contains(&secret), "{told}");
    assert!(!told.to_string().contains(REMOTE_PATH), "{told}");
    assert!(!format!("{:?}", harness.history()).contains(&secret));
}

#[tokio::test]
async fn program_calls_run_between_the_calls_around_the_program() {
    let log = Log::new();
    let worker = log
        .program()
        .send("read", json!({"path": "a"}))
        .send("read", json!({"path": "b"}))
        .receive()
        .receive()
        .done();
    let harness = cloud(
        worker,
        Setup {
            responses: vec![calls(&[
                ("c1", "read", json!({"path": "before"})),
                run_js("js-1"),
                ("c2", "read", json!({"path": "after"})),
            ])],
            reply: reply(|_| page()),
            ..Default::default()
        },
    );

    harness.run().await;

    let mut sent: Vec<_> = harness
        .dispatch
        .sent()
        .into_iter()
        .map(|attempt| attempt.call_id)
        .collect();
    sent[1..3].sort();
    assert_eq!(sent, ["c1", "js-1/1", "js-1/2", "c2"]);
    assert_eq!(log.replies().len(), 2);
}

#[tokio::test]
async fn a_busy_environment_is_told_to_the_program_and_the_run_goes_on() {
    let log = Log::new();
    let worker = log.program().call("read", json!({"path": "a"})).done();
    let harness = cloud(
        worker,
        Setup {
            responses: vec![calls(&[run_js("js-1")])],
            reply: reply(|_| RemoteOutcome::NotStarted(Refusal::Busy)),
            ..Default::default()
        },
    );

    harness.run().await;

    let [told] = &log.replies()[..] else {
        panic!("one reply");
    };
    assert_eq!(told["ok"], json!(false));
    assert_eq!(
        told["text"],
        json!("Not run in the cloud environment (the environment is busy). It is not sent again.")
    );
    assert_eq!(attempted(&harness), ["js-1/1"]);
}

#[tokio::test]
async fn after_a_call_of_unknown_outcome_no_program_call_is_sent() {
    for lost in [true, false] {
        let log = Log::new();
        let worker = log
            .program()
            .call("read", json!({"path": "a"}))
            .call("write", json!({"path": "a", "content": "b"}))
            .done();
        let mut harness = cloud(
            worker,
            Setup {
                responses: vec![program_then_shell()],
                reply: reply(move |call| match call.tool.as_str() {
                    "read" if lost => RemoteOutcome::Unknown {
                        reason: UnknownReason::Expired,
                        observed: None,
                        settled: false,
                    },
                    "read" => page(),
                    _ => completed(wire("done"), true),
                }),
                ..Default::default()
            },
        );

        if lost {
            let run = harness.start();
            let (error, _) = harness.failure(run).await;
            assert!(error.contains(RUN_STOPPED), "{error}");
            let replies = log.replies();
            let told = replies[0]["text"].as_str().unwrap();
            assert!(told.contains("May have run; outcome unknown"), "{told}");
            assert!(told.contains("It is not sent again"), "{told}");
            let told = replies[1]["text"].as_str().unwrap();
            assert!(told.starts_with(EARLIER_UNCONFIRMED), "{told}");
            // Neither the write nor the call of the next wave was given to the environment.
            assert_eq!(attempted(&harness), ["js-1/1"]);
        } else {
            harness.run().await;
            assert_eq!(attempted(&harness), ["js-1/1", "js-1/2", "c2"]);
        }
    }
}

#[tokio::test]
async fn a_program_that_leaves_a_call_unproven_stops_the_run() {
    for ended_early in [true, false] {
        let log = Log::new();
        let gate = log.0.path().join("go");
        let program = log.program();
        let worker = if ended_early {
            // The program ends while its call is still out, once the test says it is there.
            let made = std::process::Command::new("mkfifo")
                .arg(&gate)
                .status()
                .unwrap();
            assert!(made.success());
            program
                .send("read", json!({"path": "a"}))
                .then(&format!("read -r _ < '{}'\n", gate.display()))
                .done()
        } else {
            program.call("read", json!({"path": "a"})).done()
        };
        let mut harness = cloud(
            worker,
            Setup {
                responses: vec![program_then_shell()],
                reply: reply(|_| completed(read_page("body", (1, 0), None), false)),
                ..Default::default()
            },
        );
        if ended_early {
            harness.dispatch.stop_at("js-1/1", Stop::AfterSend);
        }

        let run = harness.start();
        if ended_early {
            harness.dispatch.stopped().await;
            tokio::task::spawn_blocking(move || std::fs::write(gate, "go\n").unwrap())
                .await
                .unwrap();
        }
        let (error, events) = harness.failure(run).await;

        assert!(error.contains(RUN_STOPPED), "{error}");
        let [(told, is_error)] = &Harness::completed(&events, "js-1")[..] else {
            panic!("one end of the program");
        };
        assert!(
            *is_error && told.contains("treat their effects as unknown"),
            "{told}"
        );
        assert_eq!(attempted(&harness), ["js-1/1"], "{ended_early}");
    }
}

#[derive(Debug, Clone, Copy)]
enum Interruption {
    Stop,
    Cancel,
    TaskFailure,
}

#[tokio::test]
async fn an_interrupted_program_is_recorded_as_possibly_run_in_the_environment() {
    // With a call after the program, the run ends with the batch unfinished, which the saved
    // history does not keep; without one, the history keeps the program's result.
    for (interruption, followed) in [
        (Interruption::Stop, false),
        (Interruption::Cancel, false),
        (Interruption::TaskFailure, false),
        (Interruption::TaskFailure, true),
    ] {
        let log = Log::new();
        let worker = log.program().call("read", json!({"path": "a"})).done();
        let task_fails = matches!(interruption, Interruption::TaskFailure);
        let mut harness = cloud(
            worker,
            Setup {
                responses: vec![if followed {
                    program_then_shell()
                } else {
                    calls(&[run_js("js-1")])
                }],
                reply: reply(move |_| {
                    assert!(!task_fails, "arranged failure of the dispatch");
                    page()
                }),
                ..Default::default()
            },
        );
        if !task_fails {
            harness.dispatch.stop_at("js-1/1", Stop::AfterSend);
        }

        let run = harness.start();
        match interruption {
            Interruption::Stop => {
                harness.dispatch.stopped().await;
                harness.runtime.stop(run, StopScope::SelfOnly).unwrap();
            }
            Interruption::Cancel => {
                harness.dispatch.stopped().await;
                harness.runtime.cancel(run).unwrap();
            }
            Interruption::TaskFailure => {}
        }
        let (error, events) = harness.failure(run).await;

        assert!(error.contains(RUN_STOPPED), "{interruption:?}: {error}");
        let expected = (ENVIRONMENT_INTERRUPTED.to_owned(), true);
        assert_eq!(
            Harness::completed(&events, "js-1"),
            std::slice::from_ref(&expected),
            "{interruption:?}"
        );
        if !followed {
            assert_eq!(
                result_of(&saved_history(&harness, run), "js-1"),
                expected,
                "{interruption:?}"
            );
        }
        assert!(
            harness
                .descriptor(run)
                .interrupted_tool_calls
                .iter()
                .any(|call| call.call_id == "js-1"),
            "{interruption:?}"
        );
        assert_eq!(attempted(&harness), ["js-1/1"], "{interruption:?}");
    }
}

fn program_setup(setup: Setup) -> Setup {
    let worker = Program {
        script: String::new(),
        log: "/dev/null".into(),
        sent: 0,
    }
    .call("read", json!({"path": "a"}))
    .done();
    with_program(worker, setup)
}

/// Run a program until its call reaches `stop`, then lose the core, or stop the run.
fn lose_a_program(stop: Stop, stopped: bool) -> Saved {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let database = base.join("cloud.db");
    let run = on_a_core(async {
        let mut harness = Harness::open(
            &base,
            &database,
            program_setup(Setup {
                responses: vec![calls(&[run_js("B")])],
                reply: reply(|_| page()),
                ..Default::default()
            }),
        );
        enable(&harness);
        harness.dispatch.stop_at("B/1", stop);
        let run = harness
            .runtime
            .delegate_chat("thread", Role::Worker, "go".into(), lane_config(&harness))
            .unwrap();
        tokio::select! {
            () = harness.dispatch.stopped() => {}
            ended = harness.end(run) => panic!(
                "the run ended before B/1 was stopped: {ended:?} {:?}",
                harness.history()
            ),
        }
        assert_eq!(
            (
                rows(&harness, run, "B/1"),
                count(&harness.dispatch.sent(), "B/1")
            ),
            match stop {
                Stop::BeforeJournal => (0, 0),
                Stop::AfterCommit => (1, 0),
                Stop::AfterSend => (1, 1),
            },
            "{stop:?}"
        );
        if stopped {
            harness.runtime.stop(run, StopScope::SelfOnly).unwrap();
            let (error, _) = harness.failure(run).await;
            assert!(error.contains(RUN_STOPPED), "{error}");
            assert!(
                harness
                    .descriptor(run)
                    .interrupted_tool_calls
                    .iter()
                    .any(|call| call.call_id == "B")
            );
        }
        run
    });
    Saved {
        _dir: dir,
        base,
        database,
        run,
    }
}

/// Continue `saved` and check what it is told once and never sends again.
fn told_once_and_not_sent_again(saved: &Saved) {
    on_a_core(async {
        let harness = saved.open(program_setup(read_call("c2")));
        enable(&harness);

        continued(&harness, saved.run).await;

        let request = &harness.requests()[0];
        let [notice] = notices_in(request)[..] else {
            panic!("{NOTICE_HEADER}: {request:?}");
        };
        assert!(notice.contains("Tool call B (tool run_js)"), "{notice}");
        assert_eq!(notices_in(&saved_history(&harness, saved.run)), [notice]);
        assert_eq!(notice_receipts(saved), [delivered_bodiless()]);
        assert_eq!(attempted(&harness), ["c2"]);
    });
}

#[test]
fn a_restored_run_is_told_of_its_program_once_and_sends_none_of_its_calls_again() {
    for stop in [Stop::BeforeJournal, Stop::AfterCommit, Stop::AfterSend] {
        told_once_and_not_sent_again(&lose_a_program(stop, false));
    }
}

#[test]
fn a_stopped_program_is_told_once_after_a_restart() {
    told_once_and_not_sent_again(&lose_a_program(Stop::AfterSend, true));
}

/// The same program with its files on this machine and in the environment.
async fn reads_on(
    resolver: FixedResolver,
    reads: &[&str],
    budget: u32,
) -> (Harness, Result<(), String>) {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let mut program = Program {
        script: String::new(),
        log: "/dev/null".into(),
        sent: 0,
    };
    for path in reads {
        program = program.call("read", json!({"path": base.join(path)}));
    }
    let harness = Harness::open(
        &base,
        &base.join("cloud.db"),
        with_program(
            program.done(),
            Setup {
                resolver: Some(resolver),
                responses: vec![calls(&[run_js("js-1")])],
                reply: reply(|_| page()),
                ..Default::default()
            },
        ),
    );
    let harness = Harness {
        _dir: Some(dir),
        ..harness
    };
    enable(&harness);
    let config = RunConfig {
        budget: crate::budget_tracker::BudgetSettings {
            max_file_rereads: budget,
            // Repeated identical calls are a different guard.
            max_identical_tool_call_repeats: u32::MAX,
            ..Default::default()
        },
        ..harness.config()
    };
    let run = harness
        .runtime
        .delegate_chat("thread", Role::Worker, "go".into(), config)
        .unwrap();
    let ended = match harness.end(run).await {
        Ok(AgentRunPhase::Done) => Ok(()),
        other => Err(format!("{other:?}")),
    };
    (harness, ended)
}

#[tokio::test]
async fn a_program_call_in_the_environment_selects_no_local_rules() {
    for resolver in [FixedResolver::Local, FixedResolver::Cloud] {
        let local = resolver == FixedResolver::Local;

        let (harness, ended) = reads_on(
            resolver,
            &["allowed/file.txt", "project/sub/file.txt"],
            u32::MAX,
        )
        .await;

        assert_eq!(ended, Ok(()), "{resolver:?}");
        let history = format!("{:?}", harness.history());
        // The local control shows that these calls do select rules when they run here.
        assert_eq!(history.contains(NESTED_RULE), local, "{history}");
        assert_eq!(history.contains(ALLOWED_RULE), local, "{history}");
        assert_eq!(harness.dispatch.sent().len(), if local { 0 } else { 2 });
    }
}

#[tokio::test]
async fn a_program_call_in_the_environment_is_not_counted_as_rereading_a_local_file() {
    for resolver in [FixedResolver::Local, FixedResolver::Cloud] {
        let file = "project/sub/file.txt";

        let (_, ended) = reads_on(resolver, &[file, file, file], 1).await;

        // Only the local control reads a file of this machine again and again.
        assert_eq!(
            ended.is_err(),
            resolver == FixedResolver::Local,
            "{ended:?}"
        );
    }
}

/// Everything a program and the interface were told of the calls of `js-1`.
fn told(events: &mut [EventReceiver], log: &Log) -> String {
    let calls = log.replies().len();
    let mut told = format!("{:?}", log.replies());
    for receiver in events {
        let mut ended = 0;
        for event in receiver.drain_pending_snapshot() {
            if let EventKind::Tool(ToolEvent::ToolCompleted {
                call_id,
                output,
                detail,
                ..
            }) = event.kind
                && call_id.starts_with("js-1/")
            {
                ended += 1;
                told.push_str(&format!("{output:?}{detail:?}"));
            }
        }
        // Each call's end was looked at, so a missing path is not a missing event.
        assert_eq!(ended, calls);
    }
    told
}

fn assert_no_artifact_path(told: &str) {
    let store = tools::output::output_root_path().unwrap();
    assert!(!told.contains(REMOTE_PATH), "{told}");
    assert!(!told.contains(store.to_str().unwrap()), "{told}");
}

#[tokio::test]
async fn a_program_follows_both_positions_of_a_read_to_the_end_of_the_file() {
    let log = Log::new();
    // Reads on until no `next` is offered, with both positions of the one offered.
    let worker = launcher(&format!(
        r#"args='{{"path":"big.txt"}}'
n=0
while [ "$n" -lt 8 ]; do
  n=$((n+1))
  printf '{{"type":"tool_call","id":%d,"name":"read","args":%s}}\n' "$n" "$args"
  IFS= read -r reply
  printf '%s\n' "$reply" >> '{log}'
  next=$(printf '%s' "$reply" | sed -n 's/.*"next":{{\([^}}]*\)}}.*/\1/p')
  [ -n "$next" ] || break
  offset=$(printf '%s' "$next" | sed -n 's/.*"offset":\([0-9][0-9]*\).*/\1/p')
  byte=$(printf '%s' "$next" | sed -n 's/.*"byte_offset":\([0-9][0-9]*\).*/\1/p')
  args="{{\"path\":\"big.txt\",\"offset\":$offset,\"byte_offset\":$byte}}"
done
printf '%s\n' '{{"type":"done","value":null}}'
"#,
        log = log.file().display()
    ));
    let harness = cloud(
        worker,
        Setup {
            responses: vec![calls(&[run_js("js-1")])],
            reply: reply(|call| {
                let position = |key: &str| call.args.get(key).and_then(Value::as_u64);
                let result = match (position("offset"), position("byte_offset")) {
                    (None, None) => read_page("line one\n", (1, 0), Some((2, 0))),
                    // A long line is cut: the next page is in the same line.
                    (Some(2), Some(0)) => read_page("a long ", (2, 0), Some((2, 7))),
                    (Some(2), Some(7)) => read_page("line two\nlast\n", (2, 7), None),
                    other => panic!("an unexpected page: {other:?}"),
                };
                completed(result, true)
            }),
            ..Default::default()
        },
    );
    let mut events = [
        harness.runtime.shared.bus.subscribe(),
        harness.runtime.shared.bus.subscribe_for_storage(),
    ];

    harness.run().await;

    let args: Vec<_> = harness
        .sent
        .lock()
        .unwrap()
        .iter()
        .map(|call| call.args.clone())
        .collect();
    assert_eq!(
        args,
        [
            json!({"path": "big.txt"}),
            json!({"path": "big.txt", "offset": 2, "byte_offset": 0}),
            json!({"path": "big.txt", "offset": 2, "byte_offset": 7}),
        ]
    );
    let text: String = log
        .replies()
        .iter()
        .map(|told| told["text"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(text, "line one\na long line two\nlast\n");
    assert_no_artifact_path(&told(&mut events, &log));
}

/// The remote reference an executor puts after a preview, with its detail.
fn kept_there(preview: &str, mut detail: Value) -> WireResult {
    let mut result = wire(format!(
        "{preview}\n[Output artifact: {REMOTE_PATH}; captured 9 of 9 bytes; complete]"
    ));
    detail["output_artifact"] = json!({"path": REMOTE_PATH});
    result.detail = Some(detail);
    result
}

/// What the program must be told of a call.
#[derive(Debug, Clone, Copy)]
enum Told {
    NotWhole,
    /// The failure the environment reported.
    Failed,
    /// The start of the output, said to be cut, with nothing to read on.
    Cut,
    Whole,
}

#[tokio::test]
async fn a_program_is_never_given_part_of_an_output_as_the_whole_of_it() {
    let long = "line\n".repeat(8000);
    let typed = |next_offset: Value, next_byte_offset: Value| {
        json!({"offset": 1, "byte_offset": 0, "truncated": true,
               "next_offset": next_offset, "next_byte_offset": next_byte_offset})
    };
    let page_with = |body: String, detail: Value| {
        let mut result = wire(body);
        result.detail = Some(detail);
        result
    };
    let mut lost = kept_there("preview", json!({}));
    lost.whole_text = Some(format!("page{FOOTER}"));
    let mut whole = kept_there(
        "tail of the log",
        json!({"shell": {"exit_code": 0, "header": false}}),
    );
    whole.whole_text = Some("exit_code: 0\nWHOLE-OF-THE-LOG\ntail of the log".into());
    let mut failed = wire(long.clone());
    failed.is_error = true;
    let cases = [
        // The core cuts a success, then a failure.
        ("shell", wire(long), Told::NotWhole),
        ("shell", failed, Told::Failed),
        // The environment cut the page and its positions are gone with the detail.
        ("read", lost, Told::NotWhole),
        (
            "read",
            page_with(format!("page{FOOTER}"), typed(Value::Null, json!(3))),
            Told::NotWhole,
        ),
        (
            "read",
            page_with(format!("page{FOOTER}"), typed(json!(2), Value::Null)),
            Told::NotWhole,
        ),
        (
            "read",
            page_with("page".into(), typed(json!(2), json!(3))),
            Told::NotWhole,
        ),
        // The file holds the words `run_js` cuts from.
        (
            "read",
            read_page(
                "before\n[Output truncated; a line of the file\n",
                (1, 0),
                Some((9, 0)),
            ),
            Told::NotWhole,
        ),
        (
            "read",
            kept_there(&format!("preview{FOOTER}"), typed(json!(2), json!(3))),
            Told::NotWhole,
        ),
        // More than the environment keeps whole.
        (
            "shell",
            kept_there(
                "tail of the log",
                json!({"shell": {"exit_code": 0, "header": false}}),
            ),
            Told::Cut,
        ),
        ("shell", whole, Told::Whole),
    ];
    let log = Log::new();
    let mut program = log.program();
    for (index, (tool, ..)) in cases.iter().enumerate() {
        let args = if *tool == "read" {
            json!({"path": format!("file-{index}")})
        } else {
            json!({"command": format!("command-{index}")})
        };
        program = program.call(tool, args);
    }
    let replies: Vec<WireResult> = cases.iter().map(|(_, result, _)| result.clone()).collect();
    let harness = cloud(
        program.done(),
        Setup {
            responses: vec![calls(&[run_js("js-1")])],
            reply: reply(move |call| {
                let seq: usize = call.call_id.rsplit('/').next().unwrap().parse().unwrap();
                completed(replies[seq - 1].clone(), true)
            }),
            ..Default::default()
        },
    );
    let mut events = [
        harness.runtime.shared.bus.subscribe(),
        harness.runtime.shared.bus.subscribe_for_storage(),
    ];

    harness.run().await;

    let replies = log.replies();
    assert_eq!(replies.len(), cases.len());
    for (index, (told, (_, _, expected))) in replies.iter().zip(&cases).enumerate() {
        let text = told["text"].as_str().unwrap();
        let said = |ok: bool, truncated: bool| {
            assert_eq!(
                (&told["ok"], &told["truncated"], &told["next"]),
                (&json!(ok), &json!(truncated), &Value::Null),
                "case {index}: {told}"
            );
        };
        match expected {
            Told::NotWhole => {
                said(false, false);
                assert!(text.starts_with(NOT_WHOLE), "case {index}: {text}");
            }
            Told::Failed => {
                assert_eq!((&told["ok"], &told["next"]), (&json!(false), &Value::Null));
                assert!(text.starts_with("line\n"), "case {index}: {text}");
            }
            Told::Cut => {
                said(true, true);
                assert_eq!(text, "tail of the log", "case {index}");
            }
            Told::Whole => {
                said(true, false);
                assert!(text.contains("WHOLE-OF-THE-LOG"), "case {index}: {text}");
            }
        }
    }
    assert_no_artifact_path(&told(&mut events, &log));
}
