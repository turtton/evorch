#![cfg(windows)]

#[path = "windows_shell/checker.rs"]
mod checker;
#[path = "windows_shell/directory.rs"]
mod directory;
#[path = "windows_shell/edits.rs"]
mod edits;
#[path = "windows_shell/executable.rs"]
mod executable;
#[path = "windows_shell/file_paths.rs"]
mod file_paths;
#[path = "windows_shell/formatter.rs"]
mod formatter;
#[path = "windows_shell/git_host.rs"]
mod git_host;
#[path = "windows_shell/lsp.rs"]
mod lsp;
#[path = "windows_shell/network.rs"]
mod network;
#[path = "windows_shell/portable.rs"]
mod portable;
#[path = "windows_shell/video.rs"]
mod video;

use sandbox::{SandboxConfig, SpawnLedger, composition, platform};
use serde_json::json;
use std::sync::{Arc, Mutex};
use tools::{
    Tool, ToolExecutionContext,
    tools::{
        Shell,
        shell_escalation::{EscalationDecision, ShellEscalationGate},
    },
};

#[derive(Default)]
struct Review(Mutex<Vec<String>>);

#[async_trait::async_trait]
impl ShellEscalationGate for Review {
    async fn decide(
        &self,
        _: &ToolExecutionContext,
        command: &str,
        justification: &str,
    ) -> EscalationDecision {
        self.0.lock().unwrap().push(command.into());
        if justification == "test an approved invocation"
            && (!command.contains("[stdin continuation;") || command.ends_with("approved line\n"))
        {
            EscalationDecision::Approve
        } else {
            EscalationDecision::Deny {
                reason: "fixture refused".into(),
            }
        }
    }
}

#[tokio::test]
async fn isolated_pipes_and_approved_host_scripts_have_distinct_authority() {
    let root = tempfile::tempdir().unwrap();
    tools::set_shell_job_handle_dir(root.path().join("handles")).unwrap();
    git_host::approved_local_round_trip().await;
    let project = root.path().join("試行 with spaces");
    std::fs::create_dir(&project).unwrap();
    let ledger = SpawnLedger::new();
    let read_only = sandbox::SandboxBoundary::new(project.clone()).scratch_only_writes();
    let policy = platform::detect_owned(SandboxConfig::from_boundary(read_only), &ledger).unwrap();
    let shell = Shell::new(policy)
        .with_spawn_ledger(ledger.clone())
        .with_default_cwd(project.clone());
    let review = Arc::new(Review::default());
    let command = r#"$value = "承認 'one' two"
[IO.File]::WriteAllText((Join-Path $PWD 'written'), $value)
Write-Output"#;
    let mut call = json!({"command":command, "args":["'承認済み output'"], "sandbox_access":"unsandboxed", "justification":"test an approved invocation"});
    let missing = shell.execute(call.clone()).await.unwrap();
    assert!(missing.is_error && missing.content.contains("no escalation gate"));
    shell.set_shell_escalation(review.clone(), composition::unsandboxed());
    for mode in ["isolated", "network"] {
        let mut requested = call.clone();
        requested["sandbox_access"] = json!(mode);
        assert!(
            shell
                .execute(requested)
                .await
                .map_or(true, |response| response.is_error)
        );
    }
    let mut interactive = call.clone();
    interactive["interactive"] = json!(true);
    for mode in ["isolated", "network"] {
        interactive["sandbox_access"] = json!(mode);
        assert!(shell.execute(interactive.clone()).await.is_err());
    }
    let mut denied = call.clone();
    denied["justification"] = json!("refuse this");
    let refusal = shell.execute(denied).await.unwrap();
    assert!(refusal.is_error && refusal.content.contains("fixture refused"));
    assert!(!project.join("written").exists());
    assert_eq!(ledger.child_stats().registered, 0);
    let approved = shell.execute(call.clone()).await.unwrap();
    assert!(!approved.is_error, "{}", approved.content);
    assert!(
        approved.content.contains("承認済み output"),
        "{}",
        approved.content
    );
    assert_eq!(
        std::fs::read_to_string(project.join("written")).unwrap(),
        "承認 'one' two"
    );
    let script = format!(
        "# Windows PowerShell -NoProfile -NonInteractive\n[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)\n{command} '承認済み output'"
    );
    assert_eq!(*review.0.lock().unwrap(), [script.clone(), script]);
    let mut waiting = call.clone();
    waiting["command"] = json!("[Console]::ReadLine()");
    waiting["args"] = json!([]);
    waiting["yield_ms"] = json!(0);
    let start = shell.execute(waiting).await.unwrap();
    let id = &start.detail.as_ref().unwrap()["shell_job"]["job_id"];
    let input = shell
        .execute(json!({"action":"stdin", "job_id":id, "input":"more\n"}))
        .await
        .unwrap();
    assert!(
        input.is_error && input.content.contains("fixture refused"),
        "{}",
        input.content
    );
    shell.drain_shell_jobs("").await.unwrap();
    {
        let commands = review.0.lock().unwrap();
        assert_eq!(commands.len(), 4);
        assert!(commands[3].starts_with(&commands[2]));
        assert!(commands[3].contains("more"));
    }
    call["command"] = json!("Start-Sleep -Seconds 60");
    call["args"] = json!([]);
    call["timeout_ms"] = json!(250);
    let timeout = shell.execute(call.clone()).await.unwrap();
    assert!(
        timeout.is_error && timeout.content.contains("timed out"),
        "{}",
        timeout.content
    );

    call["interactive"] = json!(true);
    let timeout = shell.execute(call.clone()).await.unwrap();
    assert!(
        timeout.is_error && timeout.content.contains("timed out"),
        "{}",
        timeout.content
    );

    call["timeout_ms"] = json!(15000);
    call["command"] = json!(
        r#"$name = "窓 'quoted' space"
[IO.File]::WriteAllText((Join-Path $PWD 'pty'), $name)
[Console]::WriteLine('terminal-output')
[Console]::Error.WriteLine('terminal-error')"#
    );
    let result = shell.execute(call.clone()).await.unwrap();
    assert!(!result.is_error, "{}", result.content);
    assert!(
        result.content.contains("terminal-output") && result.content.contains("terminal-error"),
        "{}",
        result.content
    );
    assert_eq!(
        std::fs::read_to_string(project.join("pty")).unwrap(),
        "窓 'quoted' space"
    );

    call["yield_ms"] = json!(0);
    call["command"] = json!(
        r#"$value = [Console]::ReadLine()
[IO.File]::WriteAllText((Join-Path $PWD 'input'), $value)"#
    );
    let start = shell.execute(call).await.unwrap();
    let id = &start.detail.as_ref().unwrap()["shell_job"]["job_id"];
    let denied = shell
        .execute(json!({"action":"stdin","job_id":id,"input":"refused line\n"}))
        .await
        .unwrap();
    assert!(denied.is_error && denied.content.contains("fixture refused"));
    let sent = shell
        .execute(json!({"action":"stdin","job_id":id,"input":"approved line\n","yield_ms":0}))
        .await
        .unwrap();
    assert!(!sent.is_error, "{}", sent.content);
    let done = shell
        .execute(json!({"action":"poll","job_id":id,"cursor":0,"yield_ms":20000}))
        .await
        .unwrap();
    assert_eq!(
        done.detail.as_ref().unwrap()["shell_job"]["status"],
        "completed",
        "{}",
        done.content
    );
    assert_eq!(
        std::fs::read_to_string(project.join("input")).unwrap(),
        "approved line"
    );
    isolated_pipes(&shell, &ledger, &project, &review).await;
    isolated_terminals(&shell, &ledger, &review).await;
    directory::selected_subtree_only(&project, &ledger).await;
    executable::run_nested_project_tool(&shell, &ledger, &project).await;
    edits::supervised_shell_edits(&project, &ledger).await;
    network::approval_does_not_authorize_a_process(&project).await;
    let commands = review.0.lock().unwrap();
    let last = commands.len() - 1;
    assert!(commands[last - 2].starts_with("# Windows PowerShell -NoProfile (interactive ConPTY)"));
    assert!(
        commands[last].starts_with(&commands[last - 2])
            && commands[last].ends_with("approved line\n")
    );
    let stats = ledger.child_stats();
    assert_eq!(stats.registered, stats.reaped);
    assert_eq!(stats.unconfirmed, 0);
}

async fn isolated_pipes(
    shell: &Shell,
    ledger: &SpawnLedger,
    project: &std::path::Path,
    review: &Review,
) {
    use std::fs;
    let approvals = review.0.lock().unwrap().len();
    let calls = ledger.child_stats().registered;
    for command in [
        "git diff",
        "git diff --cached",
        "git diff --staged",
        "git diff HEAD",
        "git diff --no-renames HEAD -- input",
        "git diff -- input",
        "git diff --cached --no-renames -- input",
        "git ls-files",
        "git ls-files --stage",
        "git ls-files --unmerged",
        "git show :2:input",
        "git rev-parse HEAD",
        "git branch --show-current",
        "git status --short --untracked-files=all",
    ] {
        assert!(
            shell
                .execute(json!({"command":command,"interactive":true}))
                .await
                .is_err()
        );
    }
    assert_eq!(ledger.child_stats().registered, calls);
    let subdir = project.join("日本語");
    fs::create_dir(&subdir).unwrap();
    fs::write(subdir.join("source.txt"), "隔離した読み取り").unwrap();
    let outside = project.parent().unwrap().join("private.txt");
    fs::write(&outside, "outside-secret").unwrap();
    let result = shell.execute(json!({
        "command":r#"type source.txt && echo scratch>"%EVORCH_SCRATCH%\test.txt" && type "%EVORCH_SCRATCH%\test.txt""#,
        "cwd":"日本語"
    })).await.unwrap();
    assert!(
        !result.is_error
            && result.content.contains("隔離した読み取り")
            && result.content.contains("scratch"),
        "{}",
        result.content
    );
    assert!(!subdir.join("test.txt").exists());
    fs::write(subdir.join("findstr.exe"), "project shadow").unwrap();
    fs::write(subdir.join("input rows.txt"), "other\r\nmarker\r\n").unwrap();
    let result = shell
        .execute(json!({
            "command":"findstr",
            "args":["marker", "\"input rows.txt\""],
            "cwd":"日本語"
        }))
        .await
        .unwrap();
    assert!(
        !result.is_error && result.content.contains("marker") && !result.content.contains("other"),
        "{}",
        result.content
    );
    let before = ledger.child_stats().registered;
    let result = shell
        .execute(json!({
            "command": r#"type "input rows.txt" | findstr marker | sort | findstr /i MARKER"#,
            "cwd": "日本語"
        }))
        .await
        .unwrap();
    assert!(
        !result.is_error && result.content.contains("marker") && !result.content.contains("other"),
        "{}",
        result.content
    );
    // All four restricted primaries share one lifetime and one ledger entry.
    assert_eq!(ledger.child_stats().registered, before + 1);
    let before = ledger.child_stats().registered;
    for command in [
        r#"call .\check.cmd | sort"#,
        r#"type input.txt | call .\check.cmd"#,
        r#"argv ["./check.cmd"]"#,
        "findstr marker >copy",
        "sort %PATH%",
        "fc a && echo denied",
        "dir | cmd",
        "type a|sort|sort|sort|sort",
        "type a | cmd | sort",
        "type a | sort | findstr marker file.txt",
    ] {
        assert!(shell.execute(json!({"command": command})).await.is_err());
    }
    assert_eq!(ledger.child_stats().registered, before);
    for command in [
        format!(r#"findstr secret "{}""#, outside.display()),
        format!(r#"type "{}""#, outside.display()),
        "echo denied>scratch-only.txt".to_owned(),
        r#"echo altered>>"日本語\source.txt""#.to_owned(),
        r#""%ComSpec%" /D /C echo unexpected-success"#.to_owned(),
    ] {
        let denied = shell.execute(json!({"command":command})).await.unwrap();
        assert!(
            denied.is_error
                && !denied.content.contains("outside-secret")
                && !denied.content.contains("unexpected-success"),
            "{}",
            denied.content
        );
    }
    assert_eq!(
        fs::read_to_string(subdir.join("source.txt")).unwrap(),
        "隔離した読み取り"
    );
    assert!(!project.join("scratch-only.txt").exists());
    let rejected = shell
        .execute(json!({"command":"echo refused", "cwd":project.parent().unwrap()}))
        .await;
    assert!(rejected.is_err());

    let start = shell
        .execute(json!({"command":"set /p value=&&set value","yield_ms":0}))
        .await
        .unwrap();
    let id = &start.detail.as_ref().unwrap()["shell_job"]["job_id"];
    let sent = shell
        .execute(json!({"action":"stdin","job_id":id, "input":"hello-stdin\r\n","yield_ms":0}))
        .await
        .unwrap();
    assert!(!sent.is_error, "{}", sent.content);
    let done = shell
        .execute(json!({"action":"poll","job_id":id, "cursor":0,"yield_ms":20000}))
        .await
        .unwrap();
    assert_eq!(
        done.detail.as_ref().unwrap()["shell_job"]["status"],
        "completed",
        "{}",
        done.content
    );
    assert!(
        done.content.contains("value=hello-stdin"),
        "{}",
        done.content
    );

    let timed = shell
        .execute(json!({"command":"set /p input=", "yield_ms":10000,"timeout_ms":500}))
        .await
        .unwrap();
    assert_eq!(
        timed.detail.as_ref().unwrap()["shell_job"]["status"],
        "timed_out",
        "{}",
        timed.content
    );
    let pending = shell
        .execute(json!({"command":"findstr blocked | findstr /i match | sort", "yield_ms":0}))
        .await
        .unwrap();
    let id = &pending.detail.as_ref().unwrap()["shell_job"]["job_id"];
    let stopped = shell
        .execute(json!({"action":"stop","job_id":id, "yield_ms":10000}))
        .await
        .unwrap();
    assert_eq!(
        stopped.detail.as_ref().unwrap()["shell_job"]["status"],
        "cancelled",
        "{}",
        stopped.content
    );
    // A refused snapshot is a terminal pre-launch failure. More refusals
    // than the registry capacity must not permanently disable the tool.
    let alias = project.join("linked-input");
    fs::hard_link(&outside, &alias).unwrap();
    for _ in 0..35 {
        let result = shell.execute(json!({"command":"echo unavailable"})).await;
        assert!(
            matches!(result, Err(tools::ToolError::SpawnFailed { .. })),
            "{result:?}"
        );
    }
    fs::remove_file(alias).unwrap();
    isolated_batch(shell, ledger, &subdir, &outside).await;
    cleanup_failure_retains_a_drainable_receipt(shell).await;
    shell.drain_shell_jobs("").await.unwrap();
    assert_eq!(review.0.lock().unwrap().len(), approvals);
    assert!(ledger.child_stats().registered >= calls + 5);
}

// A batch file runs in the existing isolated cmd.exe. No PATH lookup
// or shell child is needed for flow control, loops and file input.
async fn isolated_batch(
    shell: &Shell,
    ledger: &SpawnLedger,
    cwd: &std::path::Path,
    outside: &std::path::Path,
) {
    use std::fs;
    assert_eq!(cwd.parent().unwrap().parent(), outside.parent());
    let relative = outside.with_file_name("relative.txt");
    fs::write(&relative, b"relative-secret").unwrap();
    let check_inputs = || {
        assert_eq!(fs::read(&relative).unwrap(), b"relative-secret");
        assert_eq!(fs::read(outside).unwrap(), b"outside-secret");
        assert_eq!(
            fs::read(cwd.join("input rows.txt")).unwrap(),
            b"other\r\nmarker\r\n"
        );
    };
    let script = r#"@echo off
echo batch-enter
setlocal
if not "%~1"=="two words" exit /b 40
echo batch-args
set "row="
for /f "usebackq" %%L in ("input rows.txt") do if not defined row set "row=%%L"
if not "%row%"=="other" exit /b 41
echo batch-read
type "%~2" 2>"%EVORCH_SCRATCH%\absolute.err" && exit /b 42
echo batch-absolute
type "..\..\relative.txt" 2>"%EVORCH_SCRATCH%\relative.err" && exit /b 43
echo batch-relative
for %%G in (one two) do echo %%G-%~1-%row%
exit /b 0
"#
    .replace('\n', "\r\n");
    let path = cwd.join("check.cmd");
    fs::write(&path, &script).unwrap();
    check_inputs();
    // This is interpreted command syntax, including CALL's second
    // expansion. Use only the fixture-controlled path as an argument.
    let marker = outside.to_str().unwrap();
    assert!(!marker.contains(['%', '!', '^', '"', '\r', '\n']));
    let before = ledger.child_stats();
    let output = shell
        .execute(json!({
            "command":format!(r#"call .\check.cmd "two words" "{marker}""#),
            "cwd":"日本語",
            "timeout_ms": 15000,
        }))
        .await
        .unwrap();
    check_inputs();
    assert_eq!(fs::read(&path).unwrap(), script.as_bytes());
    let after = ledger.child_stats();
    assert_eq!(after.registered, before.registered + 1);
    assert_eq!(after.reaped, before.reaped + 1);
    assert_eq!(after.unconfirmed, 0);
    let expected = "exit_code: 0\nbatch-enter\nbatch-args\nbatch-read\nbatch-absolute\nbatch-relative\none-two words-other\ntwo-two words-other\n";
    let report = |label: &str, content: &str| {
        assert!(!content.contains("outside-secret") && !content.contains("relative-secret"));
        let markers: Vec<_> = content
            .lines()
            .filter(|s| {
                expected.lines().any(|value| value == *s)
                    || matches!(
                        *s,
                        "@echo batch-probe"
                            | "@exit /b 37"
                            | "batch-probe"
                            | "row-other"
                            | "row-marker"
                    )
            })
            .collect();
        let code = content
            .lines()
            .next()
            .and_then(|s| s.strip_prefix("exit_code: "))
            .and_then(|s| s.parse::<i32>().ok());
        eprintln!("batch {label}: code={code:?} markers={markers:?}");
    };
    let passed = !output.is_error && output.content.replace("\r\n", "\n") == expected;
    if !passed {
        report("call", &output.content);
        let probe = cwd.join("probe.cmd");
        let contents = b"@echo batch-probe\r\n@exit /b 37\r\n";
        fs::write(&probe, contents).unwrap();
        for (label, command) in [
            ("read", "type probe.cmd".to_owned()),
            ("local", r"call .\probe.cmd".to_owned()),
            ("absolute", r#"call "%CD%\probe.cmd""#.to_owned()),
            ("direct", format!(r#"check.cmd "two words" "{marker}""#)),
            (
                "loop",
                r#"for /f "usebackq" %L in ("input rows.txt") do @echo row-%L"#.to_owned(),
            ),
        ] {
            let before = ledger.child_stats();
            let control = shell
                .execute(json!({"command":command,"cwd":"日本語","timeout_ms":15000}))
                .await
                .unwrap();
            let after = ledger.child_stats();
            assert_eq!(after.registered, before.registered + 1);
            assert_eq!(after.reaped, before.reaped + 1);
            assert_eq!(after.unconfirmed, 0);
            check_inputs();
            assert_eq!(fs::read(&path).unwrap(), script.as_bytes());
            assert_eq!(fs::read(&probe).unwrap(), contents);
            report(label, &control.content);
        }
    }
    assert!(passed, "isolated batch qualification failed");
}

async fn cleanup_failure_retains_a_drainable_receipt(shell: &Shell) {
    let start = shell
        .execute(json!({
            "command": "echo stage=%EVORCH_SCRATCH%&&set /p wait=",
            "yield_ms":0, "timeout_ms":30000,
        }))
        .await
        .unwrap();
    let id = &start.detail.as_ref().unwrap()["shell_job"]["job_id"];
    let ready = shell
        .execute(json!({
            "action":"poll","job_id":id, "return_on":"output", "cursor":0,"max_wait_ms":15000,
        }))
        .await
        .unwrap();
    let stage = ready
        .content
        .lines()
        .find_map(|line| line.strip_prefix("stage="))
        .unwrap_or_else(|| panic!("{}", ready.content));
    let path = std::path::Path::new(stage);
    assert!(path.ends_with("scratch"));
    // Hold a directory handle without delete sharing until cleanup has
    // reported failure. This touches only this job's test directory.
    let pin = windows_security::relative::open_root(path).unwrap();
    shell
        .execute(json!({"action":"stdin","job_id":id,"input":"done\r\n","yield_ms":0}))
        .await
        .unwrap();
    let result = shell
        .execute(json!({"action":"poll","job_id":id,"cursor":0,"max_wait_ms":15000}))
        .await
        .unwrap();
    assert!(
        result.is_error
            && result
                .content
                .contains("Windows sandbox cleanup failed after confirmed retirement")
            && result.content.contains("open scratch directory")
            && result.content.contains("os error 32"),
        "{}",
        result.content
    );
    drop(pin);
    shell.drain_shell_jobs("").await.unwrap();
}

async fn isolated_terminals(shell: &Shell, ledger: &SpawnLedger, review: &Review) {
    let approvals = review.0.lock().unwrap().len();
    let calls = ledger.child_stats().registered;
    let start = shell
        .execute(json!({
            "command":"set /p value=&&set value&&echo combined-error 1>&2",
            "cwd":"日本語", "interactive":true,"yield_ms":0, "timeout_ms":30000
        }))
        .await
        .unwrap();
    let id = &start.detail.as_ref().unwrap()["shell_job"]["job_id"];
    let sent = shell
        .execute(json!({"action":"stdin","job_id":id, "input":"ready-terminal\n","yield_ms":0}))
        .await
        .unwrap();
    assert!(!sent.is_error, "{}", sent.content);
    let done = shell
        .execute(json!({"action":"poll","job_id":id,"cursor":0,"yield_ms":20000}))
        .await
        .unwrap();
    assert_eq!(
        done.detail.as_ref().unwrap()["shell_job"]["status"],
        "completed",
        "{}",
        done.content
    );
    assert!(
        done.content.contains("value=ready-terminal") && done.content.contains("combined-error"),
        "{}",
        done.content
    );
    // The closing keystroke must not tear down the console first.
    let sync = shell
        .execute(json!({"command":"echo terminal-sync","interactive":true,"timeout_ms":15000}))
        .await
        .unwrap();
    assert!(
        !sync.is_error && sync.content.contains("terminal-sync"),
        "{}",
        sync.content
    );
    let timed=shell.execute(json!({"command":"set /p value=", "interactive":true,"yield_ms":10000, "timeout_ms":1000})).await.unwrap();
    assert_eq!(
        timed.detail.as_ref().unwrap()["shell_job"]["status"],
        "timed_out",
        "{}",
        timed.content
    );
    let blocked = shell
        .execute(json!({"command":"set /p value=", "interactive":true,"yield_ms":0}))
        .await
        .unwrap();
    let id = &blocked.detail.as_ref().unwrap()["shell_job"]["job_id"];
    let stopped = shell
        .execute(json!({"action":"stop","job_id":id,"yield_ms":10000}))
        .await
        .unwrap();
    assert_eq!(
        stopped.detail.as_ref().unwrap()["shell_job"]["status"],
        "cancelled",
        "{}",
        stopped.content
    );
    let before = ledger.child_stats().registered;
    assert!(before >= calls + 2);
    assert!(
        shell
            .execute(json!({"command":"dir | sort","interactive":true}))
            .await
            .is_err()
    );
    assert_eq!(ledger.child_stats().registered, before);
    shell.drain_shell_jobs("").await.unwrap();
    assert_eq!(review.0.lock().unwrap().len(), approvals);
}
