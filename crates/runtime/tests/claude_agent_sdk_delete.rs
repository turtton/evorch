#![cfg(target_os = "linux")]
//! #1521: the end of a run's SDK session directory against the deletion of its thread. The SDK
//! client runs against the pinned (MCP-observing) bundle in the product sandbox and the offline
//! loopback mock; nothing leaves the machine.
//!
//! No test here waits on a clock.
mod claude_agent_sdk_support;

use std::sync::{Arc, Mutex};

use claude_agent_sdk_support::mock::Mock;
use claude_agent_sdk_support::{observed_bundle_dir, tree};
use providers::{
    ChatRequest, ContentBlock, Message, ObservationContext, ProviderAuth, ProviderClient, Role,
    provider::claude_agent_sdk::{
        ClaudeAgentSdkClient, LinuxProc, OFFLINE_ACCOUNT_ID, ProcSource, ProcStat, SdkLaunch,
        SdkSettings, end_pending_for_tests, forget_run, install_host_services, live_sessions,
        release_run, retire_with_proc_source_for_tests, run_copy_dir, wait_retired,
    },
};
use sandbox::SpawnLedger;

const MODEL: &str = "claude-sonnet-4-6";

struct Rig {
    mock: Mock,
    client: Arc<ClaudeAgentSdkClient>,
    ledger: SpawnLedger,
    auth: ProviderAuth,
    /// What the sessions' scratch directories and the runs' copies live under.
    base: std::path::PathBuf,
    _dir: test_socket_dir::SplitDir,
}

impl Rig {
    async fn new() -> Self {
        let mock = Mock::start().await;
        let dir = test_socket_dir::SplitDir::new();
        let ca = dir.sockets().join("mock-ca.pem");
        std::fs::write(&ca, &mock.ca_pem).unwrap();
        let ledger = SpawnLedger::new();
        let base = dir.sockets().join("sdk");
        install_host_services(ledger.clone(), &base).unwrap();
        let client = Arc::new(ClaudeAgentSdkClient::new(
            SdkSettings {
                profile: "claude".into(),
                account_id: OFFLINE_ACCOUNT_ID.into(),
                models: vec![MODEL.into()],
                bundle_dir: observed_bundle_dir(),
                launch: SdkLaunch::Offline {
                    addr: mock.addr,
                    ca,
                },
            },
            None,
        ));
        Self {
            mock,
            client,
            ledger,
            auth: ProviderAuth::new(OFFLINE_ACCOUNT_ID),
            base,
            _dir: dir,
        }
    }

    fn request(run: &str, text: &str) -> ChatRequest {
        let message = |role, text: &str| Message {
            role,
            content: vec![ContentBlock::Text { text: text.into() }],
        };
        ChatRequest {
            sdk_boundary: None,
            responses_replay: None,
            model: MODEL.into(),
            messages: vec![
                message(Role::System, "instructions"),
                message(Role::User, text),
            ],
            tools: vec![providers::ToolSpec {
                name: "read".into(),
                description: "A host tool of the deletion test".into(),
                description_overridden: false,
                codex_nullable_closed_v1: false,
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"],
                }),
            }],
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            service_tier: None,
            access_program: None,
            output_schema: None,
            tool_choice: None,
            observation: Some(ObservationContext {
                run_id: run.into(),
                ..Default::default()
            }),
        }
    }

    /// Every live member of every tree the ledger has a leader for.
    fn live_members(&self) -> Vec<u32> {
        self.ledger
            .children()
            .iter()
            .filter_map(|child| child.leader)
            .flat_map(|leader| tree::tree(u32::try_from(leader).unwrap()))
            .map(|proc| proc.pid)
            .collect()
    }

    /// What is left under the base: the runs' copies and the sessions' scratch directories.
    fn leftovers(&self) -> Vec<std::path::PathBuf> {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                out.push(path.clone());
                if path.is_dir() {
                    walk(&path, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.base, &mut out);
        out.retain(|path| {
            // The two roots themselves stay; what a run or a session made under them must not.
            path.parent() != Some(self.base.as_path())
        });
        out
    }
}

// Given: a run that holds an idle SDK session, with its transcript copy and its scratch
//        directory, whose thread is deleted by a thread that is on no runtime (as the thread
//        retention worker does)
// When: the deletion returns, and the run is then asked for a new request
// Then: when the deletion returned, the session's processes were gone and neither its copy nor
//       its scratch directory was left (no wait for the retirements was needed); and the new
//       request is refused: nothing reached the model, no process was spawned and nothing was
//       written again
#[tokio::test(flavor = "multi_thread")]
async fn a_thread_deleted_on_no_runtime_leaves_nothing_and_nothing_starts_after() {
    const RUN: &str = "delete-no-runtime";
    let rig = Rig::new().await;
    rig.client
        .send(&rig.auth, &Rig::request(RUN, "hello"))
        .await
        .unwrap();
    let run_dir = run_copy_dir(RUN).unwrap();
    assert!(run_dir.exists());
    assert_eq!(live_sessions(), 1);
    assert!(
        !rig.leftovers().is_empty(),
        "the session's directories exist"
    );
    let spawned = rig.ledger.child_stats().registered;
    assert_eq!(rig.mock.requests().len(), 1);

    let (done, deleted) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        forget_run(RUN);
        let _ = done.send(());
    });
    deleted.await.unwrap();

    assert!(!run_dir.exists(), "the run's copy is gone");
    assert_eq!(live_sessions(), 0);
    assert!(rig.live_members().is_empty(), "{:?}", rig.live_members());
    assert!(rig.leftovers().is_empty(), "{:?}", rig.leftovers());

    let refused = rig
        .client
        .send(&rig.auth, &Rig::request(RUN, "after the deletion"))
        .await
        .expect_err("a deleted run is not sent for");
    assert!(refused.to_string().contains("was deleted"), "{refused}");
    assert_eq!(rig.mock.requests().len(), 1, "nothing reached the model");
    assert_eq!(
        rig.ledger.child_stats().registered,
        spawned,
        "nothing was spawned"
    );
    assert!(rig.leftovers().is_empty(), "{:?}", rig.leftovers());
    wait_retired().await;
}

/// The process table of the run's retiring session, held at its first look until released.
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

// Given: a run that holds an idle SDK session, ended as a terminal run while its session's
//        retirement is held (the drop task that purges the run's copy has not finished)
// When: the run is continued before the purge is done, and the purge is then let go
// Then: the end of the run is pending while the retirement is held, so the request does not
//       overtake the purge; the continued run is served by a new session whose record the
//       purge did not remove
#[tokio::test(flavor = "multi_thread")]
async fn a_run_continued_while_its_session_is_being_purged_is_served_after_the_purge() {
    const RUN: &str = "continue-while-purging";
    let rig = Rig::new().await;
    rig.client
        .send(&rig.auth, &Rig::request(RUN, "hello"))
        .await
        .unwrap();
    let run_dir = run_copy_dir(RUN).unwrap();
    let reached = Arc::new(tokio::sync::Notify::new());
    let (release, released) = std::sync::mpsc::channel();
    retire_with_proc_source_for_tests(Some((
        RUN.into(),
        Arc::new(Held {
            reached: Arc::clone(&reached),
            release: Mutex::new(released),
        }),
    )));

    release_run(RUN);
    reached.notified().await;
    assert!(
        end_pending_for_tests(RUN),
        "the purge of the ended session is a pending end of the run"
    );
    let continued = {
        let (client, auth) = (Arc::clone(&rig.client), rig.auth.clone());
        let request = Rig::request(RUN, "continued");
        tokio::spawn(async move { client.send(&auth, &request).await })
    };
    drop(release);
    continued.await.unwrap().unwrap();
    retire_with_proc_source_for_tests(None);

    assert_eq!(rig.mock.requests().len(), 2);
    assert_eq!(live_sessions(), 1);
    assert!(
        run_dir.join("binding.json").exists(),
        "the new session's record was not removed by the purge"
    );
    forget_run(RUN);
    wait_retired().await;
    assert!(!run_dir.exists());
}
