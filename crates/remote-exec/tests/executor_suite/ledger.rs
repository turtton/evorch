//! T7: what the records say, what admission does with them and what survives a failed
//! publication.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use remote_exec::protocol::{
    BlockedReason, GateStatus, MAX_CONTENT, MAX_IMAGES, MAX_LIST_BYTES, MAX_WHOLE_TEXT, Outcome,
    RejectReason, State, StateKind, UnknownReason, encode,
};
use serde_json::{Value, json};

#[cfg(feature = "fault-injection")]
use crate::support::Release;
use crate::support::{Client, Env, Fifo, RUN, id};

fn start(dir: &Path, call: &str) {
    start_as(dir, call, "shell", None);
}

fn start_as(dir: &Path, call: &str, tool: &str, parent: Option<&str>) {
    let record = json!({
        "v": 1, "id": call, "tool": tool, "run_id": RUN,
        "call_id": format!("call-{call}"), "parent_call_id": parent,
        "instance": "other", "started_at": 0
    });
    fs::write(dir.join(format!("{call}.start")), record.to_string()).unwrap();
}

fn result(dir: &Path, call: &str, content: &str) {
    result_of(dir, call, &json!({"content": content, "is_error": false}));
}

fn result_of(dir: &Path, call: &str, result: &Value) {
    let record = json!({"v": 1, "id": call, "at": 0, "result": result});
    fs::write(dir.join(format!("{call}.result")), record.to_string()).unwrap();
}

fn stop(dir: &Path, call: &str, outcome: &str) {
    let record = json!({"v": 1, "id": call, "at": 0, "outcome": outcome});
    fs::write(dir.join(format!("{call}.stop")), record.to_string()).unwrap();
}

fn holding(dir: &Path, call: &str) -> fs::File {
    let file = fs::File::open(dir.join(format!("{call}.start"))).unwrap();
    file.lock().unwrap();
    file
}

/// An environment with a ledger and no executor.
async fn ledger() -> (Env, std::path::PathBuf) {
    let env = Env::new().await;
    env.ledger().open("instance").unwrap();
    let dir = env.ledger_dir();
    (env, dir)
}

#[tokio::test]
async fn t07_every_row_of_the_state_table() {
    let (env, dir) = ledger().await;
    let ledger = env.ledger();
    let unknown = |reason| State::Unknown { reason };

    let call = id();
    assert_eq!(ledger.state(&call), State::NoRecord);
    start(&dir, &call);
    assert_eq!(ledger.state(&call), State::StopUnconfirmed);
    let lock = holding(&dir, &call);
    assert_eq!(ledger.state(&call), State::Running);
    result(&dir, &call, "out");
    assert!(matches!(
        ledger.state(&call),
        State::Stopping { result: Some(_) }
    ));
    drop(lock);
    assert!(matches!(
        ledger.state(&call),
        State::ResultUnsettled { result: Some(_) }
    ));
    stop(&dir, &call, "completed");
    assert!(matches!(ledger.state(&call), State::Finished { .. }));
    fs::remove_file(dir.join(format!("{call}.result"))).unwrap();
    assert_eq!(ledger.state(&call), State::FinishedUnreadable);
    fs::write(dir.join(format!("{call}.result")), "{").unwrap();
    assert_eq!(ledger.state(&call), State::FinishedUnreadable);
    stop(&dir, &call, "cancelled");
    assert_eq!(ledger.state(&call), unknown(UnknownReason::Contradiction));
    fs::remove_file(dir.join(format!("{call}.result"))).unwrap();
    assert_eq!(ledger.state(&call), State::Interrupted);
    stop(&dir, &call, "not_executed");
    assert_eq!(ledger.state(&call), State::NotExecuted);
    fs::write(dir.join(format!("{call}.stop")), "{").unwrap();
    assert_eq!(ledger.state(&call), unknown(UnknownReason::StopUnreadable));

    // Missing records are never "not executed".
    let call = id();
    start(&dir, &call);
    stop(&dir, &call, "completed");
    fs::remove_file(dir.join(format!("{call}.start"))).unwrap();
    assert_eq!(ledger.state(&call), unknown(UnknownReason::Contradiction));
    fs::remove_file(dir.join(format!("{call}.stop"))).unwrap();
    assert_eq!(ledger.state(&call), State::NoRecord);
    result(&dir, &call, "out");
    assert_eq!(ledger.state(&call), unknown(UnknownReason::Contradiction));

    assert_eq!(ledger.state("../gate"), unknown(UnknownReason::InvalidId));
}

#[tokio::test]
async fn t07_a_record_over_its_bound_affects_only_its_own_id() {
    let (env, dir) = ledger().await;
    let ledger = env.ledger();
    let (huge, fine) = (id(), id());
    for call in [&huge, &fine] {
        start(&dir, call);
    }
    result(&dir, &huge, &"x".repeat(40 * 1024 * 1024));
    let oversize = State::Unknown {
        reason: UnknownReason::Oversize,
    };
    assert_eq!(ledger.state(&huge), oversize);
    assert_eq!(ledger.state(&fine), State::StopUnconfirmed);
    let listed = ledger.list(1, RUN, &[format!("call-{huge}"), format!("call-{fine}")]);
    assert_eq!(listed.entries.len(), 2);
    assert_eq!(listed.oversize, 1);
    assert!(!listed.complete);
    stop(&dir, &huge, "completed");
    assert_eq!(ledger.state(&huge), State::FinishedUnreadable);
}

/// The environment can rewrite a record: within its size, and over what a result may hold.
#[tokio::test]
async fn t07_a_recorded_result_over_its_bounds_is_not_passed_on() {
    let (env, dir) = ledger().await;
    let ledger = env.ledger();
    let image = json!({"media_type": "image/png", "data_b64": "aGk="});
    let with = |key: &str, value: Value| {
        let mut result = json!({"content": "", "is_error": false});
        result[key] = value;
        result
    };
    let long_content = "x".repeat(MAX_CONTENT + 1);
    let long_text = "w".repeat(MAX_WHOLE_TEXT + 1);
    let over = [
        ("read", None, with("content", long_content.into())),
        (
            "read",
            None,
            with("images", vec![image.clone(); MAX_IMAGES + 1].into()),
        ),
        ("read", None, with("whole_text", "of no child".into())),
        ("read", Some("parent"), with("whole_text", long_text.into())),
        ("read", None, with("detail", json!({"injected": true}))),
        (
            "shell",
            None,
            with("detail", json!({"shell": {"exit_code": 0, "extra": 1}})),
        ),
    ];
    for (row, (tool, parent, record)) in over.into_iter().enumerate() {
        let call = id();
        start_as(&dir, &call, tool, parent);
        result_of(&dir, &call, &record);
        let unsettled = State::ResultUnsettled { result: None };
        assert_eq!(ledger.state(&call), unsettled, "row {row}");
        let lock = holding(&dir, &call);
        let stopping = State::Stopping { result: None };
        assert_eq!(ledger.state(&call), stopping, "row {row}");
        drop(lock);
        stop(&dir, &call, "completed");
        assert_eq!(ledger.state(&call), State::FinishedUnreadable, "row {row}");
    }

    let call = id();
    start_as(&dir, &call, "shell", Some("parent"));
    let at_the_bounds = json!({
        "content": "x".repeat(MAX_CONTENT), "is_error": false,
        "images": vec![image; MAX_IMAGES],
        "whole_text": "w".repeat(MAX_WHOLE_TEXT),
        "detail": {"shell": {"exit_code": 0, "header": "h"}, "output_artifact": {"path": "/a"}},
    });
    result_of(&dir, &call, &at_the_bounds);
    stop(&dir, &call, "completed");
    let State::Finished { result } = ledger.state(&call) else {
        panic!("not passed on: {:?}", ledger.state(&call).summary());
    };
    assert_eq!(serde_json::to_value(result).unwrap(), at_the_bounds);
}

#[tokio::test]
async fn t07_a_list_filters_counts_and_stays_bounded() {
    let (env, dir) = ledger().await;
    let ledger = env.ledger();
    let calls: Vec<String> = (0..3).map(|_| id()).collect();
    // The data of an image is what may make a result large.
    let large = json!({
        "content": "", "is_error": false,
        "images": [{"media_type": "image/png", "data_b64": "r".repeat(8 * 1024 * 1024)}],
    });
    for call in &calls {
        start(&dir, call);
        result_of(&dir, call, &large);
        stop(&dir, call, "completed");
    }
    let wanted: Vec<String> = calls.iter().take(2).map(|c| format!("call-{c}")).collect();
    let listed = ledger.list(1, RUN, &wanted);
    assert_eq!(listed.entries.len(), 2);
    assert!(listed.complete, "{listed:?}");
    assert!(listed.entries.iter().all(|entry| {
        entry.state.state == StateKind::Finished && entry.state.is_error == Some(false)
    }));
    let frame = encode(&remote_exec::protocol::ExecFrame::Listed(Box::new(listed))).unwrap();
    assert!(frame.len() < MAX_LIST_BYTES, "{}", frame.len());
    assert!(ledger.list(2, "other-run", &wanted).entries.is_empty());

    result(&dir, &id(), "orphan");
    fs::write(dir.join(format!("{}.start", id())), "{").unwrap();
    fs::write(dir.join("not-an-id.start"), "{}").unwrap();
    let listed = ledger.list(3, RUN, &wanted);
    assert_eq!((listed.orphans, listed.unreadable), (1, 2));
    assert!(!listed.complete);

    // Children are listed by their parent, up to the bound.
    for _ in 0..300 {
        let call = id();
        let record = json!({
            "v": 1, "id": call, "tool": "shell", "run_id": RUN, "call_id": "child",
            "parent_call_id": "parent", "instance": "other", "started_at": 0
        });
        fs::write(dir.join(format!("{call}.start")), record.to_string()).unwrap();
    }
    let listed = ledger.list(4, RUN, &["parent".to_owned()]);
    assert_eq!(listed.entries.len(), 256);
    assert!(listed.truncated && !listed.complete);
}

#[tokio::test]
async fn t07_a_duplicate_id_runs_once() {
    let env = Env::new().await;
    let mut client = env.client().await;
    let (call, _) = client
        .run("shell", json!({"command": "echo x >> count"}))
        .await;
    client
        .call_as(&call, "shell", json!({"command": "echo x >> count"}), None)
        .await;
    let Outcome::Duplicate { state } = client.outcome(&call).await else {
        panic!("not a duplicate");
    };
    assert_eq!(state.state, StateKind::Finished);
    assert_eq!(
        fs::read_to_string(env.checkout().join("count")).unwrap(),
        "x\n"
    );
}

async fn blocked_reason(client: &mut Client) -> BlockedReason {
    let call = client.call("shell", json!({"command": "echo ran"})).await;
    let outcome = client.outcome(&call).await;
    let Outcome::Blocked { reason, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(client.query(&call).await, State::NoRecord);
    reason
}

#[tokio::test]
async fn t07_an_unreadable_or_missing_gate_blocks_new_calls_only() {
    let env = Env::new().await;
    let mut client = env.client().await;
    let gate = client.conn.welcome().gate.clone();
    assert_eq!((gate.status, gate.holder), (GateStatus::Ok, None));
    let (finished, _) = client.run("shell", json!({"command": "echo ran"})).await;

    // A gate without the holder key is not a free gate.
    let path = env.ledger_dir().join("gate");
    fs::write(&path, r#"{"v":1,"instance":"x","at":0}"#).unwrap();
    assert_eq!(
        blocked_reason(&mut client).await,
        BlockedReason::GateUnreadable
    );
    assert!(matches!(
        client.query(&finished).await,
        State::Finished { .. }
    ));
    // Nor is an array of the fields in order, which has no keys at all.
    fs::write(&path, r#" [1,null,"x",0]"#).unwrap();
    assert_eq!(
        blocked_reason(&mut client).await,
        BlockedReason::GateUnreadable
    );
    fs::remove_file(&path).unwrap();
    assert_eq!(
        blocked_reason(&mut client).await,
        BlockedReason::GateMissing
    );
    // A new executor does not create a gate beside records.
    let mut next = env.client().await;
    assert_eq!(next.conn.welcome().gate.status, GateStatus::Missing);
    assert_eq!(blocked_reason(&mut next).await, BlockedReason::GateMissing);
    assert!(!path.exists());
}

#[tokio::test]
async fn t07_the_last_accepted_hello_holds_the_fence_even_if_its_welcome_is_lost() {
    let env = Env::new().await;
    let mut first = env.client().await;
    let second = env.connect().await.unwrap();
    drop(second);
    let call = first.call("shell", json!({"command": "echo ran"})).await;
    assert_eq!(first.outcome(&call).await, Outcome::Superseded);
}

#[tokio::test]
async fn t07_concurrent_first_hellos_leave_one_ledger() {
    let env = Env::new().await;
    env.preinstall(crate::support::bundle(), &crate::support::guard().manifest);
    let (a, b, c) = tokio::join!(env.client(), env.client(), env.client());
    let mut clients = [a, b, c];
    let ids: Vec<_> = clients
        .iter()
        .map(|client| client.conn.welcome().ledger.id.clone().unwrap())
        .collect();
    assert!(ids.windows(2).all(|pair| pair[0] == pair[1]), "{ids:?}");
    let mut ran = 0;
    for client in &mut clients {
        let call = client.call("shell", json!({"command": "echo ran"})).await;
        match client.outcome(&call).await {
            Outcome::Completed { .. } => ran += 1,
            other => assert_eq!(other, Outcome::Superseded),
        }
    }
    assert_eq!(ran, 1);
}

#[tokio::test]
async fn t07_initialisation_leaves_a_temporary_file_in_use_alone() {
    let (env, dir) = ledger().await;
    let temporary = dir.join(".tmp-writer");
    // As another executor holds it while it publishes a result.
    let writer = env.lock_ledger("tmp.lock", true);
    fs::write(&temporary, "half").unwrap();
    let _first = env.client().await;
    assert!(temporary.exists());
    drop(writer);
    let _second = env.client().await;
    assert!(!temporary.exists());
}

#[tokio::test]
async fn t07_the_seed_directory_is_left_alone() {
    let env = Env::new().await;
    fs::create_dir_all(env.state_dir().join("seed")).unwrap();
    let fifo = Fifo::new();
    fs::rename(fifo.path(), env.state_dir().join("seed/pipe")).unwrap();
    symlink("/nonexistent", env.state_dir().join("seed/link")).unwrap();
    let mut client = env.client().await;
    client.ok("shell", json!({"command": "echo ran"})).await;
    let mut names: Vec<_> = fs::read_dir(env.state_dir().join("seed"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["link", "pipe"]);
}

#[tokio::test]
async fn t07_a_path_shaped_id_never_touches_the_ledger() {
    let env = Env::new().await;
    let mut client = env.client().await;
    let names = |dir: &Path| {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = names(&env.ledger_dir());
    for bad in [
        "../x",
        "a/b",
        "AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA",
        "00000000-0000-1000-8000-000000000000",
    ] {
        client
            .call_as(bad, "shell", json!({"command": "echo ran"}), None)
            .await;
        assert_eq!(
            client.outcome(bad).await,
            Outcome::Rejected {
                reason: RejectReason::InvalidId
            }
        );
        assert_eq!(
            client.query(bad).await,
            State::Unknown {
                reason: UnknownReason::InvalidId
            }
        );
        assert!(!client.cancel(bad).await);
    }
    assert_eq!(names(&env.ledger_dir()), before);
    assert!(!env.state_dir().join("x.start").exists());
}

#[cfg(feature = "fault-injection")]
fn fault(record: &str, point: &str) -> Value {
    json!({"record": record, "point": point})
}

/// The gate write fails: the call does not run, and it is settled by its own `.stop`.
#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn t07_a_failed_gate_publication_does_not_run_the_call() {
    for point in ["before_rename", "after_rename", "sync_dir"] {
        let env = Env::new().await;
        let mut client = env.client().await;
        env.faults(&json!({"publish": [fault("gate", point)]}));
        let call = client.call("shell", json!({"command": "touch ran"})).await;
        assert_eq!(
            client.outcome(&call).await,
            Outcome::Rejected {
                reason: RejectReason::LedgerIo
            },
            "{point}"
        );
        assert_eq!(client.query(&call).await, State::NotExecuted, "{point}");
        assert!(!env.checkout().join("ran").exists());
        env.faults(&json!({}));
        client.ok("shell", json!({"command": "echo next"})).await;
    }
}

/// Without that `.stop` the gate as it is decides.
#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn t07_a_failed_gate_publication_without_its_stop_follows_the_gate_on_disk() {
    for (point, held) in [("before_rename", false), ("sync_dir", true)] {
        let env = Env::new().await;
        let mut client = env.client().await;
        env.faults(&json!({"publish": [
            fault("gate", point), fault("stop", "before_rename")
        ]}));
        let call = client.call("shell", json!({"command": "echo ran"})).await;
        client.outcome(&call).await;
        assert_eq!(client.query(&call).await, State::StopUnconfirmed);
        env.faults(&json!({}));
        if held {
            assert_eq!(blocked_reason(&mut client).await, BlockedReason::Held);
        } else {
            client.ok("shell", json!({"command": "echo next"})).await;
        }
    }
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn t07_a_stop_that_is_not_durable_does_not_release_the_gate() {
    for point in ["before_rename", "after_rename", "sync_dir"] {
        let env = Env::new().await;
        let mut client = env.client().await;
        env.faults(&json!({"publish": [fault("stop", point)], "reader_sync": true}));
        let call = client.call("shell", json!({"command": "echo ran"})).await;
        assert!(
            matches!(
                client.outcome(&call).await,
                Outcome::Completed { stopped: false, .. }
            ),
            "{point}"
        );
        let state = client.query(&call).await;
        if point == "before_rename" {
            assert!(matches!(state, State::ResultUnsettled { .. }), "{state:?}");
        } else {
            assert_eq!(
                state,
                State::Unknown {
                    reason: UnknownReason::Unsynced
                }
            );
        }
        assert_eq!(blocked_reason(&mut client).await, BlockedReason::Held);
    }
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn t07_an_abort_after_the_start_or_the_gate() {
    for (record, blocks) in [("start", false), ("gate", true)] {
        let env = Env::new().await;
        let mut client = env.client().await;
        env.faults(&json!({"publish": [
            {"record": record, "point": "published", "abort": true}
        ]}));
        let call = id();
        client
            .call_as(&call, "shell", json!({"command": "echo ran"}), None)
            .await;
        client.ended().await;
        env.faults(&json!({}));
        let mut next = env.client().await;
        assert_eq!(next.query(&call).await, State::StopUnconfirmed, "{record}");
        if blocks {
            assert_eq!(blocked_reason(&mut next).await, BlockedReason::Held);
        } else {
            next.ok("shell", json!({"command": "echo next"})).await;
        }
    }
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn t07_a_held_release_waits_for_its_tool() {
    let env = Env::new().await;
    let mut client = env.client().await;
    let (started, release) = (Fifo::new(), Release::new());
    let call = client
        .call(
            "test_wait",
            json!({"started": started.path(), "release": release.path()}),
        )
        .await;
    started.read().await;
    // The call lock is a flock of its own open file: the same process would not share it.
    let record = fs::File::open(env.ledger_dir().join(format!("{call}.start"))).unwrap();
    assert!(matches!(
        record.try_lock_shared(),
        Err(fs::TryLockError::WouldBlock)
    ));
    release.release();
    client.outcome(&call).await;
    record.try_lock_shared().unwrap();
}
