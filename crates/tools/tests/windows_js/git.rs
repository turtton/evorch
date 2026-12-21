//! Keep the complete Git oracle suite in windows-security. This smaller
//! fixture proves that the installed application can use that same worker.
use sandbox::{
    LivePaths, PathAccess, SandboxBoundary, SandboxConfig, SpawnLedger, exec::ProcessSpec, platform,
};
use serde_json::json;
use std::{fs, path::Path, process::Command, time::Instant};
use tools::{GitDiff, Tool, ToolError};

const CASE: &str = "git::packaged_worker_reports_unstaged_changes";

fn seed(workspace: &Path) {
    // Only Git for Windows and fixture-controlled input, before any
    // untrusted metadata or executables have been placed in the project.
    let git = std::path::PathBuf::from(std::env::var_os("ProgramFiles").unwrap())
        .join(r"Git\cmd\git.exe");
    windows_security::validate_installation(&git).unwrap();
    let pinned =
        windows_security::installation::Directory::pin(&workspace.canonicalize().unwrap()).unwrap();
    let workspace = pinned.dos_path().unwrap();
    for args in [
        &["init", "--template="][..],
        &["config", "core.autocrlf", "true"],
        &["config", "core.filemode", "false"],
        &["add", "--", "sibling.txt", "下"],
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-q",
            "-m",
            "initial",
        ],
        &["worktree", "add", "-q", "-b", "linked", "tree 日本語"],
        &["add", "--", "staged.txt"],
    ] {
        let mut cmd = Command::new(&git);
        for (key, _) in std::env::vars_os() {
            if key
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("GIT_")
            {
                cmd.env_remove(key);
            }
        }
        let output = cmd
            .current_dir(workspace)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", workspace.join("empty"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?} {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn check_installation() {
    let current = std::env::current_exe().unwrap();
    let temp = tempfile::tempdir_in(current.parent().unwrap()).unwrap();
    let harness = temp.path().join("harness.exe");
    fs::copy(&current, &harness).unwrap();
    let worker = temp.path().join("evorch-git-worker.exe");
    let rejected = |exe: &Path, reason: &str| {
        let mut cmd = Command::new(exe);
        cmd.args(["--exact", CASE, "--nocapture"])
            .env("EVORCH_TEST_GIT_REFUSAL", reason);
        if reason == "cannot override" {
            cmd.env(
                "EVORCH_GIT_WORKER",
                current.with_file_name("evorch-git-worker.exe"),
            );
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    };
    rejected(&harness, "missing");
    fs::write(&worker, b"other build").unwrap();
    rejected(&harness, "does not match");
    rejected(&current, "cannot override");
}

#[tokio::test]
async fn packaged_worker_reports_unstaged_changes() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("work 日本語");
    let sub = workspace.join("下");
    fs::create_dir_all(&sub).unwrap();
    let ledger = SpawnLedger::new();
    let policy = platform::detect_owned(SandboxConfig::new(workspace.clone()), &ledger).unwrap();
    let tool = GitDiff::new(policy).with_spawn_ledger(ledger.clone());
    assert!(matches!(
        tool.execute(json!({})).await,
        Err(ToolError::NotAGitRepository { .. })
    ));
    fs::write(workspace.join("sibling.txt"), "sibling\r\n").unwrap();
    fs::write(sub.join("項目 1.txt"), "initial\r\n").unwrap();
    fs::write(workspace.join("staged.txt"), "staged-only\r\n").unwrap();
    seed(&workspace);
    let refusal = std::env::var("EVORCH_TEST_GIT_REFUSAL").ok().or_else(|| {
        if option_env!("EVORCH_WINDOWS_GIT_SHA256").is_some() {
            return None;
        }
        assert!(std::env::var_os("EVORCH_TEST_JS_REQUIRED").is_none());
        Some("no packaged".into())
    });
    if let Some(reason) = refusal {
        let Err(ToolError::SpawnFailed { detail, .. }) = tool.execute(json!({})).await else {
            panic!("worker should have failed authentication: {reason}");
        };
        assert!(reason == "missing" || detail.contains(&reason), "{detail}");
        assert_eq!(ledger.child_stats().registered, 0);
        ledger.join_workers().await.unwrap();
        return;
    }
    assert_eq!(tool.execute(json!({})).await.unwrap().content, "");
    let linked = workspace.join("tree 日本語").join("下");
    fs::write(linked.join("項目 1.txt"), "secondary\r\n").unwrap();
    let diff = tool
        .execute(json!({"cwd":linked, "path":"項目 1.txt"}))
        .await
        .unwrap()
        .content;
    assert!(diff.contains("+secondary\n"), "{diff}");
    assert!(!diff.contains("tree 日本語"));
    separate_project(&workspace).await;
    fs::write(workspace.join("sibling.txt"), "elsewhere\r\n").unwrap();
    fs::write(sub.join("項目 1.txt"), "after\r\n").unwrap();
    fs::write(workspace.join("evorch-git-worker.exe"), "shadow").unwrap();
    // The two unfiltered requests must still register just one process
    // each, even if a Cargo build leaves hard links under target.
    let target = workspace.join("target");
    fs::create_dir(&target).unwrap();
    let built = root.path().join("artifact");
    fs::write(&built, "not a source file").unwrap();
    fs::hard_link(&built, target.join("artifact")).unwrap();
    let git = workspace.join(".git");
    let index = fs::read(git.join("index")).unwrap();
    let start = Instant::now();
    for (request, nested, sibling) in [
        (json!({}), true, true),
        (json!({"cwd":sub}), true, true),
        (json!({"cwd":"下","path":"項目 1.txt"}), true, false),
        (json!({"cwd":"下","path":"../sibling.txt"}), false, true),
        (json!({"path":"下/項目 1.txt"}), true, false),
    ] {
        let output = tool.execute(request).await.unwrap().content;
        assert_eq!(output.contains("+after\n"), nested, "{output}");
        assert_eq!(output.contains("+elsewhere\n"), sibling, "{output}");
        assert!(!output.contains("staged-only"));
    }
    eprintln!("Packaged Git, five requests: {:?}", start.elapsed());
    assert_eq!(fs::read(git.join("index")).unwrap(), index);
    assert!(!git.join("index.lock").exists());
    let count = ledger.child_stats().registered;
    assert_eq!(count, 7);
    for request in [
        json!({"cwd":".."}),
        json!({"cwd":".git"}),
        json!({"cwd":".GiT/../下"}),
        json!({"cwd":git.join("objects")}),
        json!({"path":"../outside"}),
        json!({"path":":(top)sibling.txt"}),
        json!({"path":"stream:private"}),
        json!({"path":".git/HEAD"}),
    ] {
        assert!(tool.execute(request).await.is_err());
    }
    assert_eq!(count, ledger.child_stats().registered);
    fs::rename(&git, workspace.join("detached")).unwrap();
    fs::write(&git, "gitdir: detached\n").unwrap();
    assert!(tool.execute(json!({})).await.is_err());
    ledger.close_fence();
    assert!(tool.execute(json!({})).await.is_err());
    ledger.join_workers().await.unwrap();
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (count, count, 0)
    );
    check_installation();
}

// Open the secondary as the entire project. Its parent is not a grant.
async fn separate_project(primary: &Path) {
    let project = primary.join("tree 日本語");
    let git = primary.join(".git").canonicalize().unwrap();
    let paths = LivePaths::default();
    let boundary =
        SandboxBoundary::new(project.clone()).with_allowed(paths.clone(), PathAccess::ReadOnly);
    let ledger = SpawnLedger::new();
    let policy = platform::detect_owned(SandboxConfig::from_boundary(boundary), &ledger).unwrap();
    let tool = GitDiff::new(policy.clone()).with_spawn_ledger(ledger.clone());
    for roots in [vec![], vec![primary.join("下").canonicalize().unwrap()]] {
        paths.set(roots);
        let Err(ToolError::SpawnFailed { detail, .. }) = tool.execute(json!({})).await else {
            panic!("a worktree pointer cannot grant access");
        };
        assert!(detail.contains("read access"), "{detail}");
    }
    paths.set(vec![git.clone()]);
    let pending = policy
        .prepare_process(ProcessSpec::GitDiff {
            cwd: ".".into(),
            path: None,
        })
        .unwrap();
    paths.set(Vec::new());
    paths.set(vec![git.clone()]);
    let (_stop, cancel) = tokio::sync::watch::channel(false);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    assert!(
        matches!(pending.spawn_until(Some(ledger.clone()), &cancel, deadline).await,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied)
    );
    let marker = fs::read_to_string(project.join(".git")).unwrap();
    let admin = Path::new(marker.trim_end().strip_prefix("gitdir: ").unwrap());
    let back = admin.join("gitdir");
    let original = fs::read(&back).unwrap();
    fs::write(&back, "C:/somewhere/else/.git\n").unwrap();
    assert!(tool.execute(json!({})).await.is_err());
    fs::write(&back, original).unwrap();
    assert_eq!(ledger.child_stats().registered, 0);
    let index = fs::read(admin.join("index")).unwrap();
    let output = tool
        .execute(json!({"cwd":"下","path":"項目 1.txt"}))
        .await
        .unwrap();
    assert!(
        output.content.contains("+secondary\n"),
        "{}",
        output.content
    );
    super::configure_shell_handles();
    let shell = tools::tools::Shell::new(policy)
        .with_spawn_ledger(ledger.clone())
        .with_default_cwd(project);
    // Grant the primary repository instead of just its metadata.
    paths.set(vec![primary.canonicalize().unwrap()]);
    let queries = [
        ("git branch --show-current", "linked"),
        ("git log -1 --oneline", "initial"),
        ("git log -1 --format=%s", "initial"),
        (r#"git show "HEAD:下/項目 1.txt""#, "initial"),
        ("git diff --cached", ""),
        ("git diff --name-status", "M\t"),
        ("git diff HEAD --name-only", "1.txt"),
        ("git status --porcelain", " M "),
    ];
    // One GitDiff above, then one worker for each shell invocation.
    let workers = 1 + queries.len() as u64;
    for (cmd, expected) in queries {
        let out = shell.execute(json!({"command":cmd})).await.unwrap();
        assert!(
            !out.is_error
                && if expected.is_empty() {
                    out.content == "exit_code: 0\n"
                } else {
                    out.content.contains(expected)
                },
            "{cmd}: {}",
            out.content
        );
    }
    paths.set(vec![]);
    assert!(tool.execute(json!({})).await.is_err());
    assert_eq!(fs::read(admin.join("index")).unwrap(), index);
    assert!(!admin.join("index.lock").exists());
    ledger.join_workers().await.unwrap();
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (workers, workers, 0)
    );
}
