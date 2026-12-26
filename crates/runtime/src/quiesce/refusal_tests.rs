//! A queued launch the final registration check refuses settles on its own, and a clean
//! retirement still leaves an unstarted launch to the clean stop (U0a).
use super::fixture::Fixture;
use super::*;
use crate::scratch::{ScratchKey, ThreadScratch};
use crate::{Role, RunConfig, RuntimeError};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const THREAD: &str = "thread-refused-queue";
const PROMPT: &str = "prompt-queued";

fn injected() -> RuntimeError {
    RuntimeError::Model {
        reason: "injected final-check refusal".into(),
    }
}

struct Check {
    calls: Arc<AtomicUsize>,
    sole_user: Arc<AtomicBool>,
}

/// Scratch registered per execution for the thread, as it is under a sandbox root.
fn with_scratch(f: &Fixture) -> (tempfile::TempDir, Arc<ThreadScratch>) {
    let dir = tempfile::tempdir().unwrap();
    f.runtime
        .clone()
        .with_sandbox_root(dir.path().join("sandbox"));
    let scratch = Arc::new(ThreadScratch::at(dir.path().join("scratch")));
    f.runtime.set_thread_scratch(scratch.clone());
    (dir, scratch)
}

/// Count final checks. With `refusal`, refuse the run after noting that it alone uses the
/// thread's scratch and registering another generation of the same run.
fn check(f: &Fixture, scratch: &Arc<ThreadScratch>, refusal: bool) -> Check {
    let calls = Arc::new(AtomicUsize::new(0));
    let sole_user = Arc::new(AtomicBool::new(false));
    let (hook_calls, hook_sole, scratch) = (calls.clone(), sole_user.clone(), scratch.clone());
    f.runtime
        .set_registration_check_hook_for_test(Some(Arc::new(move |run: RunId| {
            hook_calls.fetch_add(1, Ordering::SeqCst);
            if !refusal {
                return None;
            }
            hook_sole.store(scratch.archive_snapshot(THREAD).is_none(), Ordering::SeqCst);
            scratch
                .register_execution(&ScratchKey::Thread(THREAD.into()), run, "Y")
                .unwrap();
            Some(injected())
        })));
    Check { calls, sole_user }
}

fn start(f: &Fixture) -> RunId {
    f.runtime
        .delegate_chat(
            THREAD,
            Role::Worker,
            "work".into(),
            RunConfig {
                initial_prompt_id: Some(PROMPT.into()),
                ..Default::default()
            },
        )
        .unwrap()
}

fn receipt(f: &Fixture) -> storage::HostInputStatus {
    f.runtime
        .host_input_receipts(&[PROMPT.to_string()])
        .unwrap()
        .pop()
        .unwrap()
        .status
}

#[tokio::test]
async fn a_queued_launch_the_final_check_refuses_settles_without_failing_the_others() {
    for admission in [false, true] {
        let f = Fixture::with_admission(0, admission);
        let (_dir, scratch) = with_scratch(&f);
        assert!(scratch.archive_snapshot(THREAD).is_some());
        let attempt = f.runtime.begin_restart_quiesce().unwrap();
        let run = start(&f);
        assert_eq!(f.intent(run).wait, ResumeWait::AdmissionQueued);
        let check = check(&f, &scratch, true);
        f.runtime.cancel_restart_quiesce(&attempt).unwrap();
        if admission {
            f.model.admission_entered.notified().await;
            f.model.admission_release.add_permits(1);
        }
        assert_eq!(f.runtime.wait_admission(run).await.unwrap_err(), injected());
        assert_eq!(check.calls.load(Ordering::SeqCst), 1, "{admission}");
        assert!(check.sole_user.load(Ordering::SeqCst), "{admission}");
        let intent = f.intent(run);
        assert!(!intent.active, "{admission}");
        assert!(matches!(intent.stop_reason, Some(StopReason::Terminal)));
        assert_eq!(receipt(&f), storage::HostInputStatus::Dropped);
        assert!(f.runtime.list_agents().is_empty(), "{admission}");
        assert_eq!(f.model.calls.load(Ordering::SeqCst), 0, "{admission}");
        assert_eq!(
            f.model.admission_calls.load(Ordering::SeqCst),
            usize::from(admission)
        );
        // Another generation of the run keeps the scratch until it is released itself.
        assert!(scratch.archive_snapshot(THREAD).is_none(), "{admission}");
        scratch.release_execution(run, "Y");
        assert!(scratch.archive_snapshot(THREAD).is_some(), "{admission}");
    }
}

#[derive(Clone, Copy, Debug)]
enum Retirement {
    WhileAdmitting,
    AfterProviderAdmitted,
}

#[tokio::test]
#[cfg_attr(
    not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))),
    ignore = "a clean stop needs Linux or aarch64-darwin"
)]
async fn a_clean_retirement_leaves_the_unstarted_launch_to_the_clean_stop() {
    for retirement in [
        Retirement::WhileAdmitting,
        Retirement::AfterProviderAdmitted,
    ] {
        let f = Fixture::with_admission(0, true);
        let (_dir, scratch) = with_scratch(&f);
        let check = check(&f, &scratch, false);
        let run = start(&f);
        f.model.admission_entered.notified().await;
        let attempt = f.runtime.begin_clean_stop().unwrap();
        match retirement {
            Retirement::WhileAdmitting => f.runtime.retire_clean_stop(&attempt).unwrap(),
            Retirement::AfterProviderAdmitted => {
                let execution = f.runtime.execution_snapshot(run).unwrap();
                let runtime = f.runtime.clone();
                let retiring = attempt.clone();
                f.runtime.on_execution(
                    crate::runtime::HookPoint::AdmissionReady,
                    &execution,
                    move || runtime.retire_clean_stop(&retiring).unwrap(),
                );
                f.model.admission_release.add_permits(1);
            }
        }
        assert_eq!(
            f.runtime.wait_admission(run).await.unwrap_err(),
            RuntimeError::RestartBusy,
            "{retirement:?}"
        );
        assert_eq!(check.calls.load(Ordering::SeqCst), 0, "{retirement:?}");
        assert!(f.intent(run).active, "{retirement:?}");
        assert_eq!(receipt(&f), storage::HostInputStatus::Accepted);
        assert!(f.runtime.list_agents().is_empty(), "{retirement:?}");
        assert!(
            scratch.archive_snapshot(THREAD).is_none(),
            "{retirement:?}: scratch is kept"
        );
    }
}
