//! T10 (one call per environment) and T11 (a result is not a proof of the stop).

use std::fs;

use remote_exec::protocol::{BlockedReason, Outcome, State, StateKind, UnknownReason};
use serde_json::{Value, json};

use crate::support::{Client, Env, Fifo, RUN, Release, id};

async fn blocked(client: &mut Client) -> (String, StateKind) {
    let call = client.call("shell", json!({"command": "touch ran"})).await;
    let outcome = client.outcome(&call).await;
    let Outcome::Blocked {
        holder: Some(holder),
        holder_state: Some(state),
        reason: BlockedReason::Held,
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    (holder, state.state)
}

#[tokio::test]
async fn t10_one_call_runs_in_an_environment_across_executors() {
    let env = Env::new().await;
    let log = env.root().join("intervals");
    let tool = |started: &Fifo, release: &Release, label: &str| {
        json!({
            "started": started.path(), "release": release.path(),
            "log": log, "label": label,
        })
    };
    let mut a = env.client().await;
    let (started, release) = (Fifo::new(), Release::new());
    let held = a.call("test_wait", tool(&started, &release, "a")).await;
    started.read().await;

    let mut b = env.client().await;
    assert_eq!(blocked(&mut b).await, (held.clone(), StateKind::Running));
    assert_eq!(b.query(&held).await, State::Running);
    let listed = b.list(RUN, vec![format!("call-{held}")]).await;
    assert_eq!(listed.entries.len(), 1);
    assert_eq!(listed.gate.holder.as_deref(), Some(held.as_str()));
    // Another executor's call cannot be stopped.
    assert!(!b.cancel(&held).await);
    assert_eq!(a.query(&held).await, State::Running);
    drop(b);
    let mut c = env.client().await;
    assert_eq!(blocked(&mut c).await, (held.clone(), StateKind::Running));
    assert!(!env.checkout().join("ran").exists());

    release.release();
    assert!(matches!(
        a.outcome(&held).await,
        Outcome::Completed { stopped: true, .. }
    ));
    let (started, release) = (Fifo::new(), Release::new());
    release.release();
    let next = c.call("test_wait", tool(&started, &release, "c")).await;
    started.read().await;
    assert!(matches!(
        c.outcome(&next).await,
        Outcome::Completed { stopped: true, .. }
    ));
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "start a\nend a\nstart c\nend c\n"
    );
}

fn temporaries(env: &Env) -> Vec<std::path::PathBuf> {
    fs::read_dir(env.ledger_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            name.starts_with(".tmp-")
        })
        .collect()
}

/// Another executor cleans temporary files up as it initialises; one that is being published
/// is not left over.
#[tokio::test]
async fn t10_initialising_during_a_result_publication_leaves_its_temporary_file_alone() {
    let env = Env::new().await;
    let mut a = env.client().await;
    let (reached, release) = (Fifo::new(), Release::new());
    env.faults(&json!({"publish": [{
        "record": "result", "point": "before_rename",
        "hold": {"reached": reached.path(), "release": release.path()},
    }]}));
    let call = a.call("shell", json!({"command": "echo ran"})).await;
    reached.read().await;
    let written = temporaries(&env);
    assert_eq!(written.len(), 1, "{written:?}");

    // The welcome follows the whole initialisation.
    let _b = env.client().await;
    assert_eq!(temporaries(&env), written);
    release.release();
    let Outcome::Completed {
        result,
        stopped: true,
    } = a.outcome(&call).await
    else {
        panic!("not completed");
    };
    assert_eq!(a.query(&call).await, State::Finished { result });
}

/// Runs one call under `faults` whose tool returns, and expects an unproven completion.
async fn unproven(env: &Env, client: &mut Client, faults: Value) -> String {
    env.faults(&faults);
    let call = client.call("shell", json!({"command": "echo ran"})).await;
    let outcome = client.outcome(&call).await;
    let Outcome::Completed {
        result,
        stopped: false,
    } = outcome
    else {
        panic!("{faults}: {outcome:?}");
    };
    assert!(result.content.contains("ran"));
    call
}

#[tokio::test]
async fn t11_any_failing_stop_step_leaves_the_call_unsettled_and_every_step_runs() {
    for step in ["drain", "reap"] {
        let env = Env::new().await;
        let mut client = env.client().await;
        // The notify deadline is out of reach: only the failed proof can send the frame.
        let mut faults = json!({"notify_ms": 1_000_000_000_u64, "proof_ms": 2_000_000_000_u64});
        faults[step] = true.into();
        let call = unproven(&env, &mut client, faults).await;
        assert_eq!(env.trace(), ["drain", "reap", "join"], "{step}");
        assert!(matches!(
            client.query(&call).await,
            State::ResultUnsettled { .. }
        ));
        assert_eq!(blocked(&mut client).await.0, call);
    }
}

#[tokio::test]
async fn t11_one_failed_join_is_retried() {
    let env = Env::new().await;
    let mut client = env.client().await;
    env.faults(&json!({"join_failures": 1}));
    client.ok("shell", json!({"command": "echo ran"})).await;
    assert_eq!(env.trace(), ["drain", "reap", "join", "join"]);
}

#[tokio::test]
async fn t11_a_join_that_keeps_failing_ends_the_executor_without_a_stop() {
    let env = Env::new().await;
    let mut client = env.client().await;
    let faults = json!({"join_failures": u32::MAX, "notify_ms": 50, "proof_ms": 1500});
    let call = unproven(&env, &mut client, faults).await;
    assert_ne!(client.ended().await, cloud::ExecOutcome::Exited(0));
    assert!(!env.ledger_dir().join(format!("{call}.stop")).exists());
    env.faults(&json!({}));
    let mut next = env.client().await;
    assert_eq!(blocked(&mut next).await.0, call);
}

#[tokio::test]
async fn t11_a_result_that_could_not_be_recorded_is_still_answered() {
    let env = Env::new().await;
    let mut client = env.client().await;
    env.faults(&json!({"publish": [{"record": "result", "point": "before_rename"}]}));
    let result = client.ok("shell", json!({"command": "echo ran"})).await;
    assert!(result.content.contains("ran"));
    let listed = client.list(RUN, Vec::new()).await;
    assert!(listed.entries.is_empty());
    let call = listed.gate.holder.unwrap();
    assert_eq!(client.query(&call).await, State::FinishedUnreadable);
}

#[tokio::test]
async fn t11_the_gate_is_released_only_once_a_reader_can_sync_the_stop() {
    let env = Env::new().await;
    let mut client = env.client().await;
    let faults = json!({
        "publish": [{"record": "stop", "point": "sync_dir"}],
        "reader_sync": true,
    });
    let call = unproven(&env, &mut client, faults).await;
    assert_eq!(
        client.query(&call).await,
        State::Unknown {
            reason: UnknownReason::Unsynced
        }
    );
    assert_eq!(blocked(&mut client).await.0, call);
    let other = id();
    assert_eq!(client.query(&other).await, State::NoRecord);
    env.faults(&json!({}));
    assert!(matches!(client.query(&call).await, State::Finished { .. }));
    client.ok("shell", json!({"command": "echo next"})).await;
}
