use super::*;
use std::{fs, path::Path, time::Instant};

pub(super) async fn run_nested_project_tool(shell: &Shell, ledger: &SpawnLedger, project: &Path) {
    let cwd = project.join("試験");
    fs::create_dir_all(cwd.join("bin")).unwrap();
    fs::write(cwd.join("example.txt"), b"original").unwrap();
    fs::copy(
        env!("CARGO_BIN_EXE_comment-checker-test-fixture"),
        cwd.join("bin/check tool.exe"),
    )
    .unwrap();
    let command = r#"".\bin\check tool.exe" --project-fixture"#;
    let before = ledger.child_stats().registered;
    let began = Instant::now();
    let result = shell
        .execute(json!({
            "cwd":"試験",
            "command":format!(r#"{command} "two words" "" 文字 | findstr project-argv-ok | sort"#)
        }))
        .await
        .unwrap();
    assert!(
        !result.is_error
            && result.content.contains("project-argv-ok")
            && !result.content.contains("not-selected"),
        "{}",
        result.content
    );
    eprintln!(
        "Isolated Windows project fixture and two filters through retirement: {:?}",
        began.elapsed()
    );
    let argv = json!([
        "./bin/check tool.exe",
        "--project-fixture",
        "--literal-argv",
        "",
        "two words",
        "文字",
        "a\"b",
        "tail\\",
        "x & echo hidden>escaped | sort",
        "%TEMP%",
        "a\nb"
    ]);
    let direct = shell
        .execute(json!({
            "cwd":"試験", "command":format!("argv {argv}")
        }))
        .await
        .unwrap();
    assert!(
        !direct.is_error && direct.content.contains("project-literal-ok"),
        "{}",
        direct.content
    );
    assert!(!direct.content.contains("hidden"));
    for (filter, expected) in [
        ("findstr project-literal-ok | sort", "project-literal-ok"),
        ("findstr absent | sort", "exit_code: 1"),
    ] {
        let result = shell
            .execute(json!({
                "cwd":"試験", "command":format!("argv {argv} | {filter}")
            }))
            .await
            .unwrap();
        assert_eq!(result.is_error, filter.contains("absent"));
        assert!(result.content.contains(expected), "{}", result.content);
    }
    let nonzero = shell
        .execute(json!({
            "cwd":"試験", "command":format!("{command} --exit")
        }))
        .await
        .unwrap();
    assert!(
        nonzero.is_error && nonzero.content.contains("exit_code: 19"),
        "{}",
        nonzero.content
    );
    for interactive in [false, true] {
        let job = shell
            .execute(json!({
                "cwd":"試験", "command":format!("{command} --read"), "interactive":interactive,
                "yield_ms":0, "timeout_ms":30000
            }))
            .await
            .unwrap();
        let id = &job.detail.as_ref().unwrap()["shell_job"]["job_id"];
        let sent = shell
            .execute(json!({
                "action":"stdin", "job_id":id, "input":"check-stdin\n", "yield_ms":0
            }))
            .await
            .unwrap();
        assert!(!sent.is_error, "{}", sent.content);
        let done = shell
            .execute(json!({
                "action":"poll", "job_id":id, "cursor":0, "yield_ms":20000
            }))
            .await
            .unwrap();
        assert!(
            !done.is_error && done.content.contains("project-stdin=check-stdin"),
            "{}",
            done.content
        );
    }
    assert_eq!(fs::read(cwd.join("example.txt")).unwrap(), b"original");
    assert!(!cwd.join("escaped").exists());
    assert_eq!(ledger.child_stats().registered, before + 7);
    project_pipeline(ledger, project, &cwd).await;
}

async fn project_pipeline(ledger: &SpawnLedger, project: &Path, cwd: &Path) {
    // Deliberately allow project edits in the caller. Every pipeline with
    // a project consumer still needs an immutable snapshot for all stages.
    let policy = platform::detect_owned(SandboxConfig::new(project.to_owned()), ledger).unwrap();
    let shell = Shell::new(policy)
        .with_spawn_ledger(ledger.clone())
        .with_default_cwd(project.to_owned());
    let before = ledger.child_stats().registered;
    let emit = r#"argv ["./bin/check tool.exe","--project-pipe","produce"]"#;
    let last = |program| json!({"cwd":"試験","command":format!(r#"{emit} | sort | argv ["./{program}","--project-pipe","fail"]"#)});
    let refused = |result| {
        assert!(
            matches!(result, Err(tools::ToolError::SpawnFailed { .. })),
            "{result:?}"
        );
    };
    let second = cwd.join("second.exe");
    refused(shell.execute(last("second.exe")).await);
    fs::copy(cwd.join("bin/check tool.exe"), &second).unwrap();
    refused(shell.execute(last("Second.exe")).await);
    let alias = cwd.join("alias.exe");
    fs::hard_link(&second, &alias).unwrap();
    refused(shell.execute(last("second.exe")).await);
    fs::remove_file(alias).unwrap();
    let stream = cwd.join("second.exe:extra");
    fs::write(&stream, b"other").unwrap();
    refused(shell.execute(last("second.exe")).await);
    fs::remove_file(stream).unwrap();
    let mut interactive = last("second.exe");
    interactive["interactive"] = json!(true);
    assert!(shell.execute(interactive).await.is_err());
    assert_eq!(ledger.child_stats().registered, before);

    let start = r#"type example.txt | argv ["./bin/check tool.exe","--project-pipe","start","a|b & c","", "%PATH%"]"#;
    let middle = r#"argv ["./second.exe","--project-pipe","middle"]"#;
    let end = r#"argv ["./bin/check tool.exe","--project-pipe","end"]"#;
    let success = shell
        .execute(json!({"cwd":"試験","command":format!("{start} | {middle} | {end}")}))
        .await
        .unwrap();
    assert!(
        !success.is_error && success.content.contains("project-pipeline-ok"),
        "{}",
        success.content
    );
    let failure = shell.execute(last("second.exe")).await.unwrap();
    assert!(
        failure.is_error && failure.content.contains("exit_code: 19"),
        "{}",
        failure.content
    );

    let wait = r#"argv ["./bin/check tool.exe","--project-pipe","wait"]"#;
    let job = shell.execute(json!({
        "command":format!("{wait} | {middle} | {end}"), "cwd":"試験","yield_ms":0,"timeout_ms":30000,
    })).await.unwrap();
    let id = &job.detail.as_ref().unwrap()["shell_job"]["job_id"];
    let ready = shell.execute(json!({"action":"poll","job_id":id,"return_on":"output","cursor":0,"max_wait_ms":15000})).await.unwrap();
    assert!(
        ready.content.contains("pipeline-ready"),
        "{}",
        ready.content
    );
    let stopped = shell
        .execute(json!({"action":"stop","job_id":id,"yield_ms":15000}))
        .await
        .unwrap();
    assert_eq!(stopped.detail.unwrap()["shell_job"]["status"], "cancelled");
    shell.drain_shell_jobs("").await.unwrap();
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (before + 3, before + 3, 0)
    );
    assert_eq!(fs::read(cwd.join("example.txt")).unwrap(), b"original");
    assert!(!cwd.join("escaped").exists());
    fs::remove_file(second).unwrap();
}
