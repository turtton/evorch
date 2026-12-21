use super::*;
use crate::ShellCpuBudget;
use std::{
    num::NonZeroU32,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
};

#[tokio::test]
async fn cancellation_during_project_resolution_creates_no_process_and_reuses_the_result() {
    let _scenario = SCENARIOS.acquire().await.unwrap();
    let run = tempfile::tempdir().unwrap();
    let clone = tempfile::tempdir().unwrap();
    let project = run.path().canonicalize().unwrap();
    let expected = project.clone();
    let ledger = SpawnLedger::new();
    let sandbox =
        crate::platform::detect_owned(SandboxConfig::new(clone.path().into()), &ledger).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let entered = Arc::new(tokio::sync::Notify::new());
    let signal = entered.clone();
    let (release, wait) = mpsc::channel();
    let blocked = Mutex::new(wait);
    let budget = Arc::new(ShellCpuBudget::new(
        &"b".repeat(64),
        NonZeroU32::new(3),
        Arc::new(move |root| {
            assert_eq!(root, expected);
            counter.fetch_add(1, Ordering::SeqCst);
            signal.notify_one();
            blocked
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            Some(NonZeroU32::MIN)
        }),
        ledger.clone(),
    ));
    let placement = budget.for_project(Some(&project));
    let script = plan(sandbox.as_ref()).with_shell_cpu(Some(placement.clone()));
    let (stop, cancel) = watch::channel(false);
    let owner = ledger.clone();
    let pending =
        tokio::spawn(async move { script.spawn(Some(&owner), cancel, None, false).await });
    tokio::time::timeout(Duration::from_secs(10), entered.notified())
        .await
        .unwrap();
    stop.send_replace(true);
    release.send(()).unwrap();
    assert!(
        matches!(pending.await.unwrap(), Err(error) if error.kind()==io::ErrorKind::Interrupted)
    );
    assert_eq!(ledger.child_stats().registered, 0);
    let (_stop, cancel) = watch::channel(false);
    let script = plan(sandbox.as_ref()).with_shell_cpu(Some(placement));
    let mut child = script
        .spawn(Some(&ledger), cancel, None, false)
        .await
        .unwrap();
    child.kill_and_wait().await.unwrap();
    ledger.close_fence();
    ledger.join_workers().await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(ledger.child_stats().registered, 1);
    assert_eq!(ledger.child_stats().reaped, 1);
    assert_eq!(ledger.child_stats().unconfirmed, 0);
}
