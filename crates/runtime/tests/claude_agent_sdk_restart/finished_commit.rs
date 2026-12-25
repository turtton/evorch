//! A finished SDK root's continuation whose new checkpoint is committed but whose host record of
//! it is not: the one state in which the boundary was started, the host may have committed it,
//! and the new session never took the run over. The real routing factory, runtime and agent loop
//! run against the pinned bundle and the offline loopback mock; the commit is real and only the
//! intent save that follows it is failed, through the runtime's test seam.
use super::*;
use claude_agent_sdk_support::no_boundary::{
    stored, stored_checkpoints as stored_checkpoint_list, stored_messages,
};

fn intent_json(rig: &Rig) -> Vec<u8> {
    let [dir] = rig.run_dirs().try_into().expect("one run dir");
    std::fs::read(dir.join("intent.json")).expect("the mark is on disk")
}

async fn error_reason(events: &mut event_bus::EventReceiver, run: RunId) -> String {
    use event_bus::{EventKind, LifecycleEvent};
    loop {
        let event = events.recv().await.expect("the bus stays open");
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id, to, reason, ..
        }) = &event.kind
            && run_id == &run.to_string()
            && *to == AgentRunPhase::Error
        {
            return reason.clone().unwrap_or_default();
        }
    }
}

fn refused(result: Result<RunId, runtime::RuntimeError>) -> String {
    match result {
        Err(runtime::RuntimeError::RunRestoreFailed {
            reason: runtime::RunRestoreFailure::UnsupportedConfig(reason),
            ..
        }) => reason,
        other => panic!("expected a refused restore, got {other:?}"),
    }
}

fn sql(rig: &Rig, statements: &str) {
    rusqlite::Connection::open(rig.dir.path().join("sdk-e2e.db"))
        .unwrap()
        .execute_batch(statements)
        .unwrap();
}

/// Changes the text of one saved message in the host's database, keeping the row's own digest
/// consistent with it (a short message is stored as its plain serialization).
fn rewrite_stored_message(rig: &Rig, run: RunId, from: &str, to: &str) {
    use sha2::Digest as _;
    assert_eq!(from.len(), to.len(), "the stored lengths stay");
    let db = rusqlite::Connection::open(rig.dir.path().join("sdk-e2e.db")).unwrap();
    let rows: Vec<(i64, Vec<u8>)> =
        db.prepare("SELECT id, skeleton FROM run_messages WHERE run_id = ?1 AND codec = 0")
            .unwrap()
            .query_map([run.to_string()], |row| {
                let skeleton = match row.get_ref(1)? {
                    rusqlite::types::ValueRef::Text(bytes)
                    | rusqlite::types::ValueRef::Blob(bytes) => bytes.to_vec(),
                    other => panic!("unexpected skeleton {other:?}"),
                };
                Ok((row.get(0)?, skeleton))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
    let mut changed = 0;
    for (id, skeleton) in rows {
        let text = String::from_utf8(skeleton).unwrap();
        if !text.contains(from) {
            continue;
        }
        let text = text.replace(from, to);
        let digest = sha2::Sha256::digest(text.as_bytes()).to_vec();
        db.execute(
            "UPDATE run_messages SET skeleton = ?1, msg_sha256 = ?2 WHERE id = ?3",
            rusqlite::params![text.as_bytes(), digest, id],
        )
        .unwrap();
        changed += 1;
    }
    assert_eq!(changed, 1, "one saved message holds the text");
}

fn refusal_of(result: Result<RunId, runtime::RuntimeError>) -> Option<String> {
    result.err().map(|error| refused(Err(error)))
}

fn press(process: &Process, run: RunId) -> Result<RunId, runtime::RuntimeError> {
    let observation = process.runtime.observe_chat_resume(run).confirming_stop();
    process
        .runtime
        .resume_chat_observed(run, run_config(), observation)
}

fn occurrences(text: &str, needle: &str) -> usize {
    text.matches(needle).count()
}

/// The request's tool catalog by name: the set of tools and their schemas, not their order.
fn tools_of(request: &Recorded) -> BTreeMap<String, Value> {
    catalog(request)
        .into_iter()
        .map(|tool| (tool["name"].as_str().unwrap().to_owned(), tool))
        .collect()
}

/// A finished root whose continuation committed its checkpoint and was interrupted before its
/// new session took the run over, with the end of the failed run not saved: what a crash right
/// after the commit leaves. The run ended in Error on its tool budget, so earlier inputs are
/// carried by the continuation's checkpoint.
struct Committed {
    rig: Rig,
    run: RunId,
    /// The requests and checkpoints before the continuation.
    requests: usize,
    checkpoints: usize,
    /// The IDs of the calls the history holds.
    calls: Vec<String>,
}

impl Committed {
    async fn make() -> Self {
        use runtime::budget_tracker::{BudgetSettings, ResourceLimit};
        let rig = Rig::start().await.with_storage();
        let mut events = rig.bus.subscribe();
        let run = rig
            .runtime
            .delegate_chat(
                "sdk-finished-commit",
                Role::Worker,
                "first question".to_owned(),
                RunConfig {
                    budget: BudgetSettings {
                        max_tool_calls: ResourceLimit::Bounded(2),
                        ..Default::default()
                    },
                    ..run_config()
                },
            )
            .expect("the chat starts");
        let read = format!(r#"read it [call-tool:{READ}:{{"path":"a.txt"}}]"#);
        until_phase(&mut events, run, AgentRunPhase::Waiting).await;
        turn_of(&rig, &mut events, run, "an answered input").await;
        turn_of(&rig, &mut events, run, &read).await;
        rig.runtime.send_message(run, read).unwrap();
        until_phase(&mut events, run, AgentRunPhase::Error).await;
        rig.settle().await;
        sdk::wait_retired().await;
        let requests = rig.mock.requests().len();
        let checkpoints = stored_checkpoint_list(&rig, run).len();
        let calls: Vec<String> = stored_messages(&rig, run)
            .iter()
            .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
            .filter(|block| block["type"] == "tool_use")
            .map(|block| block["id"].as_str().unwrap().to_owned())
            .collect();
        assert!(!calls.is_empty());

        // The terminal save of the failed run does not happen, and the save of the host's
        // intent right after the commit fails: the new session is never adopted.
        sql(
            &rig,
            "CREATE TRIGGER reject_terminal BEFORE UPDATE ON run_contexts \
             WHEN OLD.terminal_phase = 'Checkpoint' AND NEW.terminal_phase = 'Error' \
             BEGIN SELECT RAISE(ABORT, 'terminal save rejected'); END;",
        );
        rig.runtime
            .arm_save_fault_after_checkpoint_commit_for_tests(run, checkpoints + 1);
        rig.runtime
            .continue_goal(run, "carry on".into(), run_config())
            .unwrap();
        let reason = error_reason(&mut events, run).await;
        assert!(reason.contains("injected"), "the save failed: {reason}");
        rig.settle().await;
        sql(&rig, "DROP TRIGGER reject_terminal;");
        Self {
            rig,
            run,
            requests,
            checkpoints,
            calls,
        }
    }

    fn mark(&self) -> Value {
        serde_json::from_slice(&intent_json(&self.rig)).unwrap()
    }

    /// What a refused redo must not have changed.
    fn untouched(&self) -> (Vec<u8>, usize, u64, Vec<Value>) {
        (
            intent_json(&self.rig),
            self.rig.mock.requests().len(),
            self.rig.ledger.child_stats().registered,
            stored_checkpoint_list(&self.rig, self.run),
        )
    }

    /// The core restarts and its user presses Continue: the run's record is not finished, so
    /// the run ends at once, saying nothing was done.
    async fn restart_and_press_once(&self) -> (Process, event_bus::EventReceiver) {
        self.rig.restart_sdk_host();
        let process = self.rig.next_process(false);
        let mut events = process.bus.subscribe();
        press(&process, self.run).expect("the first Continue is taken");
        let reason = error_reason(&mut events, self.run).await;
        assert!(reason.contains("Nothing was done"), "{reason}");
        assert!(reason.contains("once more"), "{reason}");
        assert!(!reason.contains("cannot be read"), "{reason}");
        self.rig.settle().await;
        (process, events)
    }

    /// The second Continue is refused because the record does not prove the host's history:
    /// before anything is launched, and with nothing changed.
    async fn assert_redo_refused_by_the_proof(&self) {
        let untouched = self.untouched();
        let (process, mut events) = self.restart_and_press_once().await;
        assert_eq!(self.untouched(), untouched);
        press(&process, self.run).expect("the second Continue is taken");
        let reason = error_reason(&mut events, self.run).await;
        assert!(reason.contains("does not match the history"), "{reason}");
        self.rig.settle().await;
        assert_eq!(self.untouched(), untouched);
        assert!(
            self.rig.copy_of(self.run).is_none(),
            "no session was started"
        );
    }
}

// Given: a finished SDK root whose continuation committed its checkpoint and crashed before its
//        new session took the run over
// When: the core restarts, its user sends a message, presses Continue, resumes the run, compacts
//       it, and presses Continue again
// Then: only the second Continue redoes the continuation, once: the new session gets one host
//       summary made as if the committed checkpoint were not there, the record keeps that
//       checkpoint with the new one after it, and nothing else was launched or sent
#[tokio::test(flavor = "multi_thread")]
async fn a_committed_checkpoint_that_never_reached_its_session_is_redone_once_by_continue() {
    let committed = Committed::make().await;
    let (rig, run) = (&committed.rig, committed.run);
    let record = stored(rig, run);
    assert_eq!(record.terminal_phase, "Checkpoint");
    let saved = stored_checkpoint_list(rig, run);
    assert_eq!(saved.len(), committed.checkpoints + 1);
    let aborted = saved.last().unwrap().clone();
    let mark = committed.mark();
    assert_eq!(mark["finished"]["stage"], "staged", "{mark}");
    assert_eq!(aborted["id"], mark["key"]["checkpoint"]);
    let input_at = stored_messages(rig, run)
        .iter()
        .position(|message| message.to_string().contains("carry on"))
        .unwrap();
    assert_eq!(aborted["range"][1], json!(input_at));
    let summary = aborted["summary"].to_string();
    assert_eq!(occurrences(&summary, "an answered input"), 1, "{summary}");
    assert_eq!(occurrences(&summary, "結果不明"), 1, "{summary}");
    assert!(rig.copy_of(run).is_none(), "no session took the run over");
    assert_eq!(rig.mock.requests().len(), committed.requests);

    rig.restart_sdk_host();
    let process = rig.next_process(false);
    let untouched = committed.untouched();
    let reason = refused(
        process
            .runtime
            .continue_goal(run, "again".into(), run_config()),
    );
    assert!(reason.contains("was started"), "{reason}");
    assert!(reason.contains("nothing was sent"), "{reason}");

    let mut events = process.bus.subscribe();
    press(&process, run).expect("the first Continue is taken");
    let reason = error_reason(&mut events, run).await;
    assert!(reason.contains("Nothing was done"), "{reason}");
    assert!(reason.contains("once more"), "{reason}");
    rig.settle().await;
    assert!(rig.copy_of(run).is_none(), "no session was started");
    assert_eq!(committed.untouched(), untouched);

    // The record is finished now: every other entry is still refused.
    let resumed = refusal_of(process.runtime.resume_chat(run, run_config()));
    assert!(
        resumed
            .as_deref()
            .is_some_and(|reason| reason.contains("was started")),
        "a plain resume: {resumed:?}"
    );
    let compacted = process
        .runtime
        .compact_saved_chat(run, runtime::RunConfig::default())
        .await;
    assert!(
        compacted.is_err(),
        "a recompaction is refused: {compacted:?}"
    );
    assert_eq!(committed.untouched(), untouched);

    press(&process, run).expect("the second Continue redoes the continuation");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let requests = rig.mock.requests();
    assert_eq!(
        requests.len(),
        committed.requests + 1,
        "B is the only request"
    );
    let b = &requests[committed.requests];
    assert_eq!(b.message_count, 1, "{:?}", b.body["messages"]);
    let wire = serde_json::to_string(&b.body["messages"]).unwrap();
    assert!(
        !wire.contains("tool_use") && !wire.contains("tool_result"),
        "{wire}"
    );
    assert_eq!(tools_of(&requests[committed.requests - 1]), tools_of(b));
    let text = host_first_input_texts(b).join("\n");
    for once in ["an answered input", "carry on", "結果不明"] {
        assert_eq!(occurrences(&text, once), 1, "{once}: {text}");
    }
    for call in &committed.calls {
        assert_eq!(
            occurrences(&text, &format!("呼出し=\"{call}\"")),
            1,
            "{call}: {text}"
        );
    }
    assert_eq!(occurrences(&text, "again"), 0, "{text}");

    let after = stored_checkpoint_list(rig, run);
    assert_eq!(after.len(), committed.checkpoints + 2);
    assert_eq!(
        after[committed.checkpoints], aborted,
        "the interrupted boundary's checkpoint is kept as it was"
    );
    assert_ne!(after[committed.checkpoints + 1]["id"], aborted["id"]);
    let copy = rig.copy_of(run).unwrap();
    let binding = binding_of(&copy);
    assert_eq!(binding["transition"]["method"], "host_summary");
    assert_eq!(
        binding["transition"]["reasons"],
        json!(["finished", "compaction"])
    );
    assert_eq!(
        binding["transition"]["finding"],
        json!("last_request_unknown")
    );
    assert!(!copy.join("intent.json").exists());

    turn(&process, &mut events, run, "the next normal turn").await;
    let requests = rig.mock.requests();
    let (b, next) = (
        &requests[committed.requests],
        &requests[committed.requests + 1],
    );
    assert_eq!(host_continuity_broken(b, next), None);
    assert!(
        reuses_previous_input(b, next),
        "reused {} of {} bytes",
        next.cached_bytes,
        b.prompt_bytes
    );
}

// Given: the same interruption, with a boundary record that names another checkpoint than the
//        one the host committed
// When: its user presses Continue twice after a restart
// Then: the redo is refused by the proof and nothing changes
#[tokio::test(flavor = "multi_thread")]
async fn a_committed_checkpoint_under_another_id_is_refused() {
    let committed = Committed::make().await;
    let [dir] = committed.rig.run_dirs().try_into().expect("one run dir");
    let mut forged = committed.mark();
    forged["key"]["checkpoint"] = json!("ckpt-other");
    std::fs::write(
        dir.join("intent.json"),
        serde_json::to_vec_pretty(&forged).unwrap(),
    )
    .unwrap();

    committed.assert_redo_refused_by_the_proof().await;
}

// Given: the same interruption, with the saved text of an earlier input that the committed
//        checkpoint hides changed
// When: its user presses Continue twice after a restart
// Then: the redo is refused by the proof of the history before the checkpoint, and nothing
//       changes
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_hidden_input_under_a_committed_checkpoint_is_refused() {
    let committed = Committed::make().await;
    let (rig, run) = (&committed.rig, committed.run);
    rewrite_stored_message(rig, run, "an answered input", "an ANSWERED input");
    let messages = serde_json::to_string(&stored_messages(rig, run)).unwrap();
    assert_eq!(occurrences(&messages, "an ANSWERED input"), 1, "{messages}");
    assert_eq!(occurrences(&messages, "an answered input"), 0, "{messages}");

    committed.assert_redo_refused_by_the_proof().await;
}
