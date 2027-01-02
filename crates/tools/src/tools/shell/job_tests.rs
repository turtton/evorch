use super::*;
use sandbox::DirectSandbox;
use serde_json::{Value, json};

fn shell() -> Shell {
    Shell::new(Arc::new(DirectSandbox::new_unchecked()))
}
fn context(run_id: &str) -> ToolExecutionContext {
    ToolExecutionContext {
        run_id: run_id.into(),
        thread_id: Some("thread".into()),
        call_id: Some("call".into()),
        ..Default::default()
    }
}
async fn invoke(shell: &Shell, owner: &str, value: Value) -> ToolResult {
    shell
        .execute_with_context(&context(owner), value)
        .await
        .expect("shell result")
}
fn job(result: &ToolResult) -> &Value {
    &result.detail.as_ref().unwrap()["shell_job"]
}
fn id(result: &ToolResult) -> String {
    job(result)["job_id"].as_str().unwrap().into()
}
async fn finish(shell: &Shell, owner: &str, id: &str, mut cursor: u64) -> ToolResult {
    // Each wait is watch-driven; no sleeps or status-only busy loop.
    loop {
        let result = invoke(
            shell,
            owner,
            json!({"action":"poll", "job_id":id, "cursor":cursor, "yield_ms":1000}),
        )
        .await;
        cursor = job(&result)["cursor"].as_u64().unwrap();
        if job(&result)["status"] != "running" {
            return result;
        }
    }
}

#[tokio::test]
async fn yielded_pipe_accepts_stdin_and_reports_completion_cursor() {
    let shell = shell();
    let start = invoke(&shell, "owner", json!({"command":"printf 'ready\\n'; IFS= read -r line; printf 'got:%s\\n' \"$line\"", "yield_ms":1000})).await;
    assert_eq!(job(&start)["status"], "running");
    assert!(start.content.contains("ready\n"));
    let cursor = job(&start)["cursor"].as_u64().unwrap();
    let answer = invoke(&shell, "owner", json!({"action":"stdin", "job_id":id(&start), "input":"hello\n", "cursor":cursor, "yield_ms":1000})).await;
    let end = if job(&answer)["status"] == "running" {
        finish(&shell, "owner", &id(&start), cursor).await
    } else {
        answer
    };
    assert_eq!(job(&end)["exit_code"], 0);
    let delta = invoke(
        &shell,
        "owner",
        json!({"action":"poll", "job_id":id(&start), "cursor":cursor}),
    )
    .await;
    assert!(delta.content.contains("got:hello"));
    assert!(!delta.content.contains("ready\n"));
    let empty = invoke(
        &shell,
        "owner",
        json!({"action":"poll", "job_id":id(&start), "cursor":job(&end)["cursor"]}),
    )
    .await;
    assert!(!empty.content.contains("got:hello"));
}

#[tokio::test]
async fn foreign_owner_and_restarted_registry_cannot_use_handle() {
    let shell = shell();
    let start = invoke(
        &shell,
        "owner",
        json!({"command":"read value", "yield_ms":0}),
    )
    .await;
    for other in ["another", ""] {
        assert!(
            shell
                .execute_with_context(
                    &context(other),
                    json!({"action":"stop", "job_id":id(&start)})
                )
                .await
                .is_err()
        );
    }
    let fresh = super::Shell::new(Arc::new(DirectSandbox::new_unchecked()));
    assert!(
        fresh
            .execute_with_context(
                &context("owner"),
                json!({"action":"poll", "job_id":id(&start)})
            )
            .await
            .is_err()
    );
    shell.cancel_shell_jobs("owner");
    assert_eq!(
        job(&finish(&shell, "owner", &id(&start), 0).await)["status"],
        "cancelled"
    );
}

#[tokio::test]
async fn timeout_and_stop_terminate_job_without_replay() {
    for stop in [false, true] {
        let shell = shell();
        let mut args = json!({"command":"read value", "yield_ms":0});
        if !stop {
            args["timeout_ms"] = json!(100);
        }
        let start = invoke(&shell, "owner", args).await;
        let end = if stop {
            invoke(
                &shell,
                "owner",
                json!({"action":"stop", "job_id":id(&start), "yield_ms":60000}),
            )
            .await
        } else {
            finish(&shell, "owner", &id(&start), 0).await
        };
        assert!(end.is_error);
        assert_eq!(
            job(&end)["status"],
            if stop { "cancelled" } else { "timed_out" }
        );
        assert!(!shell.has_running_shell_jobs("owner"));
    }
}

#[tokio::test]
async fn pty_job_accepts_input_and_finishes() {
    let shell = shell();
    let start = invoke(&shell, "owner", json!({"command":"printf 'ready\\n'; IFS= read -r value; printf 'received:%s\\n' \"$value\"", "interactive":true, "yield_ms":1000})).await;
    assert_eq!(job(&start)["status"], "running");
    let response = invoke(
        &shell,
        "owner",
        json!({"action":"stdin", "job_id":id(&start), "input":"hello\n", "yield_ms":0}),
    )
    .await;
    let end = finish(
        &shell,
        "owner",
        &id(&start),
        job(&response)["cursor"].as_u64().unwrap(),
    )
    .await;
    assert_eq!(job(&end)["status"], "completed");
    let all = invoke(
        &shell,
        "owner",
        json!({"action":"poll", "job_id":id(&start), "cursor":0}),
    )
    .await;
    assert!(all.content.contains("received:hello"));
}

#[tokio::test]
async fn output_is_bounded_redacted_and_archived_once() {
    const CHILD_FLAG: &str = "EVORCH_SHELL_JOB_OUTPUT_FIXTURE";
    if std::env::var_os(CHILD_FLAG).is_none() {
        // The host artifact root may be read-only in a sandbox. Isolate the
        // store without changing process-global environment in parallel tests.
        let directory = tempfile::tempdir().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tools::shell::job_tests::output_is_bounded_redacted_and_archived_once",
                "--nocapture",
            ])
            .env(CHILD_FLAG, "1")
            .env("EVORCH_OUTPUT_DIR", directory.path())
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        return;
    }
    let shell = shell();
    let key = format!("sk-{}", "A".repeat(30));
    let first = ["AK", "IA", &"A".repeat(16)].concat();
    let second = ["gh", "o_", &"b".repeat(36)].concat();
    let command = format!(
        "printf '%s\\n' '{key}' '{first}{second}'; head -c 9000000 /dev/zero | tr '\\0' x; printf '\\ntail\\n'"
    );
    let start = invoke(&shell, "owner", json!({"command":command, "yield_ms":0})).await;
    let end = finish(&shell, "owner", &id(&start), 0).await;
    assert_eq!(job(&end)["status"], "completed");
    assert_eq!(job(&end)["exit_code"], 0);
    assert!(!end.content.contains(&key));
    assert!(end.content.len() < 16 * 1024);
    let detail = end.detail.as_ref().unwrap();
    assert_eq!(detail["output_artifact"]["complete"], false);
    let path = detail["output_artifact"]["path"]
        .as_str()
        .expect("missing poll output artifact");
    assert!(std::path::Path::new(path).starts_with(crate::output::output_root().unwrap()));
    let saved = std::fs::read_to_string(path).unwrap();
    assert!(!saved.contains(&key));
    assert!(!saved.contains(&first) && !saved.contains(&second));
    assert!(saved.contains("[REDACTED:github-token]"));
    assert!(saved.contains("[REDACTED:"));
    assert_eq!(detail["output_artifact"]["saved_bytes"], saved.len());
    assert!(saved.len() <= crate::output::CAPTURE_BYTES);
    let again = invoke(
        &shell,
        "owner",
        json!({"action":"poll", "job_id":id(&start)}),
    )
    .await;
    assert_eq!(
        again.detail.as_ref().unwrap()["output_artifact"]["path"],
        path
    );

    let synchronous = invoke(
        &shell,
        "owner",
        json!({"command": format!(
            "printf '%s\\n' '{first}{second}'; head -c 20000 /dev/zero | tr '\\0' x"
        )}),
    )
    .await;
    assert!(!synchronous.is_error);
    let artifact = &synchronous.detail.as_ref().unwrap()["output_artifact"];
    let saved = std::fs::read_to_string(artifact["path"].as_str().unwrap()).unwrap();
    assert!(!saved.contains(&first) && !saved.contains(&second));
    assert!(saved.contains("[REDACTED:github-token]"));
    assert_eq!(artifact["saved_bytes"], saved.len());
}

#[test]
fn job_schema_distinguishes_start_and_control() {
    let validator = jsonschema::validator_for(&shell().schema()).unwrap();
    for input in [
        json!({"command":"true", "yield_ms":0}),
        json!({"command":"true", "yield_ms":1800000}),
        json!({"action":"start", "command":"true", "yield_ms":1800000}),
        json!({"action":"poll", "job_id":"x", "cursor":3}),
        json!({"action":"poll", "job_id":"x", "return_on":"output"}),
        json!({"action":"poll", "job_id":"x", "return_on":"completion"}),
        json!({"action":"poll", "job_id":"x", "yield_ms":1800000}),
        json!({"action":"poll", "job_id":"x", "max_wait_ms":100}),
        json!({"action":"poll", "job_id":"x", "max_wait_ms":86400000}),
        json!({"action":"stdin", "job_id":"x", "input":"a"}),
        json!({"action":"stdin", "job_id":"x", "input":"a", "yield_ms":60000}),
        json!({"action":"stop", "job_id":"x", "yield_ms":60000}),
    ] {
        assert!(validator.is_valid(&input), "{input}");
    }
    for input in [
        json!({}),
        json!({"action":"poll"}),
        json!({"command":"true", "return_on":"output"}),
        json!({"action":"stdin", "job_id":"x", "return_on":"output"}),
        json!({"action":"stop", "job_id":"x", "return_on":"completion"}),
        json!({"action":"poll", "job_id":"x", "return_on":"invalid"}),
        json!({"action":"poll", "job_id":"x", "command":"pwd"}),
        json!({"action":"poll", "job_id":"x", "yield_ms":1800001}),
        json!({"action":"poll", "job_id":"x", "max_wait_ms":99}),
        json!({"action":"poll", "job_id":"x", "max_wait_ms":0}),
        json!({"command":"true", "max_wait_ms":1000}),
        json!({"action":"stop", "job_id":"x", "max_wait_ms":1000}),
        json!({"command":"true", "yield_ms":1800001}),
        json!({"action":"start", "command":"true", "yield_ms":1800001}),
        json!({"action":"stdin", "job_id":"x", "input":"a", "yield_ms":60001}),
        json!({"action":"stop", "job_id":"x", "yield_ms":60001}),
        json!({"command":"true", "input":"a"}),
    ] {
        assert!(!validator.is_valid(&input), "{input}");
    }
}

#[tokio::test]
async fn yield_limits_are_enforced_without_schema_validation() {
    let shell = shell();
    for (input, limit) in [
        (json!({"command":"true", "yield_ms":1800001}), "1800000"),
        (
            json!({"action":"start", "command":"true", "yield_ms":1800001}),
            "1800000",
        ),
        (
            json!({"action":"stdin", "job_id":"unused", "input":"a", "yield_ms":60001}),
            "60000",
        ),
        (
            json!({"action":"stop", "job_id":"unused", "yield_ms":60001}),
            "60000",
        ),
    ] {
        let error = shell
            .execute_with_context(&context("owner"), input)
            .await
            .expect_err("yield limit is checked before a job is started or looked up");
        assert!(
            matches!(error, ToolError::InvalidArgs { ref detail } if detail.contains("yield_ms") && detail.contains(limit))
        );
    }
}

#[tokio::test]
async fn thirty_minute_poll_returns_early_when_job_finishes() {
    let shell = shell();
    let start = invoke(
        &shell,
        "owner",
        json!({"command":"read value", "yield_ms":0}),
    )
    .await;
    let poll = invoke(
        &shell,
        "owner",
        json!({"action":"poll", "job_id":id(&start), "yield_ms":1800000}),
    );
    tokio::pin!(poll);
    // Ensure a long poll remains pending until the blocked command is released.
    std::future::poll_fn(|cx| {
        assert!(std::future::Future::poll(poll.as_mut(), cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    invoke(
        &shell,
        "owner",
        json!({"action":"stdin", "job_id":id(&start), "input":"done\n"}),
    )
    .await;
    let end = poll.await;
    assert_eq!(job(&end)["status"], "completed");
    assert_eq!(job(&end)["exit_code"], 0);
}

#[tokio::test]
async fn drop_and_drain_reap_pipe_and_pty_before_reporting_completion() {
    for interactive in [false, true] {
        for drain in [false, true] {
            let shell = shell();
            let bus = Arc::new(event_bus::EventBus::new(256));
            let mut events = bus.subscribe();
            shell.set_event_bus(Arc::clone(&bus));
            let start = invoke(&shell, "owner", json!({"command":"printf 'pid:%s\\n' \"$$\"; read value", "interactive":interactive, "yield_ms":1000})).await;
            let pid: i32 = start
                .content
                .lines()
                .find_map(|line| line.strip_prefix("pid:"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let job_id = id(&start);
            if drain {
                shell.drain_shell_jobs("owner").await.unwrap();
            }
            drop(shell);
            // The terminal output event follows completion, which follows reaping.
            loop {
                if let event_bus::EventKind::Tool(event_bus::ToolEvent::ShellJobOutput {
                    job_id: event_job,
                    status,
                    ..
                }) = events.recv().await.expect("bus event").kind
                    && event_job == job_id
                    && status != "running"
                {
                    break;
                }
            }
            assert!(
                rustix::process::test_kill_process(rustix::process::Pid::from_raw(pid).unwrap())
                    .is_err()
            );
        }
    }
}

#[tokio::test]
async fn live_private_key_body_is_redacted_across_lines() {
    let shell = shell();
    let start = invoke(&shell, "owner", json!({"command":"printf '%s\\n' '-----BEGIN PRIVATE KEY-----' 'DO_NOT_EXPOSE_THIS_BODY' '-----END PRIVATE KEY-----'; read value", "yield_ms":1000})).await;
    assert!(!start.content.contains("DO_NOT_EXPOSE"));
    shell.drain_shell_jobs("owner").await.unwrap();
    let end = invoke(
        &shell,
        "owner",
        json!({"action":"poll", "job_id":id(&start)}),
    )
    .await;
    assert!(!end.content.contains("DO_NOT_EXPOSE"));
}

#[tokio::test]
async fn escalated_stdin_requires_a_fresh_review() {
    type Execution = (
        Option<std::path::PathBuf>,
        Option<std::path::PathBuf>,
        ShellAccess,
    );
    struct Gate(
        std::sync::atomic::AtomicUsize,
        std::sync::Mutex<Vec<Execution>>,
    );
    #[async_trait::async_trait]
    impl ShellEscalationGate for Gate {
        async fn decide_execution(
            &self,
            ctx: &ToolExecutionContext,
            command: &str,
            justification: &str,
            execution: crate::tools::shell_escalation::ShellExecutionContext<'_>,
        ) -> EscalationDecision {
            self.1.lock().unwrap().push((
                execution.cwd.map(ToOwned::to_owned),
                execution.workspace_root.map(ToOwned::to_owned),
                execution.access,
            ));
            self.decide(ctx, command, justification).await
        }
        async fn decide(
            &self,
            _ctx: &ToolExecutionContext,
            _command: &str,
            _justification: &str,
        ) -> EscalationDecision {
            if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                EscalationDecision::Approve
            } else {
                EscalationDecision::Deny {
                    reason: "input review denied".into(),
                }
            }
        }
    }
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("subdir")).unwrap();
    let shell = shell().with_default_cwd(root.path().to_path_buf());
    let gate = Arc::new(Gate(
        std::sync::atomic::AtomicUsize::new(0),
        Default::default(),
    ));
    shell.set_shell_escalation(gate.clone(), Arc::new(DirectSandbox::new_unchecked()));
    let start = invoke(&shell, "owner", json!({"command":"read value", "cwd":"subdir", "sandbox_access":"unsandboxed", "justification":"test", "yield_ms":0})).await;
    let denied = invoke(
        &shell,
        "owner",
        json!({"action":"stdin", "job_id":id(&start), "input":"arbitrary code\n"}),
    )
    .await;
    assert!(denied.is_error);
    assert!(denied.content.contains("input review denied"));
    assert_eq!(
        denied
            .content
            .matches(crate::tools::shell_escalation::DENIAL_GUIDANCE)
            .count(),
        1
    );
    assert_eq!(gate.0.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(
        *gate.1.lock().unwrap(),
        vec![
            (
                Some(root.path().join("subdir")),
                Some(root.path().to_path_buf()),
                ShellAccess::Host
            );
            2
        ]
    );
    shell.drain_shell_jobs("owner").await.unwrap();
}

#[tokio::test]
async fn drain_does_not_acknowledge_unknown_side_effects() {
    let shell = shell();
    let start = invoke(
        &shell,
        "owner",
        json!({"command":"read value", "yield_ms":0}),
    )
    .await;
    assert!(shell.has_unobserved_shell_jobs("owner"));
    shell.drain_shell_jobs("owner").await.unwrap();
    assert!(!shell.has_running_shell_jobs("owner"));
    assert!(shell.has_unobserved_shell_jobs("owner"));
    let end = invoke(
        &shell,
        "owner",
        json!({"action":"poll", "job_id":id(&start)}),
    )
    .await;
    assert_eq!(job(&end)["status"], "cancelled");
    assert!(!shell.has_unobserved_shell_jobs("owner"));
}

#[tokio::test]
async fn running_job_capacity_is_bounded() {
    let shell = shell();
    for _ in 0..8 {
        let result = invoke(
            &shell,
            "owner",
            json!({"command":"read value", "yield_ms":0}),
        )
        .await;
        assert!(!result.is_error);
    }
    let excess = invoke(
        &shell,
        "owner",
        json!({"command":"echo forbidden", "yield_ms":0}),
    )
    .await;
    assert!(excess.is_error);
    assert!(excess.content.contains("capacity"));
    shell.drain_shell_jobs("owner").await.unwrap();
}

#[tokio::test]
async fn terminal_release_rejects_live_jobs_and_preserves_other_owners() {
    let shell = shell();
    let first = invoke(
        &shell,
        "first",
        json!({"command":"read value", "yield_ms":0}),
    )
    .await;
    invoke(
        &shell,
        "second",
        json!({"command":"read value", "yield_ms":0}),
    )
    .await;
    assert!(shell.release_shell_jobs("first").is_err());
    assert!(shell.has_running_shell_jobs("first"));
    shell.drain_shell_jobs("first").await.unwrap();
    assert!(shell.has_unobserved_shell_jobs("first"));
    shell.release_shell_jobs("first").unwrap();
    assert!(!shell.has_unobserved_shell_jobs("first"));
    assert!(shell.has_running_shell_jobs("second"));
    assert!(
        shell
            .execute_with_context(
                &context("first"),
                json!({"action":"poll", "job_id":id(&first)})
            )
            .await
            .is_err()
    );
    shell.drain_shell_jobs("second").await.unwrap();
    shell.release_shell_jobs("second").unwrap();
}

#[tokio::test]
async fn completion_notices_are_owner_scoped_once_and_do_not_observe_results() {
    let shell = shell();
    let start = invoke(
        &shell,
        "owner",
        json!({"command":"read value", "yield_ms":0}),
    )
    .await;
    assert!(shell.take_shell_job_notifications("owner").is_empty());
    let owner = context("owner");
    let job_id = id(&start);
    for other in [
        context("other"),
        ToolExecutionContext {
            thread_id: Some("other-thread".into()),
            ..context("owner")
        },
    ] {
        assert!(shell.wait_for_job(&other, &job_id).await.is_err());
    }
    let mut waiting = std::pin::pin!(shell.wait_for_job(&owner, &job_id));
    std::future::poll_fn(|cx| {
        // Register the watch while the child is still blocked on stdin.
        assert!(std::future::Future::poll(waiting.as_mut(), cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    shell.cancel_shell_jobs("owner");
    waiting.await.unwrap();
    // Completion before subscription must also return without observing it.
    shell.wait_for_job(&owner, &job_id).await.unwrap();
    assert!(!shell.has_running_shell_jobs("owner"));
    assert!(shell.take_shell_job_notifications("other").is_empty());
    let notices = shell.take_shell_job_notifications("owner");
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains(&id(&start)));
    assert!(notices[0].contains("status: cancelled"));
    assert!(shell.take_shell_job_notifications("owner").is_empty());
    assert!(shell.has_unobserved_shell_jobs("owner"));
    invoke(
        &shell,
        "owner",
        json!({"action":"poll", "job_id":id(&start)}),
    )
    .await;
    assert!(!shell.has_unobserved_shell_jobs("owner"));
}

#[tokio::test]
async fn observed_completion_does_not_generate_a_notice() {
    let shell = shell();
    let start = invoke(&shell, "owner", json!({"command":"true", "yield_ms":1000})).await;
    assert_eq!(job(&start)["status"], "completed");
    assert!(shell.take_shell_job_notifications("owner").is_empty());
}

#[tokio::test]
async fn live_output_events_stream_redacted_output_without_consuming_polls() {
    let shell = shell();
    let bus = Arc::new(event_bus::EventBus::new(256));
    let mut events = bus.subscribe();
    shell.set_event_bus(Arc::clone(&bus));
    let start = invoke(
        &shell,
        "owner",
        json!({"command":"printf 'one\\ntoken sk-test-evorch-9f8e7d6c5b4a3f2e1d\\n'; printf 'err\\n' >&2; exit 3", "yield_ms":0}),
    )
    .await;
    let job_id = id(&start);
    let mut log = String::new();
    let (status, exit_code) = loop {
        let event = events.recv().await.expect("bus event");
        let emitted_at = event.meta.monotonic;
        let event_bus::EventKind::Tool(event_bus::ToolEvent::ShellJobOutput {
            job_uid,
            job_id: event_job,
            call_id,
            run_id,
            offset,
            chunk,
            status,
            exit_code,
            ended_at,
        }) = event.kind
        else {
            continue;
        };
        assert_eq!(event_job, job_id);
        assert_eq!(job_uid.as_deref(), job(&start)["job_uid"].as_str());
        assert!(uuid::Uuid::parse_str(job_uid.as_deref().unwrap()).is_ok());
        assert!(!start.content.contains(job_uid.as_deref().unwrap()));
        assert_eq!(call_id.as_deref(), Some("call"));
        assert_eq!(run_id.as_deref(), Some("owner"));
        assert_eq!(offset, log.len() as u64, "chunks are contiguous");
        log.push_str(&chunk);
        assert_eq!(ended_at.is_some(), status != "running");
        if let Some(ended_at) = ended_at {
            assert!(ended_at <= emitted_at, "the end precedes its event");
        }
        if status != "running" {
            break (status, exit_code);
        }
    };
    assert_eq!((status.as_str(), exit_code), ("failed", Some(3)));
    assert!(log.contains("one\n") && log.contains("err\n"));
    assert!(!log.contains("sk-test-evorch-9f8e7d6c5b4a3f2e1d"));
    // Observers do not move the agent's cursor or acknowledge completion.
    assert!(shell.has_unobserved_shell_jobs("owner"));
    let poll = invoke(&shell, "owner", json!({"action":"poll", "job_id":job_id})).await;
    assert!(poll.content.contains("one\n"));
}

#[test]
fn only_explicit_polls_report_progress() {
    let shell = shell();
    assert!(shell.reports_progress(&json!({"action":"poll", "job_id":"x"})));
    for input in [
        json!({"command":"true"}),
        json!({"action":"start", "command":"true", "yield_ms":0}),
        json!({"action":"stdin", "job_id":"x", "input":"a"}),
        json!({"action":"stop", "job_id":"x"}),
    ] {
        assert!(!shell.reports_progress(&input), "{input}");
    }
}

// Drive the model wait with virtual time while the real child is held behind a
// filesystem barrier. No ten-second wall-clock sleep and no respawn fixture.
#[tokio::test(start_paused = true)]
async fn auto_yield_threshold_keeps_same_pipe_process() {
    auto_yield_process(false).await;
}
#[tokio::test(start_paused = true)]
async fn auto_yield_threshold_keeps_same_pty_process() {
    auto_yield_process(true).await;
}
async fn auto_yield_process(interactive: bool) {
    use std::future::Future;
    use std::task::Poll;
    {
        let shell = shell();
        let directory = tempfile::tempdir().unwrap();
        let ctx = ToolExecutionContext {
            shell_wait_policy: crate::executor::ShellWaitPolicy::AutoYield,
            ..context("auto")
        };
        let command = "printf '%s\n' $$ >> starts; while ! test -e release; do sleep 0.01; done; printf '%s\n' $$; exit 7";
        let mut starting = std::pin::pin!(shell.execute_with_context(
            &ctx,
            json!({"command":command, "cwd":directory.path(), "interactive":interactive})
        ));
        std::future::poll_fn(|cx| {
            assert!(starting.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        for _ in 0..2000 {
            tokio::task::yield_now().await;
            // Opening the redirected file precedes printf's write. Wait for
            // its completed line, not mere file existence (especially PTY).
            if std::fs::read_to_string(directory.path().join("starts"))
                .is_ok_and(|text| text.ends_with('\n') && !text.trim().is_empty())
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let pid = std::fs::read_to_string(directory.path().join("starts")).unwrap();
        tokio::time::advance(Duration::from_millis(9_999)).await;
        std::future::poll_fn(|cx| {
            assert!(starting.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        tokio::time::advance(Duration::from_millis(1)).await;
        let yielded = starting.await.unwrap();
        assert_eq!(job(&yielded)["status"], "running");
        assert!(yielded.content.contains("10000 ms"));
        assert!(yielded.content.contains("not restarted"));
        assert!(yielded.content.contains("Stdin is closed"));
        tokio::time::resume();
        std::fs::write(directory.path().join("release"), "").unwrap();
        let end = invoke(
            &shell,
            "auto",
            json!({"action":"poll","job_id":id(&yielded)}),
        )
        .await;
        assert_eq!(job(&end)["exit_code"], 7);
        assert!(end.content.contains(pid.trim()));
        assert_eq!(
            std::fs::read_to_string(directory.path().join("starts")).unwrap(),
            pid
        );
        shell.drain_shell_jobs("auto").await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn until_terminal_ignores_auto_yield_threshold_and_cleans_unexposed_handle() {
    use std::future::Future;
    use std::task::Poll;
    let shell = shell();
    let directory = tempfile::tempdir().unwrap();
    let ctx = context("verifier");
    let mut running = std::pin::pin!(shell.execute_with_context(&ctx, json!({"command":"echo started > started; while ! test -e release; do sleep 0.01; done; exit 7", "cwd":directory.path()})));
    std::future::poll_fn(|cx| {
        assert!(running.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    for _ in 0..2000 {
        tokio::task::yield_now().await;
        if directory.path().join("started").exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(directory.path().join("started").exists());
    tokio::time::advance(Duration::from_millis(20_000)).await;
    std::future::poll_fn(|cx| {
        assert!(running.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    tokio::time::resume();
    std::fs::write(directory.path().join("release"), "").unwrap();
    let result = running.await.unwrap();
    assert!(result.is_error);
    assert_eq!(result.content, "exit_code: 7\n");
    assert!(!shell.has_unobserved_shell_jobs("verifier"));
    assert!(shell.take_shell_job_notifications("verifier").is_empty());
}

#[derive(Debug)]
struct HostWake(tokio::sync::watch::Sender<bool>);
impl crate::executor::ShellInputControl for HostWake {
    fn begin_wait(&self) -> tokio::sync::watch::Receiver<bool> {
        self.0.subscribe()
    }
}

#[tokio::test(start_paused = true)]
async fn host_input_yields_without_cancelling_and_contextless_jobs_remain_owned() {
    use std::future::Future;
    use std::task::Poll;
    let shell = shell();
    let directory = tempfile::tempdir().unwrap();
    let gate = directory.path().join("gate");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&gate)
            .status()
            .unwrap()
            .success()
    );
    let (wake, _) = tokio::sync::watch::channel(false);
    let ctx = ToolExecutionContext {
        shell_wait_policy: crate::executor::ShellWaitPolicy::AutoYield,
        shell_input: Some(Arc::new(HostWake(wake.clone()))),
        ..Default::default()
    };
    // The command stays blocked opening the FIFO until the job is stopped.
    let command = format!("IFS= read -r _ < '{}'", gate.display());
    let mut starting = std::pin::pin!(shell.execute_with_context(&ctx, json!({"command":command})));
    std::future::poll_fn(|cx| {
        assert!(starting.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    wake.send_replace(true);
    // The wake alone ends the wait: one poll, no timer driven by the paused clock.
    let result = std::future::poll_fn(|cx| match starting.as_mut().poll(cx) {
        Poll::Ready(result) => Poll::Ready(result.unwrap()),
        Poll::Pending => panic!("the wake must end the wait without a timer"),
    })
    .await;
    assert!(
        result
            .content
            .contains("A message arrived, so this wait ended")
    );
    assert_eq!(job(&result)["status"], "running");
    tokio::time::resume();
    let end = shell
        .execute(json!({"action":"stop","job_id":id(&result),"yield_ms":60_000}))
        .await
        .unwrap();
    assert_eq!(job(&end)["status"], "cancelled");
    let other = super::Shell::new(Arc::new(DirectSandbox::new_unchecked()));
    assert!(
        other
            .execute(json!({"action":"poll","job_id":id(&result)}))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn synchronous_capacity_failure_is_immediate_without_spawning_or_leaking_other_handles() {
    let shell = shell();
    for _ in 0..8 {
        invoke(
            &shell,
            "private-owner",
            json!({"command":"read value", "yield_ms":0}),
        )
        .await;
    }
    let directory = tempfile::tempdir().unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        shell.execute(json!({"command":"touch must-not-start", "cwd":directory.path()})),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("8/8"));
    assert!(!result.content.contains("job-"));
    assert!(!directory.path().join("must-not-start").exists());
    shell.drain_shell_jobs("private-owner").await.unwrap();
}

#[tokio::test]
async fn a_command_started_inside_run_js_streams_output_while_the_caller_waits() {
    let shell = shell();
    let bus = Arc::new(event_bus::EventBus::new(256));
    let mut events = bus.subscribe();
    shell.set_event_bus(Arc::clone(&bus));
    let child = ToolExecutionContext {
        run_id: "owner".into(),
        call_id: Some("parent/1".into()),
        parent_call_id: Some("parent".into()),
        shell_wait_policy: crate::executor::ShellWaitPolicy::UntilTerminal,
        ..Default::default()
    };
    // A plain synchronous call exposes no job, so it publishes nothing.
    let plain = ToolExecutionContext {
        parent_call_id: None,
        call_id: Some("plain".into()),
        ..child.clone()
    };
    let result = shell
        .execute_with_context(&plain, json!({"command":"echo quiet"}))
        .await
        .unwrap();
    assert_eq!(result.content, "exit_code: 0\nquiet\n");

    let result = shell
        .execute_with_context(&child, json!({"command":"echo step one; echo step two"}))
        .await
        .unwrap();
    // The model-facing result is still the complete synchronous result.
    assert_eq!(result.content, "exit_code: 0\nstep one\nstep two\n");

    let mut log = String::new();
    loop {
        let event_bus::EventKind::Tool(event_bus::ToolEvent::ShellJobOutput {
            call_id,
            run_id,
            chunk,
            status,
            exit_code,
            ..
        }) = events.recv().await.expect("bus event").kind
        else {
            continue;
        };
        assert_eq!(
            call_id.as_deref(),
            Some("parent/1"),
            "only the child streams"
        );
        assert_eq!(run_id.as_deref(), Some("owner"));
        log.push_str(&chunk);
        if status != "running" {
            assert_eq!(exit_code, Some(0));
            break;
        }
    }
    assert_eq!(log, "step one\nstep two\n");
}

#[tokio::test]
async fn a_cut_off_child_is_observed_once_its_program_result_was_delivered_not_before() {
    let shell = shell();
    let child = |call: &str, parent: &str| ToolExecutionContext {
        run_id: "owner".into(),
        call_id: Some(call.into()),
        parent_call_id: Some(parent.into()),
        shell_wait_policy: crate::executor::ShellWaitPolicy::UntilTerminal,
        ..Default::default()
    };
    // Two programs each started a long command; both were cut off (their futures dropped).
    for (call, parent) in [("parent/1", "parent"), ("other/1", "other")] {
        let ctx = child(call, parent);
        let mut started = Box::pin(shell.execute_with_context(&ctx, json!({"command":"sleep 30"})));
        assert!(futures_util::poll!(started.as_mut()).is_pending());
        drop(started);
    }

    shell
        .drain_child_shell_jobs("owner", "parent")
        .await
        .unwrap();
    // Stopped, but nobody was told what became of it.
    assert!(shell.has_unobserved_shell_jobs("owner"));
    let before = shell.unobserved_shell_job_summaries("owner");
    assert_eq!(before.len(), 2, "{before:?}");
    assert!(
        before.iter().any(|line| line.contains("not pollable")),
        "a command started by a program cannot be polled: {before:?}"
    );

    // A call number the result did not name acknowledges nothing.
    shell.observe_child_shell_jobs("owner", "parent", &[2]);
    assert_eq!(shell.unobserved_shell_job_summaries("owner").len(), 2);
    shell.observe_child_shell_jobs("owner", "parent", &[1]);

    // Only that program's job is acknowledged; the other program's still counts (its own
    // result must say what became of it).
    let after = shell.unobserved_shell_job_summaries("owner");
    assert_eq!(after.len(), 1, "{after:?}");
    shell
        .drain_child_shell_jobs("owner", "other")
        .await
        .unwrap();
    shell.observe_child_shell_jobs("owner", "other", &[1]);
    assert!(!shell.has_unobserved_shell_jobs("owner"));
}

#[cfg(unix)]
#[tokio::test]
async fn typed_wait_is_signal_free_and_leaves_the_terminal_result_unobserved() {
    use std::io::Write;
    let directory = tempfile::tempdir().unwrap();
    let fifo = directory.path().join("release");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let shell = shell();
    let mut changes = shell.subscribe_shell_job_changes().unwrap();
    let before = *changes.borrow_and_update();
    let start = invoke(&shell, "owner", json!({"command":format!("IFS= read -r line < '{}'; printf 'normal:%s' \"$line\"", fifo.display()),"yield_ms":0})).await;
    assert!(*changes.borrow_and_update() > before);
    let snapshot = shell.shell_job_snapshots("owner").pop().unwrap();
    assert_eq!(snapshot.state, crate::ShellJobState::Running);
    assert!(shell.shell_job_snapshots("foreign").is_empty());
    let foreign = Shell::new(Arc::new(DirectSandbox::new_unchecked()));
    assert!(
        foreign
            .wait_shell_job_terminal(&snapshot.identity)
            .await
            .is_err()
    );
    {
        let mut abandoned = Box::pin(shell.wait_shell_job_terminal(&snapshot.identity));
        assert!(futures_util::poll!(abandoned.as_mut()).is_pending());
    }
    assert_eq!(
        shell.shell_job_snapshots("owner")[0].state,
        crate::ShellJobState::Running
    );
    let release = tokio::task::spawn_blocking(move || {
        std::fs::OpenOptions::new()
            .write(true)
            .open(fifo)
            .unwrap()
            .write_all(b"released\n")
            .unwrap();
    });
    let terminal = shell
        .wait_shell_job_terminal(&snapshot.identity)
        .await
        .unwrap();
    release.await.unwrap();
    assert_eq!(terminal.state, crate::ShellJobState::Terminal);
    assert_eq!(terminal.exit_code, Some(0));
    assert!(!terminal.observed);
    assert!(shell.has_unobserved_shell_jobs("owner"));
    let terminal_revision = *changes.borrow_and_update();
    let result = invoke(
        &shell,
        "owner",
        json!({"action":"poll","job_id":id(&start)}),
    )
    .await;
    assert!(result.content.contains("normal:released"));
    assert!(shell.shell_job_snapshots("owner")[0].observed);
    assert!(*changes.borrow_and_update() > terminal_revision);
    shell.release_shell_jobs("owner").unwrap();
    assert!(
        shell
            .wait_shell_job_terminal(&snapshot.identity)
            .await
            .is_err()
    );
}

// Given: a job that prints a short line with an address, then a line of 70 KiB that ends with
//        another address
// When: its live output events are read to the end
// Then: the long line is replaced by the notice and nothing of it is shown, so a text holding the
//       notice is known not to be the whole output
#[tokio::test]
async fn a_line_of_64_kib_or_more_is_replaced_in_the_live_output() {
    let shell = shell();
    let bus = Arc::new(event_bus::EventBus::new(256));
    let mut events = bus.subscribe();
    shell.set_event_bus(Arc::clone(&bus));
    invoke(
        &shell,
        "owner",
        json!({"command":"printf 'https://github.com/o/r/pull/1\\n'; head -c 70000 /dev/zero | tr '\\0' x; printf ' https://github.com/o/r/pull/2\\n'", "yield_ms":0}),
    )
    .await;
    let mut log = String::new();
    loop {
        let event = events.recv().await.expect("bus event");
        let event_bus::EventKind::Tool(event_bus::ToolEvent::ShellJobOutput {
            chunk, status, ..
        }) = event.kind
        else {
            continue;
        };
        log.push_str(&chunk);
        if status != "running" {
            break;
        }
    }
    assert_eq!(
        log,
        format!(
            "https://github.com/o/r/pull/1\n{}\n",
            super::LIVE_OUTPUT_OVERSIZED_LINE_NOTICE
        )
    );
}

#[tokio::test]
async fn a_pinned_environment_cannot_start_an_interactive_job() {
    let registry = jobs::JobRegistry::default();
    let launch = jobs::JobLaunch {
        wrapped: WrappedCommand {
            fds: Default::default(),
            program: "/bin/sh".into(),
            args: vec![],
            cwd: None,
            inherit_env: false,
            env: vec![],
        },
        interactive: true,
        timeout_ms: None,
        yield_ms: Some(1000),
        escalated: None,
        pinned_env: Some(crate::tools::shell_escalation::PinnedEnv::new([])),
        sandbox: Arc::new(DirectSandbox::new_unchecked()),
        cpu: None,
        confined_at_launch: false,
    };
    let error = registry
        .start(&context("owner"), launch)
        .await
        .expect_err("a pinned environment is not applied to a PTY");
    assert!(matches!(error, ToolError::InvalidArgs { .. }), "{error:?}");
}

/// A sandbox that counts what it is asked for and never starts anything.
struct Probe {
    name: &'static str,
    wraps: std::sync::atomic::AtomicUsize,
    network_builds: std::sync::atomic::AtomicUsize,
    network: Option<Arc<Probe>>,
}
impl Probe {
    fn new(name: &'static str, network: Option<Arc<Probe>>) -> Arc<Self> {
        Arc::new(Self {
            name,
            wraps: Default::default(),
            network_builds: Default::default(),
            network,
        })
    }
    fn wraps(&self) -> usize {
        self.wraps.load(std::sync::atomic::Ordering::SeqCst)
    }
}
impl Sandbox for Probe {
    fn wrap(&self, _: CommandSpec) -> Result<WrappedCommand, sandbox::SandboxError> {
        self.wraps.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(sandbox::SandboxError::Unavailable {
            detail: self.name.into(),
        })
    }
    fn with_network_access(&self) -> Result<Arc<dyn Sandbox>, sandbox::SandboxError> {
        self.network_builds
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match &self.network {
            Some(network) => Ok(network.clone()),
            None => Err(sandbox::SandboxError::Unavailable {
                detail: "no network variant".into(),
            }),
        }
    }
}

#[derive(Clone, Copy)]
enum Verdict {
    Approve,
    WithoutSandbox,
    Deny,
}

struct ModeGate {
    yolo: std::sync::atomic::AtomicBool,
    verdict: std::sync::Mutex<Verdict>,
    reviews: std::sync::Mutex<Vec<(ShellAccess, bool)>>,
}
impl ModeGate {
    fn new(yolo: bool, verdict: Verdict) -> Arc<Self> {
        Arc::new(Self {
            yolo: yolo.into(),
            verdict: verdict.into(),
            reviews: Default::default(),
        })
    }
}
#[async_trait::async_trait]
impl ShellEscalationGate for ModeGate {
    fn runs_without_sandbox(&self, _: &ToolExecutionContext) -> bool {
        self.yolo.load(std::sync::atomic::Ordering::SeqCst)
    }
    async fn decide_execution(
        &self,
        ctx: &ToolExecutionContext,
        command: &str,
        justification: &str,
        execution: crate::tools::shell_escalation::ShellExecutionContext<'_>,
    ) -> EscalationDecision {
        self.reviews.lock().unwrap().push((
            execution.access,
            matches!(
                execution.operation,
                crate::tools::shell_escalation::ShellOperation::StdinOrClose
            ),
        ));
        self.decide(ctx, command, justification).await
    }
    async fn decide(&self, _: &ToolExecutionContext, _: &str, _: &str) -> EscalationDecision {
        match *self.verdict.lock().unwrap() {
            Verdict::Approve => EscalationDecision::Approve,
            Verdict::WithoutSandbox => EscalationDecision::ApproveWithoutSandbox,
            Verdict::Deny => EscalationDecision::Deny {
                reason: "input review denied".into(),
            },
        }
    }
}

fn cpu_placement() -> sandbox::ShellCpuPlacement {
    Arc::new(sandbox::ShellCpuBudget::new(
        &"0".repeat(64),
        None,
        Arc::new(|_: &std::path::Path| None),
        sandbox::SpawnLedger::new(),
    ))
    .for_project(None)
}

/// Starts `args` under a CPU quota and returns which probe was asked to wrap it.
async fn wrapping_probe(shell: &Shell, args: Value) -> String {
    match shell
        .execute_with_cpu(&context("owner"), args, Some(cpu_placement()))
        .await
    {
        Err(ToolError::SandboxUnavailable { detail }) => detail,
        other => panic!("expected the probe's refusal: {other:?}"),
    }
}

fn placements(shell: &Shell) -> Vec<bool> {
    shell.placements.lock().unwrap().clone()
}

#[tokio::test]
async fn yolo_starts_run_on_the_host_without_cpu_placement() {
    // Given a run sandbox with no network variant.
    let run = Probe::new("run", None);
    let host = Probe::new("host", None);
    let shell = Shell::new(run.clone());
    shell.set_shell_escalation(ModeGate::new(true, Verdict::WithoutSandbox), host.clone());

    for args in [
        json!({"command":"true"}),
        json!({"command":"true", "sandbox_access":"network", "justification":"test"}),
        json!({"command":"true", "sandbox_access":"unsandboxed", "justification":"test"}),
    ] {
        assert!(wrapping_probe(&shell, args).await.contains("host"));
    }

    assert_eq!(host.wraps(), 3);
    assert_eq!(run.wraps(), 0);
    assert_eq!(
        run.network_builds.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert_eq!(placements(&shell), [false, false, false]);

    // An ordinary approval of network access still builds and uses the network variant.
    let network = Probe::new("network", None);
    let run = Probe::new("run", Some(network.clone()));
    let shell = Shell::new(run.clone());
    shell.set_shell_escalation(ModeGate::new(false, Verdict::Approve), host.clone());
    let wrapped = wrapping_probe(
        &shell,
        json!({"command":"true", "sandbox_access":"network", "justification":"test"}),
    )
    .await;
    assert!(wrapped.contains("network"), "{wrapped}");
    assert_eq!(network.wraps(), 1);
    assert_eq!(placements(&shell), [true]);
}

#[tokio::test]
async fn without_yolo_isolated_uses_the_run_sandbox_with_cpu_placement() {
    let run = Probe::new("run", None);
    let host = Probe::new("host", None);
    let shell = Shell::new(run.clone());
    let gate = ModeGate::new(false, Verdict::Deny);
    shell.set_shell_escalation(gate.clone(), host.clone());

    assert!(
        wrapping_probe(&shell, json!({"command":"true"}))
            .await
            .contains("run")
    );

    assert_eq!((run.wraps(), host.wraps()), (1, 0));
    assert_eq!(placements(&shell), [true]);
    assert!(gate.reviews.lock().unwrap().is_empty());
}

#[tokio::test]
async fn explicit_access_still_needs_a_justification_in_yolo() {
    let run = Probe::new("run", None);
    let host = Probe::new("host", None);
    let shell = Shell::new(run.clone());
    shell.set_shell_escalation(ModeGate::new(true, Verdict::WithoutSandbox), host.clone());

    for access in ["network", "unsandboxed"] {
        let result = invoke(
            &shell,
            "owner",
            json!({"command":"true", "sandbox_access":access, "justification":" "}),
        )
        .await;
        assert!(result.is_error);
        assert!(result.content.contains("justification is required"));
    }

    assert_eq!((run.wraps(), host.wraps()), (0, 0));
}

#[tokio::test]
async fn yolo_started_job_stdin_follows_the_gate_at_that_time() {
    // Given a host job started in yolo, which asked no review.
    let shell = Shell::new(Probe::new("run", None));
    let gate = ModeGate::new(true, Verdict::Deny);
    shell.set_shell_escalation(gate.clone(), Arc::new(DirectSandbox::new_unchecked()));
    let start = invoke(
        &shell,
        "owner",
        json!({"command":"IFS= read -r line; printf 'got:%s\\n' \"$line\"", "yield_ms":0}),
    )
    .await;
    assert_eq!(job(&start)["status"], "running");
    assert!(gate.reviews.lock().unwrap().is_empty());

    // When the mode stops being yolo, the gate of that time judges stdin.
    gate.yolo.store(false, std::sync::atomic::Ordering::SeqCst);
    let input = json!({"action":"stdin", "job_id":id(&start), "input":"hello\n"});
    let denied = invoke(&shell, "owner", input.clone()).await;
    assert!(denied.is_error);
    assert!(denied.content.contains("input review denied"));

    *gate.verdict.lock().unwrap() = Verdict::Approve;
    let accepted = invoke(&shell, "owner", input).await;
    assert!(!accepted.is_error, "{}", accepted.content);
    finish(&shell, "owner", &id(&start), 0).await;
    let whole = invoke(
        &shell,
        "owner",
        json!({"action":"poll", "job_id":id(&start), "cursor":0}),
    )
    .await;
    assert!(whole.content.contains("got:hello"), "{}", whole.content);
    assert_eq!(
        *gate.reviews.lock().unwrap(),
        [(ShellAccess::Host, true), (ShellAccess::Host, true)]
    );
}
