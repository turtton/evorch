//! Run the exact single-command utilities staged for the Windows package.
//! Every invocation must retire under the existing isolated launcher.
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
    let pipeline = |stages: &[&[&str]]| {
        stages
            .iter()
            .map(|args| format!("argv {}", json!(args)))
            .collect::<Vec<_>>()
            .join(" | ")
    };
    // Each installed program has a positive execution check. Register
    // failures independently so one broken image identifies its pipeline.
    let csv = pipeline(&[
        &["@cat", "rows.csv"],
        &["@cut", "-d,", "-f1"],
        &["@sort"],
        &["@uniq"],
    ]);
    let lines = pipeline(&[
        &["@head", "-n", "2", "rows.csv"],
        &["@tail", "-n", "1"],
        &["@tr", "a-z", "A-Z"],
        &["@nl", "-ba", "-w", "1"],
    ]);
    let encoded = pipeline(&[
        &["@printf", r"ABCD\n"],
        &["@base64"],
        &["@fold", "-w", "4"],
        &["@tac"],
    ]);
    let digest = pipeline(&[
        &["@seq", "3"],
        &["@paste", "-s", "-d,"],
        &["@od", "-A", "n", "-t", "x1"],
        &["@sha256sum"],
    ]);
    // The nested working directory is workspace/source. Wait for EOF
    // before reading the file from the job's own scratch directory.
    let scratch = pipeline(&[
        &["@truncate", "-s", "7", "../../scratch/positive"],
        &[
            "@lua",
            "-e",
            r#"assert(io.read("*a")==""); local f=assert(io.open(os.getenv("EVORCH_SCRATCH").."/positive","rb")); print(f:seek("end")); f:close()"#,
        ],
    ]);
    let read = json!(["@cat", outside]);
    let cases = [
        (csv, Some("exit_code: 0\napple\npear\n")),
        (
            r#"type rows.csv | argv ["@wc","-l"]"#.to_owned(),
            Some("exit_code: 0\n3\n"),
        ),
        (lines, Some("exit_code: 0\n1\tAPPLE,1\n")),
        (encoded, Some("exit_code: 0\nRAo=\nQUJD\n")),
        (
            digest,
            Some(
                "exit_code: 0\n8deeb1da86c96aaff3db41fa886b744d3971f1096aa5846bd6bf65103098bb87  -\n",
            ),
        ),
        (scratch, Some("exit_code: 0\n7\n")),
        (format!("argv {read}"), None),
        (r#"argv ["@truncate","-s","0","rows.csv"]"#.to_owned(), None),
    ];
    let jobs = cases.len() as u64;
    // The scratch check reads the new file with the packaged Lua binary.
    // Keep that installation reserved through join_workers().
    let _lua = super::LUA_INSTALLATION.lock().await;
    let start = Instant::now();
    let mut failures = Vec::new();
    for (command, expected) in cases {
        let before = ledger.child_stats();
        let result = shell
            .execute(json!({"command":command, "timeout_ms":30000}))
            .await
            .unwrap();
        if let Some(expected) = expected {
            if result.is_error || result.content.replace("\r\n", "\n") != expected {
                failures.push(format!(
                    "{command} returned {:?}, expected {expected:?}",
                    result.content
                ));
            }
        } else {
            if !result.is_error || result.content.lines().next() != Some("exit_code: 1") {
                failures.push(format!(
                    "{command} expected exit code 1, got {:?}",
                    result.content
                ));
            }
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
        (jobs, jobs, 0)
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    eprintln!(
        "Isolated coreutils pipelines and refusals took {:?}",
        start.elapsed()
    );
}
