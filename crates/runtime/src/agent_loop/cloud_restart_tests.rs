//! A cloud run across real restarts. Each core runs on its own Tokio runtime, which is shut
//! down with the call stopped at one point of the dispatch, and the next one reopens the same
//! database.

use super::*;

/// A lane's root chat: a mixed batch of a core call `A` and an environment call `B`.
fn lane_config(harness: &Harness) -> RunConfig {
    RunConfig {
        lane_scope: Some(LaneScope::Lane),
        ..harness.config()
    }
}

fn on_a_core<T>(work: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(work)
}

struct Saved {
    _dir: tempfile::TempDir,
    base: PathBuf,
    database: PathBuf,
    run: RunId,
}

impl Saved {
    fn open(&self, setup: Setup) -> Harness {
        Harness::open(&self.base, &self.database, setup)
    }

    /// The database as it is now, to continue it in another way.
    fn copy(&self, name: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join(name);
        for suffix in ["", "-wal", "-shm"] {
            let mut source = self.database.clone().into_os_string();
            source.push(suffix);
            let mut target = database.clone().into_os_string();
            target.push(suffix);
            if Path::new(&source).exists() {
                std::fs::copy(source, target).unwrap();
            }
        }
        Self {
            _dir: dir,
            base: self.base.clone(),
            database,
            run: self.run,
        }
    }
}

/// The calls of the run that reached the dispatch or the journal, by call id.
fn count(attempts: &[testing::Attempt], call_id: &str) -> usize {
    attempts
        .iter()
        .filter(|attempt| attempt.call_id == call_id)
        .count()
}

fn rows(harness: &Harness, run: RunId, call_id: &str) -> usize {
    harness
        .storage
        .handle()
        .cloud_dispatches_of_run(run.to_string())
        .unwrap()
        .iter()
        .filter(|row| matches!(row, CloudDispatchRead::Readable(row) if row.call_id == call_id))
        .count()
}

/// Run the mixed batch until `B` reaches `stop`, then lose the core.
fn crash_at(stop: Stop) -> Saved {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let database = base.join("cloud.db");
    let run = on_a_core(async {
        let harness = Harness::open(
            &base,
            &database,
            Setup {
                responses: vec![calls(&[
                    ("A", "skill_load", json!({"name": "absent"})),
                    ("B", "shell", json!({"command": "true"})),
                ])],
                ..Default::default()
            },
        );
        harness.dispatch.stop_at("B", stop);
        let run = harness
            .runtime
            .delegate_chat("thread", Role::Worker, "go".into(), lane_config(&harness))
            .unwrap();
        tokio::select! {
            () = harness.dispatch.stopped() => {}
            ended = harness.end(run) => panic!(
                "the run ended before B was stopped: {ended:?} {:?}",
                harness.history()
            ),
        }

        let ledger = harness.descriptor(run).cloud_interruptions.unwrap();
        assert_eq!(ledger.calls.keys().collect::<Vec<_>>(), ["A", "B"]);
        assert_eq!(count(&harness.dispatch.attempts(), "B"), 1, "{stop:?}");
        assert_eq!(
            (
                rows(&harness, run, "B"),
                count(&harness.dispatch.sent(), "B")
            ),
            match stop {
                Stop::BeforeJournal => (0, 0),
                Stop::AfterCommit => (1, 0),
                Stop::AfterSend => (1, 1),
            },
            "{stop:?}"
        );
        run
    });
    Saved {
        _dir: dir,
        base,
        database,
        run,
    }
}

/// Continue the saved run with a new human message and let the turn complete. The run is a
/// chat, so it then waits for its user.
async fn continued(harness: &Harness, run: RunId) {
    let mut events = harness.runtime.shared.bus.subscribe();
    let continued = harness
        .runtime
        .continue_goal(run, "continue".into(), lane_config(harness))
        .unwrap();
    assert_eq!(continued, run);
    waiting(&mut events, run).await;
}

fn read_call(id: &str) -> Setup {
    Setup {
        responses: vec![calls(&[(id, "read", json!({"path": "sub/file.txt"}))])],
        ..Default::default()
    }
}

#[test]
fn a_restored_run_continues_and_never_sends_the_old_call_again() {
    for stop in [Stop::BeforeJournal, Stop::AfterCommit, Stop::AfterSend] {
        let saved = crash_at(stop);

        let first = on_a_core(async {
            let harness = saved.open(read_call("c2"));
            let before = harness.descriptor(saved.run).cloud_interruptions.unwrap();
            continued(&harness, saved.run).await;

            let told = format!("{:?}", harness.requests()[0]);
            assert!(told.contains("ToolExecutionOutcomeUnknown"), "{told}");
            assert!(told.contains(r#"\"call_id\":\"B\""#), "{told}");
            let attempts = harness.dispatch.attempts();
            assert_eq!(count(&attempts, "B"), 0, "{stop:?}");
            assert_eq!(count(&attempts, "c2"), 1, "{stop:?}");
            assert_eq!(count(&harness.dispatch.sent(), "c2"), 1);
            let after = harness.descriptor(saved.run);
            assert_eq!(after.interrupted_tool_calls, []);
            let ledger = after.cloud_interruptions.unwrap();
            assert_eq!(ledger.calls.keys().collect::<Vec<_>>(), ["A", "B", "c2"]);
            assert_eq!(ledger.calls["A"], before.calls["A"]);
            assert_eq!(ledger.calls["B"], before.calls["B"]);
            assert_eq!(attempts[0].interruption, ledger.calls["c2"]);
            ledger
        });

        on_a_core(async {
            let harness = saved.open(read_call("c3"));
            let mut events = harness.runtime.shared.bus.subscribe();
            let interactive = RunConfig {
                interactive: true,
                ..lane_config(&harness)
            };
            harness
                .runtime
                .continue_goal(saved.run, "once more".into(), interactive)
                .unwrap();
            waiting(&mut events, saved.run).await;

            // Even asked for directly, the restored id is not sent.
            let text = call_route(&harness, saved.run, "B").await;
            assert!(text.contains("no saved interruption record"), "{text}");
            let attempts = harness.dispatch.attempts();
            assert_eq!(count(&attempts, "B"), 0, "{stop:?}");
            assert_eq!(count(&attempts, "c3"), 1);
            let ledger = harness.descriptor(saved.run).cloud_interruptions.unwrap();
            assert_eq!(attempts[0].interruption, ledger.calls["c3"]);
            assert_eq!(ledger.calls["B"], first.calls["B"]);
            harness.runtime.cancel(saved.run).unwrap();
            let _ = harness.end(saved.run).await;
        });
    }
}

#[test]
fn a_restored_ledger_id_cannot_be_reused() {
    let saved = crash_at(Stop::AfterSend);
    on_a_core(async { continued(&saved.open(read_call("c2")), saved.run).await });
    for id in ["A", "B"] {
        let copy = saved.copy("reuse.db");
        on_a_core(async {
            let mut harness = copy.open(read_call(id));
            let before = harness.descriptor(copy.run).cloud_interruptions;
            harness
                .runtime
                .continue_goal(copy.run, "continue".into(), lane_config(&harness))
                .unwrap();

            let (error, _) = harness.failure(copy.run).await;

            assert!(error.contains(CLOUD_REUSED_TOOL_ID), "{error}");
            assert_eq!(harness.dispatch.attempts(), []);
            assert_eq!(harness.descriptor(copy.run).cloud_interruptions, before);
        });
    }
}

/// The paths that restore a Planner pass its saved mark on; the limit holds for the run
/// that already has a ledger.
#[test]
fn a_restored_confined_planner_reaches_no_environment_tool() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let database = base.join("cloud.db");
    let open = |id: &str| {
        Harness::open(
            &base,
            &database,
            Setup {
                responses: vec![calls(&[(id, "shell", json!({"command": "true"}))])],
                sandboxed: true,
                ..Default::default()
            },
        )
    };
    let confined = |harness: &Harness| RunConfig {
        planner_scratch: true,
        ..harness.config()
    };
    let run = on_a_core(async {
        let harness = open("c1");
        let run = harness
            .runtime
            .delegate_chat("thread", Role::Planner, "go".into(), confined(&harness))
            .unwrap();
        assert_eq!(harness.end(run).await, Ok(AgentRunPhase::Done));
        run
    });
    on_a_core(async {
        let harness = open("c2");
        let mut events = harness.runtime.shared.bus.subscribe();
        harness
            .runtime
            .continue_goal(run, "continue".into(), confined(&harness))
            .unwrap();
        waiting(&mut events, run).await;

        assert!(harness.descriptor(run).planner_scratch);
        let (text, is_error) = result_of(&harness.history(), "c2");
        assert!(is_error && text.contains("scratch-only limits"), "{text}");
        assert_eq!(harness.dispatch.attempts(), []);
    });
}

/// The CLI's rejected batch is never run, and its ids are judged like any other.
#[test]
fn a_rejected_sdk_batch_cannot_reuse_a_restored_ledger_id() {
    let saved = crash_at(Stop::AfterSend);
    on_a_core(async {
        let held = HeldView {
            target: HeldTarget {
                profile: "local".into(),
                model: "model".into(),
            },
            calls: vec![HeldCall {
                call_id: "B".into(),
                content: "<tool_use_error>Error: No such tool available</tool_use_error>".into(),
                is_error: true,
            }],
        };
        let mut harness = saved.open(Setup {
            responses: vec![calls(&[("B", providers::SDK_UNAVAILABLE_TOOL, json!({}))])],
            held: Some(held),
            ..Default::default()
        });
        harness
            .runtime
            .continue_goal(saved.run, "continue".into(), lane_config(&harness))
            .unwrap();

        let (error, _) = harness.failure(saved.run).await;

        assert!(error.contains(CLOUD_REUSED_TOOL_ID), "{error}");
        assert_eq!(harness.dispatch.attempts(), []);
    });
}

#[test]
fn a_restored_cloud_run_is_never_run_locally() {
    let saved = crash_at(Stop::AfterSend);
    on_a_core(async { continued(&saved.open(read_call("c2")), saved.run).await });
    for resolver in [None, Some(FixedResolver::Local), Some(FixedResolver::Fails)] {
        let copy = saved.copy("local.db");
        on_a_core(async {
            let mut harness = copy.open(Setup {
                resolver,
                ..read_call("c3")
            });
            let before = harness.descriptor(copy.run).cloud_interruptions;
            harness
                .runtime
                .continue_goal(copy.run, "continue".into(), lane_config(&harness))
                .unwrap();

            let (error, _) = harness.failure(copy.run).await;

            assert!(error.contains(RAN_IN_CLOUD), "{error}");
            assert_eq!(harness.requests(), Vec::<Vec<Message>>::new());
            assert_eq!(harness.dispatch.attempts(), []);
            assert_eq!(harness.descriptor(copy.run).cloud_interruptions, before);
        });
    }
}

#[path = "cloud_restart_notice_tests.rs"]
mod notices;
#[path = "cloud_run_js_tests.rs"]
mod run_js;
