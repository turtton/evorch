#![cfg(target_os = "linux")]
//! #1761: a run served by the Claude Agent SDK backend that has finished is not continued: its
//! session ended with it, and a follow-up must be refused with a reason instead of registering a
//! run that fails. The SDK runs against the pinned bundle and the offline loopback mock; nothing
//! leaves the machine, and no test here waits on a clock.
mod claude_agent_sdk_support;

use std::sync::{Arc, Mutex};

use claude_agent_sdk_support::*;
use event_bus::AgentRunPhase;
use providers::provider::claude_agent_sdk::{
    LinuxProc, ProcSource, ProcStat, retire_with_proc_source_for_tests, run_end_pending,
};
use runtime::{RunConfig, RunRestoreFailure, RuntimeError, StopScope};

/// A process source that stops the retirement of a session where it first looks, until released.
struct Held {
    reached: Arc<tokio::sync::Notify>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl Held {
    fn hold(&self) {
        self.reached.notify_one();
        let _ = self.release.lock().unwrap().recv();
    }
}

impl ProcSource for Held {
    fn pids(&self) -> Result<Vec<u32>, String> {
        self.hold();
        LinuxProc.pids()
    }
    fn stat(&self, pid: u32) -> Result<Option<ProcStat>, String> {
        self.hold();
        LinuxProc.stat(pid)
    }
    fn stat_recorded(&self, pid: u32) -> Result<Option<ProcStat>, String> {
        self.hold();
        LinuxProc.stat_recorded(pid)
    }
    fn ns_pids(&self, pid: u32) -> Result<Option<Vec<u32>>, String> {
        self.hold();
        LinuxProc.ns_pids(pid)
    }
}

fn refusal(result: Result<runtime::RunId, RuntimeError>) -> String {
    match result {
        Err(RuntimeError::RunRestoreFailed {
            reason: RunRestoreFailure::UnsupportedConfig(reason),
            ..
        }) => reason,
        other => panic!("expected a refused restore, got {other:?}"),
    }
}

// Given: a chat the SDK answered in, stopped while the end of its session is held half way (its
//        record is still on disk, about to be reclaimed)
// When: a follow-up is sent to it, then again once the end is done
// Then: both are refused before any run is registered or request sent; the first says the
//       session is still being released; nothing reaches the SDK again
#[tokio::test(flavor = "multi_thread")]
async fn a_follow_up_to_an_sdk_chat_is_refused_while_its_session_is_released_and_after() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-finished", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let sent = rig.mock.requests().len();

    let reached = Arc::new(tokio::sync::Notify::new());
    let (release, released) = std::sync::mpsc::channel();
    retire_with_proc_source_for_tests(Some((
        run.to_string(),
        Arc::new(Held {
            reached: Arc::clone(&reached),
            release: Mutex::new(released),
        }),
    )));
    rig.runtime.stop(run, StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    reached.notified().await;
    assert!(run_end_pending(&run.to_string()), "the end is under way");

    let during = refusal(
        rig.runtime
            .continue_goal(run, "again".into(), RunConfig::default()),
    );
    assert!(during.contains("still being released"), "{during}");
    assert!(during.contains("new run or thread"), "{during}");

    drop(release);
    rig.settle().await;
    retire_with_proc_source_for_tests(None);
    assert!(!run_end_pending(&run.to_string()));
    let after = refusal(
        rig.runtime
            .continue_goal(run, "again".into(), RunConfig::default()),
    );
    assert!(after.contains("has finished"), "{after}");
    assert!(after.contains("new run or thread"), "{after}");

    assert_eq!(rig.mock.requests().len(), sent, "nothing was sent again");
    assert_eq!(
        rig.runtime.inspect_agent(run).unwrap().phase,
        AgentRunPhase::Stopped
    );
}
