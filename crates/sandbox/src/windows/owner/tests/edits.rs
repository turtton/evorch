use super::*;
use crate::{LivePaths, PathAccess, SandboxBoundary, ledger::FenceState};
use std::{fs, path::Path};
use tokio::io::AsyncReadExt;

fn prepare(root: &Path, paths: &LivePaths, ledger: &SpawnLedger) -> IsolatedProcess {
    let boundary =
        SandboxBoundary::new(root.to_owned()).with_allowed(paths.clone(), PathAccess::ReadOnly);
    let sandbox =
        crate::platform::detect_owned(SandboxConfig::from_boundary(boundary), ledger).unwrap();
    let mut shell = plan(sandbox.as_ref());
    shell.command = windows_security::appcontainer::Invocation::parse(
        "echo changed>data.txt&&echo new>example.rs&&echo ready".into(),
    )
    .unwrap();
    shell
}

#[tokio::test]
async fn a_pending_edit_requires_live_setup_and_an_unchanged_host_file() {
    let _scenario = SCENARIOS.acquire().await.unwrap();
    for action in [
        "direct",
        "unattached",
        "stall",
        "drop",
        "kill",
        "cancel",
        "stop",
        "fence",
        "revoke",
        "race",
        "commit",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.txt");
        fs::write(&path, "original").unwrap();
        let source = dir.path().join("example.rs");
        fs::write(&source, "old").unwrap();
        let ledger = SpawnLedger::new();
        let paths = LivePaths::default();
        let (stop, cancel) = watch::channel(false);
        let shell = prepare(dir.path(), &paths, &ledger);
        let end = (action != "stall").then(|| Instant::now() + Duration::from_secs(30));
        let mut child = if action == "direct" {
            shell.spawn(Some(&ledger), cancel, end, true).await
        } else {
            shell
                .spawn_supervised(Some(&ledger), cancel, end, true)
                .await
        }
        .unwrap();
        let mut output = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(15),
            child.take_stdout().unwrap().read_to_end(&mut output),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"original");
        if action != "direct" {
            assert_eq!(output, b"ready\r\n", "{action}");
        }
        match action {
            "cancel" => {
                stop.send_replace(true);
            }
            "stop" => {
                assert_eq!(ledger.stop_all_children(), 1);
            }
            "kill" => child.kill().unwrap(),
            "fence" => ledger.close_fence(),
            "revoke" => paths.set(Vec::new()),
            "race" => fs::write(&path, "concurrent").unwrap(),
            "stall" => {
                // Keep both the receiver and the setup capability alive.
                tokio::time::timeout(Duration::from_secs(15), ledger.reap_all_children())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(child.edit_outcome(), Some(EditOutcome::TimedOut));
            }
            _ => {}
        }
        if action != "drop" {
            if !matches!(action, "unattached" | "stall") {
                child.acknowledge_setup();
            }
            let result = tokio::time::timeout(Duration::from_secs(15), child.wait())
                .await
                .unwrap();
            match action {
                "commit" => {
                    assert!(result.unwrap().success());
                    assert_eq!(child.edit_outcome(), Some(EditOutcome::Committed));
                    stop.send_replace(true);
                    assert!(child.kill_and_wait().await.unwrap().success());
                    assert_eq!(child.edit_outcome(), Some(EditOutcome::Committed));
                }
                "race" | "revoke" => assert!(result.is_err(), "{action}"),
                _ => assert!(!result.unwrap().success(), "{action}"),
            }
            assert!(child.retirement_confirmed());
        }
        drop(child);
        ledger.close_fence();
        tokio::time::timeout(Duration::from_secs(20), ledger.join_workers())
            .await
            .unwrap()
            .unwrap();
        assert!(ledger.children().is_empty());
        assert_eq!(ledger.child_stats().reaped, 1);
        assert_eq!(ledger.child_stats().unconfirmed, 0);
        let expected = match action {
            "race" => "concurrent",
            "commit" => "changed\r\n",
            _ => "original",
        };
        assert_eq!(fs::read_to_string(&path).unwrap(), expected, "{action}");
        assert_eq!(
            fs::read_to_string(&source).unwrap(),
            if action == "commit" { "new\r\n" } else { "old" },
            "{action}"
        );
    }
}

#[tokio::test]
async fn publication_decision_rejects_deadlines_and_closing_and_is_final() {
    let dir = tempfile::tempdir().unwrap();
    let staging = ScratchRoot::ephemeral().unwrap();
    let paths = LivePaths::default();
    let ledger = SpawnLedger::new();
    let plan = Request::Isolated(Box::new(prepare(dir.path(), &paths, &ledger)), true);
    let (permit, _sender) = Permit::request(&plan).unwrap();
    let Request::Isolated(shell, _) = plan else {
        unreachable!()
    };
    let mut session = Session::prepare(
        staging.parent(),
        &shell.workspace.root,
        shell.workspace.id,
        Path::new(""),
        shell.command,
        None,
        &mut || Ok(()),
    )
    .unwrap();
    let pipes = session.start().unwrap();
    let entry = ledger
        .admit()
        .unwrap()
        .register_pty_group(ChildKind::ShellJob, None, &pipes.group)
        .unwrap();
    session.retire().unwrap().cleanup.unwrap();
    let (stop, cancel) = watch::channel(false);
    let (done, _receipt) = oneshot::channel();
    let mut launch = Launch {
        ledger: ledger.clone(),
        cancel,
        deadline: Some(Instant::now()),
        ready: None,
        done,
        stop: Arc::default(),
        permit: None,
    };
    assert_eq!(
        permit.begin(&launch, &entry).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    launch.deadline = None;
    assert!(launch.stop.stop());
    assert!(permit.begin(&launch, &entry).is_err());
    launch.stop = Arc::default();
    stop.send_replace(true);
    assert!(permit.begin(&launch, &entry).is_err());
    stop.send_replace(false);
    permit.begin(&launch, &entry).unwrap();
    // Neither a late stop nor a second attempt may replace a commit in flight.
    assert!(!launch.stop.stop());
    assert!(permit.begin(&launch, &entry).is_err());
    launch.stop = Arc::default();
    let (entered, held) = oneshot::channel();
    let (release, wait) = mpsc::channel();
    let owner = ledger.clone();
    let blocker = tokio::task::spawn_blocking(move || {
        let _guard = owner.admit().unwrap();
        entered.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(20)).unwrap();
    });
    held.await.unwrap();
    let mut fence = ledger.watch_fence();
    let owner = ledger.clone();
    let closer = tokio::task::spawn_blocking(move || owner.close_fence());
    assert_eq!(
        *fence.wait_for(|s| *s != FenceState::Open).await.unwrap(),
        FenceState::Closing
    );
    assert!(!ledger.is_fenced());
    assert!(permit.begin(&launch, &entry).is_err());
    release.send(()).unwrap();
    blocker.await.unwrap();
    closer.await.unwrap();
    entry.reaped();
    assert_eq!(ledger.child_stats().unconfirmed, 0);
}

#[tokio::test]
async fn a_new_output_has_the_same_authorization_and_stop_receipt_as_an_existing_edit() {
    let _scenario = SCENARIOS.acquire().await.unwrap();
    for action in ["cancel", "revoke", "race", "commit"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.txt");
        let ledger = SpawnLedger::new();
        let paths = LivePaths::default();
        let (stop, cancel) = watch::channel(false);
        let mut shell = prepare(dir.path(), &paths, &ledger);
        shell.command =
            windows_security::appcontainer::Invocation::parse("echo created>new.txt".into())
                .unwrap();
        let end = Some(Instant::now() + Duration::from_secs(30));
        let mut child = shell
            .spawn_supervised(Some(&ledger), cancel, end, true)
            .await
            .unwrap();
        let mut output = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(15),
            child.take_stdout().unwrap().read_to_end(&mut output),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(output.is_empty());
        assert!(!path.try_exists().unwrap());
        match action {
            "cancel" => {
                stop.send_replace(true);
            }
            "revoke" => paths.set(Vec::new()),
            "race" => fs::write(&path, b"concurrent").unwrap(),
            _ => {}
        }
        child.acknowledge_setup();
        let result = tokio::time::timeout(Duration::from_secs(15), child.wait())
            .await
            .unwrap();
        match action {
            "commit" => {
                assert!(result.unwrap().success());
                stop.send_replace(true);
                assert!(child.kill_and_wait().await.unwrap().success());
                assert_eq!(child.edit_outcome(), Some(EditOutcome::Committed));
                assert_eq!(fs::read(&path).unwrap(), b"created\r\n");
            }
            "race" => {
                assert!(result.is_err());
                assert_eq!(fs::read(&path).unwrap(), b"concurrent");
            }
            "revoke" => assert!(result.is_err()),
            _ => assert!(!result.unwrap().success()),
        }
        if matches!(action, "cancel" | "revoke") {
            assert!(!path.try_exists().unwrap());
        }
        assert!(child.retirement_confirmed());
        drop(child);
        ledger.close_fence();
        tokio::time::timeout(Duration::from_secs(20), ledger.join_workers())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ledger.child_stats().reaped, 1);
        assert_eq!(ledger.child_stats().unconfirmed, 0);
    }
}
