#![cfg(windows)]

use sandbox::{BwrapConfig, SpawnLedger, composition, platform_owned};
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
async fn only_explicit_approved_host_scripts_run_and_they_use_the_reviewed_text() {
    let root = tempfile::tempdir().unwrap();
    tools::set_shell_job_handle_dir(root.path().join("handles")).unwrap();
    let project = root.path().join("試行 with spaces");
    std::fs::create_dir(&project).unwrap();
    let ledger = SpawnLedger::new();
    let policy = platform_owned(BwrapConfig::new(project.clone()), &ledger).unwrap();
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
