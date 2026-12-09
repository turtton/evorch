use serde_json::{Value, json};

use super::*;

fn start(run: &str, call: &str, input: Value, parent: Option<&str>) -> Event {
    Event::new(ToolEvent::ToolStarted {
        tool_name: SHELL.into(),
        call_id: call.into(),
        input: Some(input),
        run_id: Some(run.into()),
        parent_call_id: parent.map(str::to_owned),
    })
}

fn completed(
    run: &str,
    call: &str,
    tool: &str,
    is_error: bool,
    output: Option<&str>,
    detail: Option<Value>,
) -> Event {
    Event::new(ToolEvent::ToolCompleted {
        tool_name: tool.into(),
        call_id: call.into(),
        is_error,
        output: output.map(str::to_owned),
        detail,
        run_id: Some(run.into()),
        parent_call_id: None,
    })
}

fn job(handle: &str, uid: &str, run: &str, status: &str, exit_code: Option<i32>) -> Value {
    json!({"shell_job": {
        "job_id": handle, "job_uid": uid, "run_id": run,
        "status": status, "exit_code": exit_code,
    }})
}

fn control(run: &str, call: &str, action: &str, handle: &str) -> Event {
    start(run, call, json!({"action": action, "job_id": handle}), None)
}

fn job_result(run: &str, call: &str, detail: Value) -> Event {
    let failed = matches!(
        detail["shell_job"]["status"].as_str(),
        Some("failed" | "timed_out" | "cancelled")
    );
    completed(run, call, SHELL, failed, Some("shell job"), Some(detail))
}

fn wait_result(run: &str, jobs: &Value) -> Event {
    let output = json!({"events": [], "shell_jobs": jobs, "status": "ready"}).to_string();
    completed(run, "wait-1", WAIT, false, Some(&output), None)
}

fn only(evidence: &ShellEvidence) -> &Execution {
    assert_eq!(evidence.executions.len(), 1, "{evidence:?}");
    &evidence.executions[0]
}

fn running_job(run: &str, call: &str, handle: &str, uid: &str, command: &str) -> Vec<Event> {
    vec![
        start(run, call, json!({"command": command}), None),
        job_result(run, call, job(handle, uid, run, "running", None)),
    ]
}

#[test]
fn a_synchronous_start_ends_by_its_structured_detail() {
    // Given: one command that exited 0 and one that exited 127.
    let events = vec![
        start("w", "ok", json!({"command": "./check"}), None),
        completed(
            "w",
            "ok",
            SHELL,
            false,
            Some("exit_code: 0\nfine"),
            Some(json!({"shell": {"exit_code": 0, "timed_out_ms": null, "header": true}})),
        ),
        start("w", "bad", json!({"command": "./missing"}), None),
        completed(
            "w",
            "bad",
            SHELL,
            true,
            Some("exit_code: 127\nnot found"),
            Some(json!({"shell": {"exit_code": 127, "timed_out_ms": null, "header": true}})),
        ),
    ];

    // When: the events are collected.
    let evidence = collect(&events);

    // Then: only the first is a success, and neither was polled.
    let [ok, bad] = &evidence.executions[..] else {
        panic!("{evidence:?}");
    };
    assert!(ok.succeeded() && ok.terminal_via == Some(TerminalVia::Start));
    assert_eq!(bad.status, ExecutionStatus::Failed);
    assert_eq!(bad.exit_code, Some(127));
    assert!(!bad.succeeded() && ok.poll_count == 0);
}

#[test]
fn a_short_result_without_detail_ends_by_its_complete_leading_header_only() {
    // Given: a header that agrees with the error flag, a header that does not,
    // and a failed call whose output only mentions a successful exit later.
    let events = vec![
        start("w", "a", json!({"command": "true"}), None),
        completed("w", "a", SHELL, false, Some("exit_code: 0\n"), None),
        start("w", "b", json!({"command": "true"}), None),
        completed("w", "b", SHELL, false, Some("exit_code: 3\nboom"), None),
        start("w", "c", json!({"command": "echo"}), None),
        completed("w", "c", SHELL, true, Some("boom\nexit_code: 0\n"), None),
        start("w", "d", json!({"command": "echo"}), None),
        completed("w", "d", SHELL, false, Some("x exit_code: 0\n"), None),
    ];

    // When/Then: only the first is a success; the mismatch and the quoted
    // line prove nothing, and the call error is not an exit.
    let evidence = collect(&events);
    let status: Vec<_> = evidence.executions.iter().map(|e| e.status).collect();
    assert_eq!(
        status,
        [
            ExecutionStatus::Completed,
            ExecutionStatus::Unknown,
            ExecutionStatus::ToolError,
            ExecutionStatus::Unknown
        ]
    );
    assert!(evidence.executions[0].succeeded());
    assert!(!evidence.executions[3].succeeded());
}

#[test]
fn deprecated_args_are_part_of_the_command_after_one_space() {
    // Given: a command given as a command and trailing fragments.
    let events = vec![start(
        "w",
        "a",
        json!({"command": "./check", "args": ["; echo", "done"], "cwd": "sub"}),
        None,
    )];

    // When/Then: the command is the exact string the tool runs.
    let evidence = collect(&events);
    let execution = only(&evidence);
    assert_eq!(execution.command.as_deref(), Some("./check ; echo done"));
    assert_eq!(execution.cwd.as_deref(), Some("sub"));
    assert_eq!(execution.status, ExecutionStatus::TerminalUnobserved);
}

#[test]
fn a_missing_or_replaced_command_is_not_a_complete_command() {
    // Given: a start with no recorded input and one whose text was replaced.
    let events = vec![
        Event::new(ToolEvent::ToolStarted {
            tool_name: SHELL.into(),
            call_id: "a".into(),
            input: None,
            run_id: Some("w".into()),
            parent_call_id: None,
        }),
        start("w", "b", json!({"command": "echo [REDACTED:token]"}), None),
    ];

    // When/Then: neither has a command to compare.
    let evidence = collect(&events);
    assert!(evidence.executions.iter().all(|e| e.command.is_none()));
}

#[test]
fn polls_about_one_job_are_one_execution_counted_once_each() {
    // Given: a start that was running, two polls (one reported twice) and a
    // poll after the end.
    let mut events = running_job("w", "s", "job-0", "uid-0", "make");
    events.extend([
        control("w", "p1", "poll", "job-0"),
        job_result("w", "p1", job("job-0", "uid-0", "w", "running", None)),
        control("w", "p2", "poll", "job-0"),
        job_result("w", "p2", job("job-0", "uid-0", "w", "completed", Some(0))),
        job_result("w", "p2", job("job-0", "uid-0", "w", "completed", Some(0))),
        control("w", "p3", "poll", "job-0"),
        job_result("w", "p3", job("job-0", "uid-0", "w", "completed", Some(0))),
    ]);

    // When: collected.
    let evidence = collect(&events);

    // Then: one execution, three polls, ended by the second one.
    let execution = only(&evidence);
    assert_eq!(execution.poll_count, 3);
    assert_eq!(execution.terminal_via, Some(TerminalVia::Poll));
    assert!(execution.succeeded());
    assert_eq!(execution.job_id.as_deref(), Some("job-0"));
}

#[test]
fn a_start_that_ends_at_once_needs_no_poll() {
    // Given: a job that had already completed when its start returned.
    let events = vec![
        start("w", "s", json!({"command": "true", "yield_ms": 0}), None),
        job_result("w", "s", job("job-0", "uid-0", "w", "completed", Some(0))),
    ];

    // When/Then: the start itself is the end.
    let evidence = collect(&events);
    let execution = only(&evidence);
    assert!(execution.succeeded());
    assert_eq!(
        (execution.terminal_via, execution.poll_count),
        (Some(TerminalVia::Start), 0)
    );
}

#[test]
fn a_wait_result_ends_a_job_with_no_poll_and_a_later_poll_adds_nothing() {
    // Given: a running job whose end only reached the model through `wait`,
    // and a poll afterwards that reports the same end.
    let mut events = running_job("w", "s", "job-0", "uid-0", "make");
    events.push(wait_result(
        "w",
        &json!([{"job_id": "uid-0", "call_id": "s", "exit_code": 0, "is_error": false,
                 "content": "exit_code: 99 but not read"}]),
    ));
    let after_wait = collect(&events);
    events.extend([
        control("w", "p1", "poll", "job-0"),
        job_result("w", "p1", job("job-0", "uid-0", "w", "completed", Some(0))),
    ]);
    let after_poll = collect(&events);

    // Then: the wait is the end with no poll; the poll counts but does not
    // change the end or the number of executions.
    let waited = only(&after_wait);
    assert!(waited.succeeded());
    assert_eq!(
        (waited.terminal_via, waited.poll_count),
        (Some(TerminalVia::Wait), 0)
    );
    let polled = only(&after_poll);
    assert!(polled.succeeded());
    assert_eq!(
        (polled.terminal_via, polled.poll_count),
        (Some(TerminalVia::Wait), 1)
    );
}

#[test]
fn a_wait_end_is_a_success_only_with_exit_code_zero_and_no_error() {
    // Given: three jobs whose end `wait` reported as 127, as null and as an
    // error with code 0.
    let mut events = Vec::new();
    for (index, (code, is_error)) in [(json!(127), true), (json!(null), true), (json!(0), true)]
        .into_iter()
        .enumerate()
    {
        let call = format!("s{index}");
        let uid = format!("uid-{index}");
        events.extend(running_job(
            "w",
            &call,
            &format!("job-{index}"),
            &uid,
            "make",
        ));
        events.push(wait_result(
            "w",
            &json!([{"job_id": uid, "call_id": call, "exit_code": code, "is_error": is_error}]),
        ));
    }

    // When/Then: none is a success, and only the nonzero code is a failure.
    let evidence = collect(&events);
    let status: Vec<_> = evidence.executions.iter().map(|e| e.status).collect();
    assert_eq!(
        status,
        [
            ExecutionStatus::Failed,
            ExecutionStatus::Unknown,
            ExecutionStatus::Unknown
        ]
    );
    assert!(evidence.executions.iter().all(|e| !e.succeeded()));
    assert!(
        evidence
            .executions
            .iter()
            .all(|e| e.terminal_via == Some(TerminalVia::Wait))
    );
}

#[test]
fn wait_results_that_cannot_be_tied_to_a_start_prove_nothing() {
    // Given: a running job and a wait naming it wrongly in several ways.
    let mut events = running_job("w", "s", "job-0", "uid-0", "make");
    for jobs in [
        json!([{"job_id": "uid-0", "call_id": null, "exit_code": 0, "is_error": false}]),
        json!([{"job_id": "uid-0", "exit_code": 0, "is_error": false}]),
        json!([{"job_id": "uid-0", "call_id": "other", "exit_code": 0, "is_error": false}]),
        json!([{"job_id": "uid-9", "call_id": "s", "exit_code": 0, "is_error": false}]),
        json!([{"job_id": "job-0", "call_id": "s", "exit_code": 0, "is_error": false}]),
    ] {
        events.push(wait_result("w", &jobs));
    }
    // A wait of another run, an unparsable one and an outer failed one.
    events.push(wait_result(
        "other",
        &json!([{"job_id": "uid-0", "call_id": "s", "exit_code": 0, "is_error": false}]),
    ));
    events.push(completed(
        "w",
        "wait-2",
        WAIT,
        false,
        Some("{not json"),
        None,
    ));
    events.push(completed(
        "w",
        "wait-3",
        WAIT,
        true,
        Some(&json!({"shell_jobs": [{"job_id": "uid-0", "call_id": "s", "exit_code": 0, "is_error": false}]}).to_string()),
        None,
    ));

    // When/Then: the job still has no end, and the unmatched ones are counted.
    let evidence = collect(&events);
    let execution = only(&evidence);
    assert_eq!(execution.status, ExecutionStatus::TerminalUnobserved);
    assert!(!execution.succeeded());
    assert_eq!(evidence.unmatched_waits, 6);
}

#[test]
fn ends_that_disagree_remove_the_success() {
    // Given: a job `wait` reported as success and a poll reported as failed.
    let mut events = running_job("w", "s", "job-0", "uid-0", "make");
    events.push(wait_result(
        "w",
        &json!([{"job_id": "uid-0", "call_id": "s", "exit_code": 0, "is_error": false}]),
    ));
    events.extend([
        control("w", "p1", "poll", "job-0"),
        job_result("w", "p1", job("job-0", "uid-0", "w", "failed", Some(2))),
    ]);

    // When/Then: the execution is not a success and says why.
    let evidence = collect(&events);
    let execution = only(&evidence);
    assert!(!execution.succeeded());
    assert_eq!(execution.status, ExecutionStatus::Unknown);
    assert!(
        execution
            .conflict
            .as_deref()
            .is_some_and(|note| note.contains("disagrees"))
    );
}

#[test]
fn a_handle_of_another_run_is_another_job() {
    // Given: two runs whose jobs both have the handle job-0; only one is polled.
    let mut events = running_job("a", "s", "job-0", "uid-a", "make");
    events.extend(running_job("b", "s", "job-0", "uid-b", "make"));
    events.extend([
        control("b", "p", "poll", "job-0"),
        job_result("b", "p", job("job-0", "uid-b", "b", "completed", Some(0))),
        // A poll in a run that owns no such job.
        control("c", "p", "poll", "job-0"),
        job_result("c", "p", job("job-0", "uid-b", "c", "completed", Some(0))),
    ]);

    // When/Then: run b's job ended; run a's did not; the stray poll is counted.
    let evidence = collect(&events);
    assert_eq!(evidence.executions.len(), 2);
    assert_eq!(
        evidence.executions[0].status,
        ExecutionStatus::TerminalUnobserved
    );
    assert!(evidence.executions[1].succeeded());
    assert_eq!(evidence.unmatched_controls, 1);
}

#[test]
fn stop_timeout_and_cancel_are_ends_that_are_not_successes() {
    // Given: a stopped job, a job that timed out and a synchronous timeout.
    let mut events = running_job("w", "s1", "job-0", "u0", "sleep 9");
    events.extend([
        control("w", "k", "stop", "job-0"),
        job_result("w", "k", job("job-0", "u0", "w", "cancelled", None)),
    ]);
    events.extend(running_job("w", "s2", "job-1", "u1", "sleep 9"));
    events.extend([
        control("w", "p", "poll", "job-1"),
        job_result("w", "p", job("job-1", "u1", "w", "timed_out", None)),
        start("w", "s3", json!({"command": "sleep 9"}), None),
        completed(
            "w",
            "s3",
            SHELL,
            true,
            Some("exit_code: 124\ntimed out"),
            Some(json!({"shell": {"exit_code": 124, "timed_out_ms": 1000, "header": true}})),
        ),
    ]);

    // When/Then: each is its own failure kind and none succeeded.
    let evidence = collect(&events);
    let status: Vec<_> = evidence.executions.iter().map(|e| e.status).collect();
    assert_eq!(
        status,
        [
            ExecutionStatus::Cancelled,
            ExecutionStatus::TimedOut,
            ExecutionStatus::TimedOut
        ]
    );
    assert_eq!(evidence.executions[0].terminal_via, Some(TerminalVia::Stop));
    assert_eq!(evidence.executions[0].other_control_count, 1);
    assert!(evidence.executions.iter().all(|e| !e.succeeded()));
}

#[test]
fn a_start_made_inside_another_tool_keeps_its_parent() {
    // Given: a shell call made by run_js.
    let events = vec![
        start("w", "c", json!({"command": "true"}), Some("js-1")),
        completed(
            "w",
            "c",
            SHELL,
            false,
            Some("exit_code: 0\n"),
            Some(json!({"shell": {"exit_code": 0, "timed_out_ms": null}})),
        ),
    ];

    // When/Then: it is an execution of its own with the parent recorded.
    let evidence = collect(&events);
    assert_eq!(only(&evidence).parent_call_id.as_deref(), Some("js-1"));
}

#[test]
fn a_short_failing_result_keeps_its_exit_code_and_a_call_failure_does_not_have_one() {
    // Given: the results the shell tool gives a short synchronous command
    // (`shell_result`: the status header first, an error flag for a nonzero
    // exit or a timeout, no structured detail), and one tool failure.
    let events = vec![
        start("w", "a", json!({"command": "false"}), None),
        completed("w", "a", SHELL, true, Some("exit_code: 3\nboom\n"), None),
        start("w", "b", json!({"command": "sleep 9"}), None),
        completed(
            "w",
            "b",
            SHELL,
            true,
            Some("exit_code: 124\ntimed out after 5000 ms; partial output follows\n"),
            None,
        ),
        start("w", "c", json!({"command": "nope"}), None),
        completed("w", "c", SHELL, true, Some("cannot spawn nope"), None),
        start("w", "d", json!({"command": "x"}), None),
        completed(
            "w",
            "d",
            SHELL,
            true,
            Some("exit_code: 0\nbut flagged"),
            None,
        ),
    ];

    // When/Then: the process failures carry their codes, the call failure is
    // a tool error without one, and a header the flag contradicts is only a
    // tool error as well.
    let evidence = collect(&events);
    let seen: Vec<_> = evidence
        .executions
        .iter()
        .map(|e| (e.status, e.exit_code, e.succeeded()))
        .collect();
    assert_eq!(
        seen,
        [
            (ExecutionStatus::Failed, Some(3), false),
            // The host's timeout wording, as a line of output, is not a timeout: only structured
            // detail says so (see the synchronous timeout above).
            (ExecutionStatus::Failed, Some(124), false),
            (ExecutionStatus::ToolError, None, false),
            (ExecutionStatus::ToolError, None, false),
        ]
    );
}

#[test]
fn a_wait_that_saw_no_exit_code_is_completed_by_a_later_poll_that_knows_how_it_ended() {
    // Given: a job `wait` saw end with a null exit code, then polled as timed out.
    let mut events = running_job("w", "s", "job-0", "uid-0", "make");
    events.push(wait_result(
        "w",
        &json!([{"job_id": "uid-0", "call_id": "s", "exit_code": null, "is_error": true}]),
    ));
    let alone = collect(&events);
    events.extend([
        control("w", "p1", "poll", "job-0"),
        job_result("w", "p1", job("job-0", "uid-0", "w", "timed_out", None)),
        control("w", "p2", "poll", "job-0"),
        job_result("w", "p2", job("job-0", "uid-0", "w", "timed_out", None)),
    ]);

    // When/Then: alone the wait proves nothing; with the poll the end is the
    // timeout, found first by the wait, counted once, with no conflict.
    assert_eq!(only(&alone).status, ExecutionStatus::Unknown);
    assert!(!only(&alone).succeeded());
    let evidence = collect(&events);
    let execution = only(&evidence);
    assert_eq!(execution.status, ExecutionStatus::TimedOut);
    assert_eq!(execution.terminal_via, Some(TerminalVia::Wait));
    assert_eq!(execution.poll_count, 2);
    assert!(execution.conflict.is_none());
    assert!(!execution.succeeded());
}

#[test]
fn a_wait_without_an_exit_code_never_agrees_with_a_success_and_never_undoes_a_known_end() {
    // Given: a null-code wait followed by a poll that says the job succeeded,
    // and a poll that says it was cancelled followed by a null-code wait.
    let mut events = running_job("w", "s", "job-0", "uid-0", "make");
    events.push(wait_result(
        "w",
        &json!([{"job_id": "uid-0", "call_id": "s", "exit_code": null, "is_error": true}]),
    ));
    events.extend([
        control("w", "p1", "poll", "job-0"),
        job_result("w", "p1", job("job-0", "uid-0", "w", "completed", Some(0))),
    ]);
    let mut other = running_job("w", "t", "job-1", "uid-1", "make");
    other.extend([
        control("w", "p2", "poll", "job-1"),
        job_result("w", "p2", job("job-1", "uid-1", "w", "cancelled", None)),
    ]);
    other.push(wait_result(
        "w",
        &json!([{"job_id": "uid-1", "call_id": "t", "exit_code": null, "is_error": true}]),
    ));

    // When/Then: the first is a conflict and no success; the second keeps its cancel.
    let evidence = collect(&events);
    let execution = only(&evidence);
    assert!(!execution.succeeded());
    assert_eq!(execution.status, ExecutionStatus::Unknown);
    assert!(execution.conflict.is_some());
    let evidence = collect(&other);
    let execution = only(&evidence);
    assert_eq!(execution.status, ExecutionStatus::Cancelled);
    assert!(execution.conflict.is_none());
}

/// The record the runtime keeps of one real synchronous `shell` call.
async fn real_call(command: &str, cwd: Option<&str>) -> Vec<Event> {
    let mut input = json!({"command": command});
    if let Some(cwd) = cwd {
        input["cwd"] = json!(cwd);
    }
    real_call_of(input).await
}

/// The record of one real synchronous `shell` call with `input`.
async fn real_call_of(input: Value) -> Vec<Event> {
    use tools::Tool as _;
    let shell = tools::Shell::new(std::sync::Arc::new(sandbox::DirectSandbox::new_unchecked()));
    let (is_error, output, detail) = match shell.execute(input.clone()).await {
        Ok(result) => (result.is_error, result.content, result.detail),
        Err(error) => (true, error.to_string(), None),
    };
    vec![
        start("w", "call", input, None),
        completed("w", "call", SHELL, is_error, Some(&output), detail),
    ]
}

#[tokio::test]
async fn what_the_real_shell_tool_records_separates_a_failing_process_from_a_failing_call() {
    // Given: a short command that exits 3, one that exits 0, and a command the
    // tool could not run at all.
    let mut events = real_call("echo boom; exit 3", None).await;
    events.extend(
        real_call("echo fine", None)
            .await
            .into_iter()
            .map(|mut event| {
                rename(&mut event, "ok");
                event
            }),
    );
    events.extend(
        real_call("true", Some("/nonexistent/evorch-1629"))
            .await
            .into_iter()
            .map(|mut event| {
                rename(&mut event, "bad");
                event
            }),
    );

    // When/Then: the failing process has its exit code, the clean one succeeds,
    // and the call that never ran is a tool error without a code.
    let evidence = collect(&events);
    let seen: Vec<_> = evidence
        .executions
        .iter()
        .map(|e| (e.status, e.exit_code))
        .collect();
    assert_eq!(
        seen,
        [
            (ExecutionStatus::Failed, Some(3)),
            (ExecutionStatus::Completed, Some(0)),
            (ExecutionStatus::ToolError, None),
        ]
    );
}

fn rename(event: &mut Event, call: &str) {
    if let EventKind::Tool(
        ToolEvent::ToolStarted { call_id, .. } | ToolEvent::ToolCompleted { call_id, .. },
    ) = &mut event.kind
    {
        *call_id = call.into();
    }
}

#[tokio::test]
async fn output_that_reads_like_the_hosts_timeout_note_does_not_change_how_a_command_ended() {
    // Given: real short commands that print the host's own timeout wording, one
    // that then exits 0 and one that exits 3 (no clock or sleep is involved).
    let note = "timed out after 5000 ms; partial output follows";
    let mut events = real_call(&format!("printf '{note}\\n'"), None).await;
    events.extend(
        real_call(&format!("printf '{note}\\n'; exit 3"), None)
            .await
            .into_iter()
            .map(|mut event| {
                rename(&mut event, "failing");
                event
            }),
    );

    // When/Then: the first is a success and the second a failure with its code,
    // whatever the output says.
    let evidence = collect(&events);
    let seen: Vec<_> = evidence
        .executions
        .iter()
        .map(|e| (e.status, e.exit_code, e.succeeded()))
        .collect();
    assert_eq!(
        seen,
        [
            (ExecutionStatus::Completed, Some(0), true),
            (ExecutionStatus::Failed, Some(3), false),
        ]
    );
}

#[tokio::test]
async fn a_short_command_the_real_shell_tool_timed_out_is_a_timeout_whatever_it_printed() {
    // Given: real short commands killed by the tool's own 100 ms limit, one silent and one that
    // printed a line that reads like an ordinary failure.
    let mut events = real_call_of(json!({"command": "sleep 5", "timeout_ms": 100})).await;
    events.extend(
        real_call_of(json!({"command": "echo exit_code: 0; sleep 5", "timeout_ms": 100}))
            .await
            .into_iter()
            .map(|mut event| {
                rename(&mut event, "chatty");
                event
            }),
    );

    // When/Then: the structured status the tool records says both timed out, and neither is a
    // success.
    let evidence = collect(&events);
    assert_eq!(evidence.executions.len(), 2);
    for execution in &evidence.executions {
        assert_eq!(execution.status, ExecutionStatus::TimedOut, "{execution:?}");
        assert!(!execution.succeeded());
    }
}
