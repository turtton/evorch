//! The same checker protocol as Unix, with a private read-only loader cwd.
use config::CommentCheckerConfig;
use sandbox::{ChildKind, PlannedSandbox, SandboxConfig, SpawnLedger};
use std::{fs, io, sync::Arc, time::Duration};
use tokio::time::timeout;
use tools::post_edit::{
    CommentChecker, PostEditHook, PostEditInput, PostEditOutcome, UnavailableReason,
};

#[tokio::test]
async fn checker_receives_only_stdin_and_all_exits_stay_owned() {
    let root = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
    let project = root.path().join("作業");
    let install = root.path().join("tools home");
    windows_security::create_private(&project).unwrap();
    windows_security::create_private(&install).unwrap();
    let path = project.join("例.rs");
    fs::write(&path, "private project marker").unwrap();
    fs::write(project.join("version.dll"), "invalid project library").unwrap();
    let exe = install.join("検査.exe");
    let source = env!("CARGO_BIN_EXE_comment-checker-test-fixture");
    io::copy(
        &mut fs::File::open(source).unwrap(),
        &mut fs::File::create_new(&exe).unwrap(),
    )
    .unwrap();
    let ledger = SpawnLedger::new();
    let policy = Arc::new(PlannedSandbox::new(
        SandboxConfig::new(project.clone()),
        ledger.clone(),
    ));
    policy.initialize().unwrap();
    let config = |prompt: &str, timeout_ms| CommentCheckerConfig {
        enabled: true,
        binary: exe.to_str().unwrap().to_owned(),
        prompt: Some(prompt.into()),
        timeout_ms,
    };
    let checker = |mode: &str, budget| {
        let hook = CommentChecker::resolve_with_roots(
            policy.clone(),
            &config(mode, budget),
            std::slice::from_ref(&project),
        )
        .expect("valid private standalone checker");
        hook.set_spawn_ledger(ledger.clone());
        Arc::new(hook)
    };
    let input = PostEditInput {
        tool_name: "Write",
        file_path: path.clone(),
        content: Some(format!("// 確認\n{}", "x".repeat(512 * 1024))),
        old_string: None,
        new_string: None,
        edits: None,
    };
    let pass = checker("lpac-pass", 20_000);
    assert_eq!(pass.check(&input).await, PostEditOutcome::Pass);
    let warn = checker("lpac-警告 \"text\"", 20_000);
    let outcome = warn.check(&input).await;
    let PostEditOutcome::Protected {
        outcome,
        replacements,
        ..
    } = outcome
    else {
        panic!("expected a protected warning")
    };
    assert_eq!(replacements, 1);
    let PostEditOutcome::Warning { message } = *outcome else {
        panic!("expected a warning")
    };
    assert!(message.contains("確認") && !message.contains("abcdefghijklmnopqrstuvwxyz"));
    let slow = checker("lpac-slow", 1000);
    assert!(matches!(
        slow.check(&input).await,
        PostEditOutcome::Unavailable {
            reason: UnavailableReason::Timeout,
            ..
        }
    ));
    let mut activity = ledger.watch_children();
    let cancel = checker("lpac-slow", 20_000);
    let task = tokio::spawn({
        let input = input.clone();
        let cancel = cancel.clone();
        async move { cancel.check(&input).await }
    });
    timeout(Duration::from_secs(20), activity.wait_for(|s| s.live == 1))
        .await
        .unwrap()
        .unwrap();
    let active = ledger.children();
    assert_eq!(active[0].kind, ChildKind::SandboxSession);
    assert_eq!(active[0].label.as_deref(), Some("comment-checker"));
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    timeout(Duration::from_secs(15), cancel.drain())
        .await
        .unwrap();
    assert_eq!(activity.borrow().live, 0);
    let registered = ledger.child_stats().registered;
    // A launch timeout can also expire before registration.
    assert!((3..=4).contains(&registered));
    assert_eq!(ledger.child_stats().reaped, registered);
    assert_eq!(ledger.child_stats().unconfirmed, 0);
    // Resolve-time and launch-time checks cover different races.
    assert!(
        CommentChecker::resolve_with_roots(
            policy.clone(),
            &config("lpac-pass", 20_000),
            std::slice::from_ref(&install)
        )
        .is_none()
    );
    let hard_link = project.join("alias.exe");
    fs::hard_link(&exe, &hard_link).unwrap();
    assert!(matches!(
        pass.check(&input).await,
        PostEditOutcome::Unavailable {
            reason: UnavailableReason::SpawnFailed,
            ..
        }
    ));
    fs::remove_file(hard_link).unwrap();
    fs::remove_file(&exe).unwrap();
    assert!(matches!(
        pass.check(&input).await,
        PostEditOutcome::Unavailable {
            reason: UnavailableReason::SpawnFailed,
            ..
        }
    ));
    assert_eq!(ledger.child_stats().registered, registered);
    assert_eq!(fs::read_to_string(path).unwrap(), "private project marker");
    ledger.close_fence();
    ledger.join_workers().await.unwrap();
    root.close().unwrap();
}
