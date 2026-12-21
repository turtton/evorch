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
}
