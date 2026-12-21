use super::*;
use sandbox::{LivePaths, PathAccess, SandboxBoundary, ThreadReadDirectory};
use std::{fs, path::Path};

pub(super) async fn selected_subtree_only(project: &Path, ledger: &SpawnLedger) {
    let allowed = tempfile::tempdir().unwrap();
    let root = allowed.path().canonicalize().unwrap();
    let selected = root.join("追加 資料");
    fs::create_dir(&selected).unwrap();
    fs::write(selected.join("input.txt"), "shared-input").unwrap();
    fs::write(allowed.path().join("other.txt"), "sibling-secret").unwrap();
    let attachment = tempfile::tempdir().unwrap();
    fs::write(attachment.path().join("attached.txt"), "thread-input").unwrap();
    let paths = LivePaths::default();
    let boundary = SandboxBoundary::new(project.to_owned())
        .with_allowed(paths.clone(), PathAccess::ReadWrite)
        .with_thread_read_directory(ThreadReadDirectory::capture(attachment.path()).unwrap())
        .scratch_only_writes();
    let policy = platform::detect_owned(SandboxConfig::from_boundary(boundary), ledger).unwrap();
    let shell = Shell::new(policy)
        .with_default_cwd(project.into())
        .with_spawn_ledger(ledger.clone());
    let before = ledger.child_stats().registered;
    let read = json!({"command":"type input.txt | findstr shared", "cwd":selected});
    assert!(shell.execute(read.clone()).await.is_err());
    paths.set(vec![root]);
    for cwd in [&selected, attachment.path()] {
        for command in [
            r".\input.exe",
            r#"type input.txt | argv ["@read"]"#,
            r#"type input.txt | sort | argv ["./input.exe"]"#,
            "git diff",
            "git diff --cached",
            "git diff --staged",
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
            let attempt = json!({"command":command, "cwd":cwd});
            assert!(shell.execute(attempt).await.is_err());
        }
    }
    assert_eq!(ledger.child_stats().registered, before);
    let output = shell.execute(read.clone()).await.unwrap();
    assert!(
        !output.is_error && output.content.contains("shared-input"),
        "{}",
        output.content
    );
    for command in [r"type ..\other.txt", "echo changed>>input.txt"] {
        let output = shell
            .execute(json!({"command":command,"cwd":selected}))
            .await
            .unwrap();
        assert!(
            output.is_error && !output.content.contains("sibling-secret"),
            "{}",
            output.content
        );
    }
    assert_eq!(
        fs::read_to_string(selected.join("input.txt")).unwrap(),
        "shared-input"
    );
    paths.set(vec![]);
    assert!(shell.execute(read).await.is_err());
    let output = shell
        .execute(
            json!({"command":"type attached.txt","cwd":attachment.path().canonicalize().unwrap()}),
        )
        .await
        .unwrap();
    assert!(
        !output.is_error && output.content.contains("thread-input"),
        "{}",
        output.content
    );
    assert_eq!(ledger.child_stats().registered, before + 4);
}
