//! The same portable program can occupy four independently staged
//! pipeline slots. No host shell, PATH entries or child processes.
use sandbox::{SandboxConfig, SpawnLedger, platform};
use serde_json::json;
use std::{fs, time::Instant};
use tools::{Tool, tools::Shell};

#[tokio::test]
async fn packaged_coreutils_process_files_and_stdin_in_isolation() {
    if std::env::var_os("EVORCH_TEST_JS_REQUIRED").is_none() {
        return;
    }
    super::configure_shell_handles();
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("working tree");
    let outside = root.path().join("outside.txt");
    fs::create_dir(&project).unwrap();
    fs::write(&outside, b"private-sentinel").unwrap();
    let input = project.join("rows.csv");
    let data = b"pear,3\napple,1\npear,2\n";
    fs::write(&input, data).unwrap();
    let ledger = SpawnLedger::new();
    let policy = platform::detect_owned(SandboxConfig::new(project.clone()), &ledger).unwrap();
    let shell = Shell::new(policy)
        .with_spawn_ledger(ledger.clone())
        .with_default_cwd(project);
    let pipeline = concat!(
        r#"argv ["@coreutils","cat","rows.csv"] | "#,
        r#"argv ["@coreutils","cut","-d,","-f1"] | "#,
        r#"argv ["@coreutils","sort"] | argv ["@coreutils","uniq"]"#
    );
    let read = json!(["@coreutils", "cat", outside]);
    let start = Instant::now();
    for (command, expected) in [
        (pipeline.to_owned(), Some("exit_code: 0\napple\npear\n")),
        (
            r#"type rows.csv | argv ["@coreutils","wc","-l"]"#.to_owned(),
            Some("exit_code: 0\n3\n"),
        ),
        (format!("argv {read}"), None),
        (
            r#"argv ["@coreutils","truncate","-s","0","rows.csv"]"#.to_owned(),
            None,
        ),
    ] {
        let before = ledger.child_stats();
        let result = shell
            .execute(json!({"command":command, "timeout_ms":30000}))
            .await
            .unwrap();
        if let Some(expected) = expected {
            assert!(!result.is_error, "{}", result.content);
            assert_eq!(result.content.replace("\r\n", "\n"), expected);
        } else {
            assert!(result.is_error);
            assert_eq!(result.content.lines().next(), Some("exit_code: 1"));
            assert!(!result.content.contains("private-sentinel"));
        }
        assert_eq!(fs::read(&input).unwrap(), data);
        assert_eq!(fs::read(&outside).unwrap(), b"private-sentinel");
        let after = ledger.child_stats();
        assert_eq!(after.registered, before.registered + 1);
        assert_eq!(after.reaped, before.reaped + 1);
        assert_eq!(after.unconfirmed, 0);
    }
    shell.drain_shell_jobs("").await.unwrap();
    ledger.join_workers().await.unwrap();
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (4, 4, 0)
    );
    eprintln!(
        "Isolated coreutils pipelines and refusals took {:?}",
        start.elapsed()
    );
}
