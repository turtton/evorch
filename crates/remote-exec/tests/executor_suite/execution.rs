//! T8 (cancel, deadlines and the control runtime) and T9 (panics).

use std::fs;

use remote_exec::protocol::{
    BlockedReason, CancelCause, CoreFrame, ExecFrame, FatalReason, Outcome, State,
};
use serde_json::{Value, json};

use crate::support::{Client, Env, Fifo, RUN, Release, gone, id};

fn cancelled(cause: CancelCause) -> Outcome {
    Outcome::Cancelled {
        stopped: true,
        cause,
    }
}

async fn next_is_accepted(client: &mut Client) {
    client.ok("shell", json!({"command": "echo next"})).await;
}

async fn blocked_by(client: &mut Client, holder: &str) {
    let call = client.call("shell", json!({"command": "echo ran"})).await;
    let outcome = client.outcome(&call).await;
    let Outcome::Blocked {
        holder: Some(held),
        reason: BlockedReason::Held,
        ..
    } = &outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(held, holder);
}

/// Starts a tool that waits for `release`, and returns once it runs.
async fn waiting(client: &mut Client, release: &Release) -> String {
    let started = Fifo::new();
    let call = client
        .call(
            "test_wait",
            json!({"started": started.path(), "release": release.path()}),
        )
        .await;
    started.read().await;
    call
}

#[tokio::test]
async fn t08a_cancelling_git_diff_reaps_what_it_started() {
    let env = Env::new().await;
    let pid = Fifo::new();
    let external = env.root().join("external-diff");
    fs::write(
        &external,
        format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep infinity\n",
            pid.path()
        ),
    )
    .unwrap();
    std::os::unix::fs::PermissionsExt::set_mode(
        &mut external.metadata().unwrap().permissions(),
        0o755,
    );
    let mut permissions = external.metadata().unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    fs::set_permissions(&external, permissions).unwrap();
    let mut client = env.client().await;
    let setup = format!(
        "git init -q && echo a > file && git add file && echo b > file && git config diff.external '{}'",
        external.display()
    );
    client.ok("shell", json!({ "command": setup })).await;

    let call = client.call("git_diff", json!({})).await;
    let pid = pid.read().await;
    assert!(client.cancel(&call).await);
    assert_eq!(
        client.outcome(&call).await,
        cancelled(CancelCause::Requested)
    );
    assert_eq!(client.query(&call).await, State::Interrupted);
    assert!(gone(&pid));
}

#[tokio::test]
async fn t08b_a_blocking_task_delays_the_proof_not_the_answer() {
    let env = Env::new().await;
    let mut client = env.client().await;
    env.faults(&json!({"notify_ms": 100}));
    let (started, release) = (Fifo::new(), Release::new());
    let call = client
        .call(
            "test_blocking",
            json!({"started": started.path(), "release": release.path()}),
        )
        .await;
    started.read().await;
    assert!(client.cancel(&call).await);
    assert_eq!(
        client.outcome(&call).await,
        Outcome::Cancelled {
            stopped: false,
            cause: CancelCause::Requested
        }
    );
    assert_eq!(client.query(&call).await, State::Running);
    release.release();
    // No frame says when the proof follows; the ledger does.
    while client.query(&call).await == State::Running {}
    assert_eq!(client.query(&call).await, State::Interrupted);
}

#[tokio::test]
async fn t08c_cancelling_a_foreground_shell_waits_for_its_process() {
    for interactive in [false, true] {
        let env = Env::new().await;
        let mut client = env.client().await;
        let pid = Fifo::new();
        let command = format!("echo $$ > '{}'; exec sleep infinity", pid.path());
        let call = client
            .call(
                "shell",
                json!({"command": command, "interactive": interactive}),
            )
            .await;
        let pid = pid.read().await;
        assert!(client.cancel(&call).await);
        assert_eq!(
            client.outcome(&call).await,
            cancelled(CancelCause::Requested)
        );
        assert_eq!(client.query(&call).await, State::Interrupted);
        assert!(gone(&pid), "interactive={interactive}");
    }
}

#[tokio::test]
async fn t08d_a_held_output_cursor_delays_only_the_call() {
    let env = Env::new().await;
    let mut client = env.client().await;
    // Held until the output store gives up on it, so the result shows that it waited.
    let cursor = env.lock_output_cursor();
    let call = client.call("shell", json!({"command": "seq 1 5000"})).await;
    let other = id();
    assert_eq!(client.query(&other).await, State::NoRecord);
    assert_eq!(client.list(RUN, Vec::new()).await.entries.len(), 0);
    assert!(!client.cancel(&other).await);
    assert!(!client.answered(&call), "the control runtime waited");
    let Outcome::Completed { result, stopped } = client.outcome(&call).await else {
        panic!("not completed");
    };
    assert!(stopped);
    assert!(
        result.content.contains("temporary output cursor is busy"),
        "{}",
        result.content
    );
    drop(cursor);
}

#[tokio::test]
async fn t08e_a_killed_executor_leaves_an_unconfirmed_stop_that_holds_the_gate() {
    let env = Env::new().await;
    let mut client = env.client().await;
    let release = Release::new();
    let call = waiting(&mut client, &release).await;
    let (stdin, _frames, mut control) = client.conn.into_parts();
    control.kill().unwrap();
    control.wait().await.unwrap();
    drop(stdin);
    let mut next = env.client().await;
    assert_eq!(next.query(&call).await, State::StopUnconfirmed);
    blocked_by(&mut next, &call).await;
}

#[tokio::test]
async fn t08f_sleeping_and_waking_the_environment_releases_nothing() {
    let env = Env::new().await;
    let mut client = env.client().await;
    let release = Release::new();
    let call = waiting(&mut client, &release).await;
    cloud::CloudProvider::sleep(&env.provider, &env.id)
        .await
        .unwrap();
    cloud::CloudProvider::wake(&env.provider, &env.id)
        .await
        .unwrap();
    let mut next = env.client().await;
    assert_eq!(next.query(&call).await, State::StopUnconfirmed);
    blocked_by(&mut next, &call).await;
}

#[tokio::test]
async fn t08g_a_second_call_on_the_connection_is_busy() {
    let env = Env::new().await;
    let mut client = env.client().await;
    let release = Release::new();
    let first = waiting(&mut client, &release).await;
    let second = client.call("shell", json!({"command": "touch ran"})).await;
    assert_eq!(client.outcome(&second).await, Outcome::Busy);
    release.release();
    client.outcome(&first).await;
    assert!(!env.checkout().join("ran").exists());
}

#[tokio::test]
async fn t08h_the_execution_limit_cancels_a_shell_without_a_timeout() {
    let env = Env::new().await;
    let mut client = env.client().await;
    env.faults(&json!({"exec_limit_ms": 200}));
    let call = client
        .call("shell", json!({"command": "exec sleep infinity"}))
        .await;
    assert_eq!(
        client.outcome(&call).await,
        cancelled(CancelCause::ExecLimit)
    );
    assert_eq!(client.query(&call).await, State::Interrupted);
    env.faults(&json!({}));
    next_is_accepted(&mut client).await;
}

/// A call that cannot be proven stopped ends the executor at the final deadline.
async fn aborts_unproven(tool: &str) {
    let env = Env::new().await;
    let mut client = env.client().await;
    env.faults(&json!({"notify_ms": 50, "proof_ms": 500}));
    let started = Fifo::new();
    let call = client.call(tool, json!({"started": started.path()})).await;
    started.read().await;
    assert!(client.cancel(&call).await);
    assert_eq!(
        client.outcome(&call).await,
        Outcome::Cancelled {
            stopped: false,
            cause: CancelCause::Requested
        }
    );
    assert_ne!(client.ended().await, cloud::ExecOutcome::Exited(0));
    assert!(!env.ledger_dir().join(format!("{call}.stop")).exists());
    env.faults(&json!({}));
    let mut next = env.client().await;
    assert_eq!(next.query(&call).await, State::StopUnconfirmed);
    blocked_by(&mut next, &call).await;
}

#[tokio::test]
async fn t08i_a_tool_that_never_yields_is_aborted_at_the_proof_deadline() {
    aborts_unproven("test_block").await;
}

#[tokio::test]
async fn t08j_a_blocking_task_that_never_ends_is_aborted_at_the_proof_deadline() {
    aborts_unproven("test_blocking").await;
}

#[tokio::test]
async fn t08k_the_deadlines_run_on_after_the_connection_is_lost() {
    let env = Env::new().await;
    let mut client = env.client().await;
    env.faults(&json!({"exec_limit_ms": 500}));
    let release = Release::new();
    let call = waiting(&mut client, &release).await;
    let (stdin, frames, mut control) = client.conn.into_parts();
    drop((stdin, frames));
    assert_eq!(control.wait().await.unwrap(), cloud::ExecOutcome::Exited(0));
    env.faults(&json!({}));
    let mut next = env.client().await;
    assert_eq!(next.query(&call).await, State::Interrupted);
}

#[tokio::test]
async fn t08l_a_cancelled_task_does_not_resume() {
    let env = Env::new().await;
    let mut client = env.client().await;
    let (started, release) = (Fifo::new(), Release::new());
    let marker = env.root().join("resumed");
    let call = client
        .call(
            "test_wait",
            json!({
                "started": started.path(),
                "release": release.path(),
                "then_write": marker,
            }),
        )
        .await;
    started.read().await;
    assert!(client.cancel(&call).await);
    assert_eq!(
        client.outcome(&call).await,
        cancelled(CancelCause::Requested)
    );
    release.release();
    next_is_accepted(&mut client).await;
    assert!(!marker.exists());
}

#[tokio::test]
async fn t08m_a_cancel_racing_the_return_gives_one_outcome_for_frame_and_ledger() {
    let env = Env::new().await;
    fs::write(env.checkout().join("file"), "content\n").unwrap();
    let mut client = env.client().await;
    for _ in 0..40 {
        let call = client.call("read", json!({"path": "file"})).await;
        client.cancel(&call).await;
        let outcome = client.outcome(&call).await;
        let state = client.query(&call).await;
        match (&outcome, &state) {
            (
                Outcome::Completed {
                    result,
                    stopped: true,
                },
                State::Finished { result: recorded },
            ) => assert_eq!(result, recorded),
            (Outcome::Cancelled { stopped: true, .. }, State::Interrupted) => {}
            _ => panic!("{outcome:?} but {state:?}"),
        }
    }
}

#[tokio::test]
async fn t08n_a_blocked_admission_does_not_stop_the_control_runtime() {
    let env = Env::new().await;
    let mut client = env.client().await;
    let accept = env.lock_ledger("lock", false);
    let call = client.call("shell", json!({"command": "touch ran"})).await;
    let other = id();
    assert_eq!(client.query(&other).await, State::NoRecord);
    client.list(RUN, Vec::new()).await;
    assert!(client.cancel(&call).await);
    drop(accept);
    assert_eq!(
        client.outcome(&call).await,
        cancelled(CancelCause::Requested)
    );
    assert!(!env.checkout().join("ran").exists());
}

#[tokio::test]
async fn t08p_a_cancel_answered_before_a_refused_admission_is_answered_once() {
    let env = Env::new().await;
    let mut client = env.client().await;
    env.faults(&json!({"notify_ms": 100}));
    let accept = env.lock_ledger("lock", false);
    let call = id();
    // The admission, once it gets the lock, refuses the call as a duplicate.
    fs::write(env.ledger_dir().join(format!("{call}.start")), "").unwrap();
    client
        .call_as(&call, "shell", json!({"command": "echo ran"}), None)
        .await;
    assert!(client.cancel(&call).await);
    assert_eq!(
        client.outcome(&call).await,
        Outcome::Cancelled {
            stopped: false,
            cause: CancelCause::Requested
        }
    );
    drop(accept);
    let rest = client.drain().await;
    assert!(rest.is_empty(), "{rest:?}");
}

#[tokio::test]
async fn t08q_a_return_after_the_answer_records_the_cause_that_was_answered() {
    let env = Env::new().await;
    let mut client = env.client().await;
    env.faults(&json!({"exec_limit_ms": 100, "notify_ms": 100}));
    let release = Release::new();
    let call = client
        .call("test_block", json!({"release": release.path()}))
        .await;
    assert_eq!(
        client.outcome(&call).await,
        Outcome::Cancelled {
            stopped: false,
            cause: CancelCause::ExecLimit
        }
    );
    release.release();
    // The executor exits only after the call is proven stopped.
    client.drain().await;
    let stop = fs::read_to_string(env.ledger_dir().join(format!("{call}.stop"))).unwrap();
    let stop: Value = serde_json::from_str(&stop).unwrap();
    assert_eq!(stop["outcome"], "cancelled", "{stop}");
    assert_eq!(stop["cause"], "exec_limit", "{stop}");
}

/// A peer that stops reading stops only the frames.
#[tokio::test]
async fn t08o_a_full_stdout_does_not_stop_the_deadlines() {
    let env = Env::new().await;
    let mut client = env.client().await;
    let large = "x".repeat(60 * 1024);
    let setup = json!({"path": "large", "content": large});
    client.ok("write", setup).await;
    let (first, _) = client
        .run("shell", json!({"command": "head -c 16000 large"}))
        .await;
    // Far more than a pipe holds, and nothing reads it.
    for req in 1000..1040 {
        client
            .send(CoreFrame::Query {
                req,
                id: first.clone(),
            })
            .await;
    }
    env.faults(&json!({"exec_limit_ms": 200}));
    let (dropped, release) = (Fifo::new(), Release::new());
    client
        .call(
            "test_wait",
            json!({"release": release.path(), "dropped": dropped.path()}),
        )
        .await;
    assert_eq!(dropped.read().await, "dropped");
}

#[tokio::test]
async fn t09_a_tool_panic_is_a_finished_error() {
    let env = Env::new().await;
    let mut client = env.client().await;
    let call = client.call("test_panic", json!({})).await;
    let Outcome::Completed {
        result,
        stopped: true,
    } = client.outcome(&call).await
    else {
        panic!("not completed");
    };
    assert!(result.is_error);
    assert!(!result.content.contains("injected"), "{}", result.content);
    assert_eq!(client.query(&call).await, State::Finished { result });
    next_is_accepted(&mut client).await;
}

#[tokio::test]
async fn t09_a_panicking_call_with_a_failing_step_runs_every_step() {
    let failures: [Value; 2] = [json!({"reap": true}), json!({"reap_panic": true})];
    for faults in failures {
        let env = Env::new().await;
        let mut client = env.client().await;
        env.faults(&faults);
        let call = client.call("test_panic", json!({})).await;
        assert!(matches!(
            client.outcome(&call).await,
            Outcome::Completed { stopped: false, .. }
        ));
        assert_eq!(env.trace(), ["drain", "reap", "join"], "{faults}");
        assert!(matches!(
            client.query(&call).await,
            State::ResultUnsettled { .. }
        ));
        blocked_by(&mut client, &call).await;
    }
}

#[tokio::test]
async fn t09_a_panic_outside_a_call_is_fatal_and_logged() {
    let env = Env::new().await;
    let mut client = env.client().await;
    env.faults(&json!({"query_panic": true}));
    client.send(CoreFrame::Query { req: 1, id: id() }).await;
    assert_eq!(
        client.conn.recv().await.unwrap(),
        ExecFrame::Fatal {
            reason: FatalReason::Panic
        }
    );
    client.ended().await;
    let log = fs::read_to_string(env.state_dir().join("log/executor.log")).unwrap();
    assert!(log.contains("injected panic outside a call"), "{log}");
}
