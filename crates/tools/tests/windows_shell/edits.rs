use super::*;
use sandbox::{LivePaths, PathAccess, SandboxBoundary};
use std::{fs, path::Path, time::Instant};

pub(super) async fn supervised_shell_edits(project: &Path, ledger: &SpawnLedger) {
    let dir = project.join("編集");
    fs::create_dir(&dir).unwrap();
    let notes = dir.join("notes.txt");
    let other = dir.join("other.csv");
    fs::write(&notes, b"original\r\n").unwrap();
    fs::write(&other, b"1,2\r\n").unwrap();
    let extra = tempfile::tempdir().unwrap();
    let external = extra.path().canonicalize().unwrap();
    fs::write(external.join("notes.txt"), "read only").unwrap();
    let paths = LivePaths::new(vec![external.clone()]);
    let boundary = SandboxBoundary::new(project.into()).with_allowed(paths, PathAccess::ReadWrite);
    let policy = platform::detect_owned(SandboxConfig::from_boundary(boundary), ledger).unwrap();
    let shell = Shell::new(policy)
        .with_default_cwd(project.into())
        .with_spawn_ledger(ledger.clone());

    let before = Instant::now();
    let result = shell
        .execute(json!({"command":"type notes.txt","cwd":"編集"}))
        .await
        .unwrap();
    assert!(
        !result.is_error && result.content.contains("original"),
        "{}",
        result.content
    );
    eprintln!(
        "Isolated read and unchanged snapshot: {:?}",
        before.elapsed()
    );
    for interactive in [false, true] {
        let before = Instant::now();
        let result = shell
            .execute(json!({
                "command":"echo changed>>notes.txt", "cwd":"編集", "interactive":interactive,
                "timeout_ms":30000
            }))
            .await
            .unwrap();
        assert!(!result.is_error, "{}", result.content);
        eprintln!(
            "Isolated text append and commit, ConPTY={interactive}: {:?}",
            before.elapsed()
        );
        let text = if interactive {
            "original\r\nchanged\r\nchanged\r\n"
        } else {
            "original\r\nchanged\r\n"
        };
        assert_eq!(fs::read_to_string(&notes).unwrap(), text);
    }
    let output = dir.join("追加 notes.txt");
    for interactive in [false, true] {
        let result = shell
            .execute(json!({
                "command":r#"echo created>"追加 notes.txt""#,"cwd":"編集","interactive":interactive
            }))
            .await
            .unwrap();
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(fs::read(&output).unwrap(), b"created\r\n");
        fs::remove_file(&output).unwrap();
    }
    let source = dir.join("example.rs");
    fs::write(&source, "// old\r\n").unwrap();
    for interactive in [false, true] {
        let before = Instant::now();
        let result = shell
            .execute(json!({
                "command":"echo // changed>>example.rs&&echo x,y>>other.csv", "cwd":"編集",
                "interactive": interactive, "timeout_ms":30000
            }))
            .await
            .unwrap();
        assert!(!result.is_error, "{}", result.content);
        eprintln!(
            "Isolated two-file commit, ConPTY={interactive}: {:?}",
            before.elapsed()
        );
        let count = if interactive { 2 } else { 1 };
        assert_eq!(
            fs::read_to_string(&source).unwrap(),
            format!("// old\r\n{}", "// changed\r\n".repeat(count))
        );
        assert_eq!(
            fs::read_to_string(&other).unwrap(),
            format!("1,2\r\n{}", "x,y\r\n".repeat(count))
        );
    }
    let expected = fs::read(&notes).unwrap();
    let original = fs::read(&source).unwrap();
    let result = shell
        .execute(json!({
            "command":"echo partial>notes.txt&&echo partial>example.rs&exit /b 7", "cwd":"編集"
        }))
        .await
        .unwrap();
    assert!(result.is_error);
    assert_eq!(fs::read(&notes).unwrap(), expected);
    assert_eq!(fs::read(&source).unwrap(), original);
    let result = shell
        .execute(json!({
            "command":"echo denied>>notes.txt", "cwd":external
        }))
        .await
        .unwrap();
    assert!(result.is_error, "{}", result.content);
    assert_eq!(fs::read(external.join("notes.txt")).unwrap(), b"read only");

    for action in ["stop", "conflict"] {
        let result = shell
            .execute(json!({
                "command":"echo transient>example.rs&&echo transient>notes.txt&&echo pending&&set /p value=",
                "cwd":"編集", "yield_ms":0,"timeout_ms":30000
            }))
            .await
            .unwrap();
        let id = &result.detail.as_ref().unwrap()["shell_job"]["job_id"];
        let ready = shell
            .execute(json!({
                "action":"poll","job_id":id,"return_on":"output","cursor":0,"max_wait_ms":15000
            }))
            .await
            .unwrap();
        assert!(ready.content.contains("pending"), "{}", ready.content);
        assert_eq!(fs::read(&notes).unwrap(), expected);
        if action == "stop" {
            let stopped = shell
                .execute(json!({
                    "action":"stop", "job_id":id, "yield_ms":15000
                }))
                .await
                .unwrap();
            assert_eq!(
                stopped.detail.as_ref().unwrap()["shell_job"]["status"],
                "cancelled"
            );
            assert_eq!(fs::read(&notes).unwrap(), expected);
        } else {
            fs::write(&notes, "host edit").unwrap();
            shell
                .execute(json!({
                    "action":"stdin", "job_id":id, "input":"done\r\n", "yield_ms":0
                }))
                .await
                .unwrap();
            let done = shell
                .execute(json!({
                    "action":"poll", "job_id":id, "cursor":0, "max_wait_ms":15000
                }))
                .await
                .unwrap();
            assert!(
                done.is_error && done.content.contains("project file changed"),
                "{}",
                done.content
            );
            assert_eq!(fs::read(&notes).unwrap(), b"host edit");
        }
        assert_eq!(fs::read(&source).unwrap(), original);
    }
    shell.drain_shell_jobs("").await.unwrap();
}
