mod cpu;
mod directory;
mod edits;

use super::*;
use crate::{
    Sandbox, SandboxConfig,
    exec::{ShellLaunch, ShellSpec},
};

#[tokio::test]
async fn an_unconfirmed_launch_before_registration_remains_sticky() {
    let ledger = SpawnLedger::new();
    let Err(error) = confirm_retirement(&ledger, None, Err(io::ErrorKind::TimedOut.into())) else {
        panic!("unexpected proof")
    };
    assert!(crate::owned::launch_cleanup_unconfirmed(&error));
    let cached = wait_error(&error);
    assert!(crate::owned::launch_cleanup_unconfirmed(&cached));
    assert_eq!(cached.to_string(), error.to_string());
    assert!(cached.to_string().contains("TimedOut"));
    assert_eq!(ledger.child_stats().unconfirmed, 1);
    assert!(ledger.reap_all_children().await.is_err());
}

#[test]
fn cached_wait_preserves_os_evidence_and_the_retirement_marker() {
    let original = io::Error::from_raw_os_error(32);
    let confirmed = wait_error(&original);
    assert_eq!(confirmed.raw_os_error(), Some(32));
    assert!(!crate::owned::launch_cleanup_unconfirmed(&confirmed));
    let uncertain = wait_error(&unconfirmed(original));
    assert!(crate::owned::launch_cleanup_unconfirmed(&uncertain));
    let source = uncertain
        .get_ref()
        .unwrap()
        .downcast_ref::<Unconfirmed>()
        .unwrap();
    assert_eq!(source.0.raw_os_error(), Some(32));
}

// The production owner rejects a fifth simultaneous launch. Keep separate
// test scenarios from consuming each other's slots while a just-retired
// worker is still joining. Within each scenario all real limits apply.
static SCENARIOS: Semaphore = Semaphore::const_new(2);

fn plan(sandbox: &dyn Sandbox) -> IsolatedProcess {
    let spec = ShellSpec {
        script: "set /p value=".into(),
        interactive: false,
        cwd: None,
        extra_env: vec![],
    };
    let ShellLaunch::Isolated(shell) = sandbox.prepare_shell(spec).unwrap() else {
        panic!("expected restricted plan")
    };
    shell
}

#[tokio::test]
async fn cancellation_ownership_deadline_and_fence_precede_creation() {
    let _scenario = SCENARIOS.acquire().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let ledger = SpawnLedger::new();
    let sandbox =
        crate::platform::detect_owned(SandboxConfig::new(dir.path().to_owned()), &ledger).unwrap();
    let (stop, cancel) = watch::channel(false);
    let spawn = |owner: SpawnLedger, deadline| {
        let shell = plan(sandbox.as_ref());
        let cancel = cancel.clone();
        async move { shell.spawn(Some(&owner), cancel, deadline, false).await }
    };
    assert!(spawn(SpawnLedger::new(), None).await.is_err());
    assert!(spawn(ledger.clone(), Some(Instant::now())).await.is_err());
    stop.send_replace(true);
    assert!(spawn(ledger.clone(), None).await.is_err());
    // A missing binary would fail with NotFound. The supervisor's signal
    // and deadline must reach the blocking owner before it opens the image.
    let checker = || {
        sandbox
            .prepare_process(crate::exec::ProcessSpec::CommentChecker {
                program: dir.path().join("absent.exe").display().to_string(),
                cwd: dir.path().to_owned(),
                prompt: "review".into(),
                forbidden: Vec::new().into(),
            })
            .unwrap()
    };
    let now = tokio::time::Instant::now();
    let stopped = checker()
        .spawn_until(Some(ledger.clone()), &cancel, now + Duration::from_secs(60))
        .await;
    assert!(matches!(stopped, Err(e) if e.kind()==io::ErrorKind::Interrupted));
    let video = || {
        sandbox
            .prepare_process(crate::exec::ProcessSpec::Video {
                command: crate::exec::VideoCommand::Protocols(crate::exec::VideoProgram::Ffprobe),
                label: "video cancel control".to_owned(),
            })
            .unwrap()
    };
    let stopped = video()
        .spawn_until(Some(ledger.clone()), &cancel, now + Duration::from_secs(60))
        .await;
    assert!(matches!(stopped, Err(e) if e.kind()==io::ErrorKind::Interrupted));
    stop.send_replace(false);
    let expired = video()
        .spawn_until(Some(ledger.clone()), &cancel, now)
        .await;
    assert!(matches!(expired, Err(e) if e.kind()==io::ErrorKind::TimedOut));
    let expired = checker()
        .spawn_until(Some(ledger.clone()), &cancel, now)
        .await;
    assert!(matches!(expired,Err(e) if e.kind()==io::ErrorKind::TimedOut));
    ledger.close_fence();
    assert!(spawn(ledger.clone(), None).await.is_err());
    let ShellLaunch::Isolated(project) = sandbox
        .prepare_shell(ShellSpec {
            script: r".\missing.exe".into(),
            interactive: false,
            cwd: None,
            extra_env: vec![],
        })
        .unwrap()
    else {
        panic!("expected a restricted project launch")
    };
    assert!(
        project
            .spawn(Some(&ledger), cancel, None, false)
            .await
            .is_err()
    );
    ledger.join_workers().await.unwrap();
    assert_eq!(ledger.child_stats().registered, 0);
    assert_eq!(ledger.child_stats().unconfirmed, 0);
}

#[tokio::test]
async fn abandoned_pipes_are_reaped_before_join_and_a_replacement_root_is_denied() {
    let _scenario = SCENARIOS.acquire().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let ledger = SpawnLedger::new();
    let sandbox =
        crate::platform::detect_owned(SandboxConfig::new(project.clone()), &ledger).unwrap();
    let (_stop, cancel) = watch::channel(false);
    let child = plan(sandbox.as_ref())
        .spawn(Some(&ledger), cancel.clone(), None, false)
        .await
        .unwrap();
    let group = child.group().clone();
    drop(child);
    tokio::time::timeout(Duration::from_secs(20), ledger.reap_all_children())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(group.id(), None);
    std::fs::rename(&project, dir.path().join("old")).unwrap();
    std::fs::create_dir(&project).unwrap();
    assert!(
        plan(sandbox.as_ref())
            .spawn(Some(&ledger), cancel, None, false)
            .await
            .is_err()
    );
    ledger.close_fence();
    ledger.join_workers().await.unwrap();
    assert_eq!(ledger.child_stats().registered, 1);
    assert_eq!(ledger.child_stats().reaped, 1);
    assert_eq!(ledger.child_stats().unconfirmed, 0);
}

#[tokio::test]
async fn terminal_and_abandoned_starts_join_only_their_own_threads() {
    let _scenario = SCENARIOS.acquire().await.unwrap();
    use tokio::io::AsyncReadExt;
    let dir = tempfile::tempdir().unwrap();
    let ledger = SpawnLedger::new();
    let sandbox =
        crate::platform::detect_owned(SandboxConfig::new(dir.path().to_owned()), &ledger).unwrap();
    let (_stop, cancel) = watch::channel(false);
    let (finished, long_lived) = oneshot::channel::<()>();
    ledger.admit().unwrap().spawn_worker("resident", async {
        let _ = long_lived.await;
    });
    tokio::time::timeout(Duration::from_secs(30), async {
        for _ in 0..3 {
            let mut script = plan(sandbox.as_ref());
            script.command =
                windows_security::appcontainer::Invocation::parse("echo ready".into()).unwrap();
            let mut child = script
                .spawn(Some(&ledger), cancel.clone(), None, true)
                .await
                .unwrap();
            let mut out = String::new();
            child
                .take_stdout()
                .unwrap()
                .read_to_string(&mut out)
                .await
                .unwrap();
            assert!(child.wait().await.unwrap().success());
            assert!(child.retirement_confirmed());
            assert_eq!(out.trim(), "ready");
            assert!(
                plan(sandbox.as_ref())
                    .spawn(Some(&ledger), cancel.clone(), Some(Instant::now()), false)
                    .await
                    .is_err()
            );
            let child = plan(sandbox.as_ref())
                .spawn(Some(&ledger), cancel.clone(), None, false)
                .await
                .unwrap();
            drop(child);
            let mut activity = ledger.watch_workers();
            while ledger
                .workers()
                .iter()
                .any(|worker| worker.name.starts_with("windows-isolation"))
            {
                activity.changed().await.unwrap();
            }
            assert_eq!(ledger.workers().len(), 1);
        }
    })
    .await
    .unwrap();
    finished.send(()).unwrap();
    ledger.close_fence();
    ledger.join_workers().await.unwrap();
    assert_eq!(ledger.child_stats().reaped, 6);
}

#[tokio::test]
async fn abandoned_terminal_and_backpressured_input_do_not_prevent_retirement() {
    let _scenario = SCENARIOS.acquire().await.unwrap();
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let ledger = SpawnLedger::new();
    let sandbox =
        crate::platform::detect_owned(SandboxConfig::new(dir.path().to_owned()), &ledger).unwrap();
    let (_stop, cancel) = watch::channel(false);
    let mut request = plan(sandbox.as_ref());
    request.interactive = true;
    let mut child = request
        .spawn(Some(&ledger), cancel, None, false)
        .await
        .unwrap();
    let group = child.group().clone();
    let master = child.take_terminal().unwrap();
    let mut input = master.take_writer().unwrap();
    let mut output = master.try_clone_reader().unwrap();
    let reader = tokio::task::spawn_blocking(move || {
        let mut buf = [0; 8192];
        while let Ok(size) = output.read(&mut buf) {
            if size == 0 {
                break;
            }
        }
    });
    let (tx, rx) = oneshot::channel();
    let writer = tokio::task::spawn_blocking(move || {
        let data = vec![b'x'; 512 * 1024];
        input.write_all(b"partial").unwrap();
        let _ = tx.send(());
        let _ = input.write_all(&data);
    });
    tokio::time::timeout(Duration::from_secs(10), rx)
        .await
        .unwrap()
        .unwrap();
    drop(child);
    drop(master);
    tokio::time::timeout(Duration::from_secs(20), async {
        ledger.reap_all_children().await.unwrap();
        writer.await.unwrap();
        reader.await.unwrap();
        ledger.close_fence();
        ledger.join_workers().await.unwrap();
    })
    .await
    .unwrap();
    assert_eq!(group.id(), None);
    assert_eq!(ledger.child_stats().reaped, 1);
    assert_eq!(ledger.child_stats().unconfirmed, 0);
}

#[tokio::test]
async fn an_issue_cannot_start_after_cancellation_deadline_or_fence() {
    let _scenario = SCENARIOS.acquire().await.unwrap();
    // All three conditions veto before even looking up the actual CLI.
    let ledger = SpawnLedger::new();
    let (stop, cancel) = watch::channel(true);
    let now = tokio::time::Instant::now();
    let later = now + Duration::from_secs(10);
    let request = || IssueCommand::new(&["--version".into()], false).unwrap();
    let cancelled = issue_cli(ledger.clone(), request(), cancel.clone(), later).await;
    assert!(matches!(cancelled, Err(e) if e.kind() == io::ErrorKind::Interrupted));
    stop.send_replace(false);
    let expired = issue_cli(ledger.clone(), request(), cancel.clone(), now).await;
    assert!(matches!(expired, Err(e) if e.kind() == io::ErrorKind::TimedOut));
    ledger.close_fence();
    let fenced = issue_cli(ledger.clone(), request(), cancel, later).await;
    assert!(matches!(fenced, Err(e) if e.kind() == io::ErrorKind::Interrupted));
    ledger.join_workers().await.unwrap();
    assert_eq!(ledger.child_stats().registered, 0);
    assert_eq!(ledger.child_stats().unconfirmed, 0);
}
