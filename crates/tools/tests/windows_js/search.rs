//! Exercise the bundled executables through the same shell and Job as the Core.
use sandbox::{SandboxConfig, SpawnLedger, platform};
use serde_json::json;
use std::{fs, process::Command, time::Instant};
use tools::{Tool, ToolError, tools::Shell};

fn reject_alternate_images() {
    let current = std::env::current_exe().unwrap();
    let temp = tempfile::tempdir_in(current.parent().unwrap()).unwrap();
    let harness = temp.path().join("harness.exe");
    fs::copy(&current, &harness).unwrap();
    let folder = temp.path().join("search");
    fs::create_dir(&folder).unwrap();
    let rejected = |reason| {
        let out = Command::new(&harness)
            .args([
                "--exact",
                "search::packaged_search_uses_only_the_verified_images",
                "--nocapture",
            ])
            .env("EVORCH_TEST_SEARCH_REFUSAL", reason)
            .output()
            .unwrap();
        assert!(
            out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    rejected("missing");
    let mut wrong = fs::read(current.with_file_name("search").join("rg.exe")).unwrap();
    *wrong.last_mut().unwrap() ^= 1;
    fs::write(folder.join("rg.exe"), wrong).unwrap();
    rejected("does not match");
}

#[tokio::test]
async fn packaged_search_uses_only_the_verified_images() {
    if std::env::var_os("EVORCH_TEST_JS_REQUIRED").is_none() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    super::configure_shell_handles();
    let project = root.path().join("project 日本語");
    let cwd = project.join("sub");
    fs::create_dir_all(&cwd).unwrap();
    for name in ["rg.exe", "fd.exe", "bin-0", "bin-1", "search", "source"] {
        fs::write(project.join(name), "shadow").unwrap();
    }
    fs::write(cwd.join("needle 項目.txt"), "first\nmatching-line\n").unwrap();
    fs::write(cwd.join("other.txt"), "other").unwrap();
    let ledger = SpawnLedger::new();
    let policy = platform::detect_owned(SandboxConfig::new(project.clone()), &ledger).unwrap();
    let shell = Shell::new(policy)
        .with_spawn_ledger(ledger.clone())
        .with_default_cwd(project.clone());
    if let Ok(reason) = std::env::var("EVORCH_TEST_SEARCH_REFUSAL") {
        let result = shell.execute(json!({"command":"rg matching-line"})).await;
        let Err(ToolError::SpawnFailed { detail, .. }) = result else {
            panic!("expected {reason}: {result:?}");
        };
        assert!(reason == "missing" || detail.contains(&reason), "{detail}");
        assert_eq!(ledger.child_stats().registered, 0);
        ledger.join_workers().await.unwrap();
        return;
    }
    let start = Instant::now();
    for (cmd, expected) in [
        ("rg -n matching-line", "2:matching-line"),
        ("rg --files -g *needle*", "needle 項目.txt"),
        ("fd -e txt | rg needle - | rg txt -", "needle 項目.txt"),
    ] {
        let result = shell.execute(json!({"command":cmd})).await.unwrap();
        assert!(
            !result.is_error
                && result.content.contains(expected)
                && !result.content.contains("other.txt"),
            "{cmd}: {}",
            result.content
        );
    }
    let notes = cwd.join("notes.txt");
    fs::write(&notes, "original").unwrap();
    fs::copy(
        env!("CARGO_BIN_EXE_comment-checker-test-fixture"),
        cwd.join("producer.exe"),
    )
    .unwrap();
    let result = shell
        .execute(json!({
            "command": r".\producer.exe --publish-search | rg published -",
            "cwd":"sub"
        }))
        .await
        .unwrap();
    assert!(
        !result.is_error && result.content.contains("published"),
        "{}",
        result.content
    );
    assert_eq!(fs::read_to_string(notes).unwrap(), "updated");
    // Scope belongs to the producer. A project command piped to rg
    // must still validate its entire workspace before executing.
    fs::create_dir(project.join(".git")).unwrap();
    fs::write(cwd.join(".gitignore"), "omitted.txt\n").unwrap();
    fs::write(cwd.join("omitted.txt"), "ignored").unwrap();
    let search = || shell.execute(json!({"command":"rg --files", "cwd":"sub"}));
    let initial = search().await.unwrap();
    assert!(
        !initial.is_error
            && initial.content.contains("needle 項目.txt")
            && !initial.content.contains("omitted.txt"),
        "{}",
        initial.content
    );
    // The explicit override should include ignored files in the scoped
    // snapshot. They must not be discarded by the copy itself.
    let all = shell
        .execute(json!({"command":"rg --no-ignore --files", "cwd":"sub"}))
        .await
        .unwrap();
    assert!(
        !all.is_error && all.content.contains("omitted.txt"),
        "{}",
        all.content
    );
    fs::hard_link(project.join("source"), project.join("alias")).unwrap();
    let scoped = search().await.unwrap();
    assert!(
        !scoped.is_error
            && scoped.content.contains("needle 項目.txt")
            && !scoped.content.contains("omitted.txt"),
        "{}",
        scoped.content
    );
    let found = shell
        .execute(json!({"command":"fd -e txt | rg needle -", "cwd":"sub"}))
        .await
        .unwrap();
    assert!(
        !found.is_error && found.content.contains("needle 項目.txt"),
        "{}",
        found.content
    );
    let before = ledger.child_stats().registered;
    for command in [
        r".\producer.exe --publish-search | rg published -",
        "type notes.txt | rg updated -",
    ] {
        assert!(matches!(
            shell.execute(json!({"command":command, "cwd":"sub"})).await,
            Err(ToolError::SpawnFailed { .. })
        ));
    }
    fs::hard_link(cwd.join("notes.txt"), cwd.join("alias")).unwrap();
    assert!(matches!(search().await, Err(ToolError::SpawnFailed { .. })));
    assert_eq!(ledger.child_stats().registered, before);
    shell.drain_shell_jobs("").await.unwrap();
    ledger.join_workers().await.unwrap();
    let stats = ledger.child_stats();
    assert!(stats.registered >= 4);
    assert_eq!((stats.reaped, stats.unconfirmed), (stats.registered, 0));
    eprintln!(
        "Packaged Windows searches and pipeline edit: {:?}",
        start.elapsed()
    );
    reject_alternate_images();
}
