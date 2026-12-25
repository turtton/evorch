//! PR 1A-ii / 1A-iii: the product sandbox, egress relay and resident bridge, run
//! for real against a loopback TLS stand-in for the upstream (no real account,
//! no real Anthropic traffic; dummy credential only).
//!
//! Needs the pinned bundle, and on Linux bubblewrap with user namespaces. On macOS the same
//! cases run through the product Seatbelt profile and the launcher (ADR 0053 step 5); the
//! bubblewrap-only cases and the Linux CLI's G0 stage B are left out there:
//!
//! ```text
//! nix build .#claude-agent-sdk-bridge --out-link $TMPDIR/bridge
//! EVORCH_CLAUDE_AGENT_SDK_BUNDLE=$TMPDIR/bridge cargo nextest run -p providers \
//!     --test claude_agent_sdk_bridge --run-ignored only --no-capture
//! ```

#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "claude_agent_sdk_bridge/mock.rs"]
mod mock;
#[path = "claude_agent_sdk_bridge/rejection.rs"]
mod rejection;
#[path = "claude_agent_sdk_bridge/tree.rs"]
mod tree;

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
#[cfg(target_os = "linux")]
use std::{future::Future, io, pin::Pin, sync::Arc};

use mock::Mock;
use providers::provider::claude_agent_sdk::{
    BridgeBundle, BridgeConfig, BridgeError, BridgeFrame, BridgeSession, CatalogTool, EffortReport,
    HostProc, LoopbackUpstream, PROTOCOL_VERSION, ProcId, ProcSource, ProcStat, RetireError,
    ToolContent, Verdict,
};
use sandbox::SpawnLedger;
#[cfg(target_os = "linux")]
use sandbox::{
    ChildKind,
    egress::{Connector, EgressPolicy, EgressRelay},
    inference::InferenceSandbox,
    owned::OwnedChild,
};
use serde_json::{Value, json};
#[cfg(target_os = "linux")]
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

const WAIT: Duration = Duration::from_secs(60);

fn bundle() -> BridgeBundle {
    let dir = std::env::var_os("EVORCH_CLAUDE_AGENT_SDK_BUNDLE")
        .expect("EVORCH_CLAUDE_AGENT_SDK_BUNDLE must name the output of `nix build .#claude-agent-sdk-bridge`");
    BridgeBundle::open(Path::new(&dir)).expect("bundle")
}

fn catalog() -> Vec<CatalogTool> {
    let tool = |name: &str, properties: Value, required: &[&str]| CatalogTool {
        name: name.to_owned(),
        description: format!("Host tool {name}."),
        input_schema: json!({"type":"object","properties":properties,"required":required}),
    };
    vec![
        tool("read_file", json!({"path":{"type":"string"}}), &["path"]),
        tool(
            "write_file",
            json!({"path":{"type":"string"},"content":{"type":"string"}}),
            &["path", "content"],
        ),
    ]
}

#[cfg(target_os = "linux")]
fn to_mock(addr: std::net::SocketAddr) -> Connector {
    Arc::new(move |_, _| {
        Box::pin(async move { TcpStream::connect(addr).await })
            as Pin<Box<dyn Future<Output = io::Result<TcpStream>> + Send>>
    })
}

fn private_dir() -> tempfile::TempDir {
    // Unix socket paths are short: keep the prefix small.
    tempfile::Builder::new()
        .prefix("sdk")
        .tempdir_in(std::env::temp_dir())
        .unwrap()
}

struct Rig {
    mock: Mock,
    session: BridgeSession,
    ledger: SpawnLedger,
    _dir: tempfile::TempDir,
}

async fn rig_with(
    mutate: impl FnOnce(&mut BridgeConfig),
) -> Result<Rig, (BridgeError, SpawnLedger)> {
    let mock = Mock::start().await;
    mock.separate_cli_system_entries();
    mock.user_strings_as_text_blocks();
    let dir = private_dir();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let ledger = SpawnLedger::new();
    let mut config = BridgeConfig::offline(
        bundle(),
        dir.path().join("session"),
        "claude-sonnet-5-5".to_owned(),
        "Offline test.".to_owned(),
        catalog(),
        ledger.clone(),
        LoopbackUpstream::new(mock.addr, ca).unwrap(),
    );
    mutate(&mut config);
    match BridgeSession::start(config).await {
        Ok(session) => Ok(Rig {
            mock,
            session,
            ledger,
            _dir: dir,
        }),
        Err(error) => Err((error, ledger)),
    }
}

async fn rig() -> Rig {
    match rig_with(|_| {}).await {
        Ok(rig) => rig,
        Err((error, _)) => panic!("bridge did not start: {error}"),
    }
}

/// Frames up to and including the first that satisfies `stop`.
async fn until(
    session: &mut BridgeSession,
    mut stop: impl FnMut(&BridgeFrame) -> bool,
) -> Vec<BridgeFrame> {
    let mut frames = Vec::new();
    loop {
        let frame = tokio::time::timeout(WAIT, session.next_frame())
            .await
            .expect("timed out waiting for a bridge frame")
            .unwrap_or_else(|error| panic!("bridge frame: {error}\nframes so far: {frames:#?}"));
        let done = stop(&frame);
        frames.push(frame);
        if done {
            return frames;
        }
    }
}

/// Frames the bridge had already queued (a rate-limit report, say) come before the
/// end of the pipe.
async fn drain_to_eof(session: &mut BridgeSession) {
    loop {
        match session.next_frame().await {
            Ok(_) => {}
            Err(BridgeError::Eof { .. }) => return,
            Err(error) => panic!("expected the pipe to end, got {error}"),
        }
    }
}

async fn run_turn(session: &mut BridgeSession, id: &str, text: &str) -> Vec<BridgeFrame> {
    session.send_turn(id, text).await.unwrap();
    until(session, |f| matches!(f, BridgeFrame::TurnResult { .. })).await
}

fn text_of(frames: &[BridgeFrame]) -> String {
    frames
        .iter()
        .filter_map(|f| match f {
            BridgeFrame::Completed { content, .. } => Some(
                content
                    .iter()
                    .filter_map(|b| b["text"].as_str())
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect()
}

fn jsonl_files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(jsonl_files(&path));
        } else if path.extension().is_some_and(|e| e == "jsonl") {
            found.push(path);
        }
    }
    found
}

fn descendants(session: &BridgeSession) -> Vec<tree::Proc> {
    tree::tree(session.host_pid().expect("host pid"))
}

/// The process tree once its resident memory stops changing between samples (idle, input-waiting).
async fn settled(session: &BridgeSession) -> Vec<tree::Proc> {
    let mut previous = descendants(session);
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let current = descendants(session);
        if (tree::rss_mib(&current) - tree::rss_mib(&previous)).abs() < 0.5 {
            return current;
        }
        previous = current;
    }
    previous
}

async fn assert_all_gone(pids: &[u32]) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while pids.iter().any(|pid| tree::alive(*pid)) {
        assert!(
            Instant::now() < deadline,
            "processes still alive: {:?}",
            pids.iter().filter(|p| tree::alive(**p)).collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// After the bridge exited by itself: every process of `pids` is gone, except on macOS the
/// launcher, which holds the group's id until the owner stops the group (ADR 0053 D4).
async fn assert_exited_but_launcher(session: &BridgeSession, pids: &[u32]) {
    let launcher = session.host_pid().filter(|_| cfg!(target_os = "macos"));
    let exited: Vec<u32> = pids
        .iter()
        .copied()
        .filter(|pid| Some(*pid) != launcher)
        .collect();
    assert_all_gone(&exited).await;
}

async fn assert_ledger_clean(ledger: &SpawnLedger) {
    ledger.close_fence();
    ledger
        .reap_all_children()
        .await
        .expect("every registered child reaped");
    let stats = ledger.child_stats();
    assert_eq!(stats.unconfirmed, 0);
    assert_eq!(stats.registered, stats.reaped);
}

// ---- PR 1A-iii -----------------------------------------------------------------

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn two_turns_run_in_the_same_process_and_the_same_session() {
    let mut rig = rig().await;
    let before = descendants(&rig.session);
    let first = run_turn(&mut rig.session, "t1", "hello one").await;
    assert!(text_of(&first).starts_with("Mock reply"), "{first:#?}");
    let session_id = first
        .iter()
        .find_map(|f| match f {
            BridgeFrame::SessionInit { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("session_init on the first turn");
    let second = run_turn(&mut rig.session, "t2", "hello two").await;
    assert!(text_of(&second).starts_with("Mock reply"));
    assert!(
        !second
            .iter()
            .any(|f| matches!(f, BridgeFrame::SessionInit { .. })),
        "the second turn must not start a new session"
    );

    let after = descendants(&rig.session);
    let identity = |procs: &[tree::Proc]| {
        procs
            .iter()
            .map(|p| (p.pid, p.comm.clone()))
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(
        identity(&before),
        identity(&after),
        "same processes across both turns"
    );
    let requests = rig.mock.requests();
    assert_eq!(
        requests.len(),
        2,
        "exactly one inference per turn: {requests:#?}"
    );
    assert!(requests.iter().all(|r| r.model == "claude-sonnet-5-5"));
    assert_eq!(requests[0].message_count, 1);
    assert_eq!(
        requests[1].message_count, 3,
        "the second request carries the session history"
    );
    assert!(rig.session.egress_stats().allowed >= 1);
    let transcript = jsonl_files(&rig._dir.path().join("session/config"));
    assert_eq!(
        transcript.len(),
        1,
        "one SDK transcript copy for the run: {transcript:?}"
    );
    eprintln!(
        "session {session_id}: processes {}",
        tree::breakdown(&after)
    );

    let pids: Vec<u32> = after.iter().map(|p| p.pid).collect();
    let ledger = rig.ledger.clone();
    rig.session.shutdown().await.unwrap();
    assert_all_gone(&pids).await;
    assert_ledger_clean(&ledger).await;
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_held_batch_waits_for_the_host_and_a_denial_reaches_the_model_as_an_error() {
    let mut rig = rig().await;
    rig.session
        .send_turn("t1", r#"[call-two:read_file:{"path":"a.txt"}]"#)
        .await
        .unwrap();
    // The CLI issues the MCP calls of one batch one at a time: the second call
    // arrives only after the first was answered.
    let frames = until(&mut rig.session, |f| {
        matches!(f, BridgeFrame::ToolCall { .. })
    })
    .await;
    let batch = frames
        .iter()
        .find_map(|f| match f {
            BridgeFrame::Completed {
                stop_reason,
                content,
                ..
            } if stop_reason.as_deref() == Some("tool_use") => Some(content.clone()),
            _ => None,
        })
        .expect("one Completed(tool_use) for the whole batch");
    let ids: BTreeSet<String> = batch
        .iter()
        .filter(|b| b["type"] == "tool_use")
        .map(|b| b["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        ids.len(),
        2,
        "both calls of the batch are in one Completed: {batch:#?}"
    );
    assert!(
        batch.iter().all(|b| b["input"] == json!({"path":"a.txt"})),
        "same name and arguments, told apart by ID only"
    );
    let completed_at = frames
        .iter()
        .position(|f| matches!(f, BridgeFrame::Completed { .. }))
        .unwrap();
    assert!(
        frames[..completed_at]
            .iter()
            .all(|f| !matches!(f, BridgeFrame::ToolCall { .. })),
        "Completed precedes every tool_call"
    );
    let Some(BridgeFrame::ToolCall { call_id: first, .. }) = frames.last() else {
        unreachable!()
    };
    let first = first.clone();
    assert!(ids.contains(&first));

    assert_eq!(
        rig.mock.requests().len(),
        1,
        "no continuation while the host has not answered"
    );
    assert_eq!(
        rig.session.pending_calls().collect::<Vec<_>>(),
        [first.as_str()]
    );

    // Deny the first call; the second call is then issued and approved.
    rig.session
        .reply_tool(
            &first,
            vec![ToolContent::Text {
                text: "denied by host".into(),
            }],
            true,
        )
        .await
        .unwrap();
    assert!(matches!(
        rig.session
            .reply_tool(
                &first,
                vec![ToolContent::Text {
                    text: "again".into()
                }],
                false
            )
            .await,
        Err(BridgeError::UnknownCall(_))
    ));
    assert!(matches!(
        rig.session
            .reply_tool(
                "toolu_unknown",
                vec![ToolContent::Text { text: "x".into() }],
                false
            )
            .await,
        Err(BridgeError::UnknownCall(_))
    ));
    let more = until(&mut rig.session, |f| {
        matches!(f, BridgeFrame::ToolCall { .. })
    })
    .await;
    let Some(BridgeFrame::ToolCall {
        call_id: second, ..
    }) = more.last()
    else {
        unreachable!()
    };
    let second = second.clone();
    assert_ne!(second, first);
    assert!(ids.contains(&second));
    assert_eq!(
        rig.mock.requests().len(),
        1,
        "still no continuation with one call unanswered"
    );
    rig.session
        .reply_tool(
            &second,
            vec![ToolContent::Text {
                text: "approved-b".into(),
            }],
            false,
        )
        .await
        .unwrap();
    let rest = until(&mut rig.session, |f| {
        matches!(f, BridgeFrame::TurnResult { .. })
    })
    .await;
    assert!(
        text_of(&rest).starts_with("Mock done after tool results"),
        "{rest:#?}"
    );

    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 2);
    let seen = &requests[1].tool_results;
    let find = |id: &str| {
        seen.iter()
            .find(|r| r.id == id)
            .unwrap_or_else(|| panic!("no tool_result for {id}: {seen:#?}"))
    };
    assert!(find(&first).is_error && find(&first).text.starts_with("denied by host"));
    assert!(!find(&second).is_error && find(&second).text.starts_with("approved-b"));
    assert_eq!(rig.session.pending_calls().count(), 0);
    rig.session.shutdown().await.unwrap();
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn an_mcp_timeout_kills_the_cli_before_any_followup_inference() {
    let mut rig = match rig_with(|config| config.mcp_timeout_ms = 1500).await {
        Ok(rig) => rig,
        Err((error, _)) => panic!("{error}"),
    };
    let pids: Vec<u32> = descendants(&rig.session).iter().map(|p| p.pid).collect();
    rig.session
        .send_turn("t1", r#"[call-tool:read_file:{"path":"a.txt"}]"#)
        .await
        .unwrap();
    let frames = until(&mut rig.session, |f| matches!(f, BridgeFrame::Fatal { .. })).await;
    let Some(BridgeFrame::Fatal { code, .. }) = frames.last() else {
        unreachable!()
    };
    assert_eq!(code, "mcp_tool_timeout", "{frames:#?}");
    // The bridge exits right after reporting.
    drain_to_eof(&mut rig.session).await;
    assert_exited_but_launcher(&rig.session, &pids).await;
    assert_eq!(
        rig.mock.requests().len(),
        1,
        "no inference after the timeout"
    );
    rig.session.kill().await.unwrap();
    assert_all_gone(&pids).await;
    assert_ledger_clean(&rig.ledger).await;
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn cancelling_from_the_host_leaves_no_descendant() {
    let mut rig = rig().await;
    rig.session
        .send_turn("t1", r#"[call-tool:read_file:{"path":"a.txt"}]"#)
        .await
        .unwrap();
    until(&mut rig.session, |f| {
        matches!(f, BridgeFrame::ToolCall { .. })
    })
    .await;
    let before = descendants(&rig.session);
    assert!(
        before.len() >= 3,
        "launcher, node and claude at least: {}",
        tree::breakdown(&before)
    );
    let pids: Vec<u32> = before.iter().map(|p| p.pid).collect();
    let handle = rig.session.kill_handle();
    handle.kill().unwrap();
    drain_to_eof(&mut rig.session).await;
    rig.session.kill().await.unwrap();
    assert_all_gone(&pids).await;
    assert_eq!(rig.mock.requests().len(), 1);
    assert_ledger_clean(&rig.ledger).await;
}

// ---- S1-K: kill-first retirement -------------------------------------------------

/// A process table that cannot be observed at all.
struct Blind;

impl ProcSource for Blind {
    fn ns_pids(&self, pid: u32) -> Result<Option<Vec<u32>>, String> {
        Err(format!("pid {pid}: blind"))
    }

    fn pids(&self) -> Result<Vec<u32>, String> {
        Err("cannot list /proc: blind".to_owned())
    }

    fn stat(&self, pid: u32) -> Result<Option<ProcStat>, String> {
        Err(format!("pid {pid}: blind"))
    }
}

/// The real table, except that after the first listing the bridge's PID is on another
/// process (a different start time): a reused PID.
struct ReusedRoot {
    root: ProcId,
    listings: std::sync::Mutex<usize>,
}

impl ProcSource for ReusedRoot {
    fn ns_pids(&self, pid: u32) -> Result<Option<Vec<u32>>, String> {
        HostProc.ns_pids(pid)
    }

    fn pids(&self) -> Result<Vec<u32>, String> {
        let mut listings = self.listings.lock().unwrap();
        *listings += 1;
        let mut pids = HostProc.pids()?;
        if *listings >= 2 && !pids.contains(&self.root.pid) {
            pids.push(self.root.pid);
        }
        Ok(pids)
    }

    fn stat(&self, pid: u32) -> Result<Option<ProcStat>, String> {
        if pid == self.root.pid && *self.listings.lock().unwrap() >= 2 {
            return Ok(Some(ProcStat {
                state: 'S',
                ppid: 1,
                pgid: pid,
                sid: pid,
                start: self.root.start + 1,
            }));
        }
        HostProc.stat(pid)
    }
}

/// The real table, except that one process is reported as still running whatever it does.
struct Lingering {
    stuck: ProcId,
}

impl ProcSource for Lingering {
    fn ns_pids(&self, pid: u32) -> Result<Option<Vec<u32>>, String> {
        HostProc.ns_pids(pid)
    }

    fn pids(&self) -> Result<Vec<u32>, String> {
        let mut pids = HostProc.pids()?;
        if !pids.contains(&self.stuck.pid) {
            pids.push(self.stuck.pid);
        }
        Ok(pids)
    }

    fn stat(&self, pid: u32) -> Result<Option<ProcStat>, String> {
        if pid == self.stuck.pid {
            return Ok(Some(ProcStat {
                state: 'S',
                ppid: 1,
                pgid: pid,
                sid: pid,
                start: self.stuck.start,
            }));
        }
        HostProc.stat(pid)
    }
}

/// A held call: the CLI is blocked on the host's answer, which never comes.
async fn hold_a_call(rig: &mut Rig) -> Vec<u32> {
    rig.session
        .send_turn("t1", r#"[call-tool:read_file:{"path":"a.txt"}]"#)
        .await
        .unwrap();
    until(&mut rig.session, |f| {
        matches!(f, BridgeFrame::ToolCall { .. })
    })
    .await;
    assert_eq!(rig.session.pending_calls().count(), 1);
    assert_eq!(rig.mock.requests().len(), 1);
    let tree = descendants(&rig.session);
    assert!(
        tree.len() >= 3,
        "launcher, node and claude at least: {}",
        tree::breakdown(&tree)
    );
    tree.iter().map(|p| p.pid).collect()
}

fn assert_old_side_is_silent(rig: &Rig, before: &[u32]) {
    assert_eq!(
        rig.mock.requests().len(),
        1,
        "no further inference on the old session"
    );
    assert!(
        before.iter().all(|pid| !tree::alive(*pid)),
        "still alive: {:?}",
        before
            .iter()
            .filter(|p| tree::alive(**p))
            .collect::<Vec<_>>()
    );
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn retiring_a_session_with_a_held_call_confirms_the_whole_tree_and_answers_nothing() {
    let mut rig = rig().await;
    let before = hold_a_call(&mut rig).await;
    let call = rig.session.pending_calls().next().unwrap().to_owned();

    let retired = rig.session.retire().await.unwrap();

    #[cfg(target_os = "linux")]
    assert!(
        retired
            .namespace_init
            .is_some_and(|init| before.contains(&init.pid)),
        "the init of the session's PID namespace was pinned and ended: {retired:?}"
    );
    #[cfg(target_os = "macos")]
    assert!(
        retired.namespace_init.is_none(),
        "macOS has no PID namespace; the launcher's group is the evidence: {retired:?}"
    );
    for pid in &before {
        assert!(
            retired.members.iter().any(|m| m.pid == *pid),
            "{pid} was in the tree before the kill and is a member"
        );
    }
    assert!(retired.members.iter().all(|m| !tree::alive(m.pid)));
    assert_old_side_is_silent(&rig, &before);
    // The held call is neither answered nor failed, and nothing else can be sent.
    assert!(matches!(
        rig.session.reply_tool(&call, Vec::new(), false).await,
        Err(BridgeError::Retired)
    ));
    assert!(matches!(
        rig.session.send_turn("t2", "more").await,
        Err(BridgeError::Retired)
    ));
    assert_eq!(rig.session.pending_calls().collect::<Vec<_>>(), [call]);
    // Confirmed once; asking again confirms the same thing, and nothing is killed twice.
    assert_eq!(rig.session.retire().await.unwrap(), retired);
    assert_eq!(rig.session.retired(), Some(&retired));
    rig.session.kill().await.unwrap();
    assert_old_side_is_silent(&rig, &before);
    assert_ledger_clean(&rig.ledger).await;
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn retiring_after_an_mcp_timeout_has_no_further_inference() {
    let mut rig = match rig_with(|config| config.mcp_timeout_ms = 1500).await {
        Ok(rig) => rig,
        Err((error, _)) => panic!("{error}"),
    };
    let before: Vec<u32> = descendants(&rig.session).iter().map(|p| p.pid).collect();
    rig.session
        .send_turn("t1", r#"[call-tool:read_file:{"path":"a.txt"}]"#)
        .await
        .unwrap();
    until(&mut rig.session, |f| matches!(f, BridgeFrame::Fatal { .. })).await;
    drain_to_eof(&mut rig.session).await;
    // The bridge ended by itself: the leader may already be gone, and that confirms nothing.
    rig.session.retire().await.unwrap();
    assert_old_side_is_silent(&rig, &before);
    assert_ledger_clean(&rig.ledger).await;
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_retirement_that_is_cancelled_closes_the_input_and_can_be_finished_later() {
    let mut rig = rig().await;
    let before = hold_a_call(&mut rig).await;
    // Dropped after its first poll: the input is closed and the tree was taken; whether the
    // kill had been waited for is left open on purpose.
    let _ = tokio::time::timeout(Duration::ZERO, rig.session.retire()).await;
    assert!(matches!(
        rig.session.send_turn("t2", "more").await,
        Err(BridgeError::Retired)
    ));
    assert_eq!(rig.session.pending_calls().count(), 1);
    let retired = rig.session.retire().await.unwrap();
    for pid in &before {
        assert!(retired.members.iter().any(|m| m.pid == *pid));
    }
    assert_old_side_is_silent(&rig, &before);
    assert_ledger_clean(&rig.ledger).await;
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_process_that_keeps_running_is_not_a_confirmation_and_can_be_looked_at_again() {
    let mut rig = rig().await;
    let before = hold_a_call(&mut rig).await;
    let root = rig.session.host_pid().unwrap();
    let start = HostProc.stat(root).unwrap().unwrap().start;
    let lingering = Lingering {
        stuck: ProcId { pid: root, start },
    };
    let error = rig
        .session
        .retire_with(&lingering, Duration::ZERO)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, RetireError::StillRunning { running, .. } if running.iter().any(|p| p.pid == root)),
        "{error}"
    );
    assert!(rig.session.retired().is_none());
    // The old side is silent all the same: the group was killed and its input closed. A
    // survivor of the tree may still run at this first look; that is what the error is for.
    assert_eq!(rig.mock.requests().len(), 1);
    assert!(matches!(
        rig.session.send_turn("t2", "more").await,
        Err(BridgeError::Retired)
    ));
    // The tree is looked at again from what was taken, and now it is gone.
    rig.session.retire().await.unwrap();
    assert!(rig.session.retired().is_some());
    assert_old_side_is_silent(&rig, &before);
    assert_ledger_clean(&rig.ledger).await;
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_reused_pid_is_not_a_survivor_and_the_old_side_stays_silent() {
    let mut rig = rig().await;
    let before = hold_a_call(&mut rig).await;
    let root = rig.session.host_pid().unwrap();
    let start = HostProc.stat(root).unwrap().unwrap().start;
    let source = ReusedRoot {
        root: ProcId { pid: root, start },
        listings: std::sync::Mutex::new(0),
    };
    let retired = rig
        .session
        .retire_with(&source, Duration::from_secs(600))
        .await
        .unwrap();
    assert!(retired.members.contains(&ProcId { pid: root, start }));
    assert_old_side_is_silent(&rig, &before);
    assert_ledger_clean(&rig.ledger).await;
}

/// The failure the test injects itself, so that a panic of any other kind (an `unwrap`, an
/// assertion) is never taken for it.
struct InjectedRetireFailure;

/// Holds a retirement at its first look of the process table, which comes before anything is
/// killed, until the test lets it go, and then fails it with [`InjectedRetireFailure`].
struct Gate {
    reached: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    go: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl ProcSource for Gate {
    fn ns_pids(&self, pid: u32) -> Result<Option<Vec<u32>>, String> {
        HostProc.ns_pids(pid)
    }

    fn pids(&self) -> Result<Vec<u32>, String> {
        if let Some(reached) = self.reached.lock().unwrap().take() {
            let _ = reached.send(());
        }
        self.go
            .lock()
            .unwrap()
            .recv()
            .expect("the test lets go only by sending");
        std::panic::panic_any(InjectedRetireFailure)
    }

    fn stat(&self, pid: u32) -> Result<Option<ProcStat>, String> {
        HostProc.stat(pid)
    }
}

/// Which of `ids` run (same PID and start time, not a zombie). A process that cannot be
/// observed fails the test: it is neither running nor gone.
fn running_of(ids: &[ProcId]) -> Vec<ProcId> {
    ids.iter()
        .copied()
        .filter(|id| match HostProc.stat(id.pid) {
            Ok(Some(stat)) => stat.start == id.start && !matches!(stat.state, 'Z' | 'X' | 'x'),
            Ok(None) => false,
            Err(error) => panic!("{id} cannot be observed: {error}"),
        })
        .collect()
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn an_owner_that_fails_during_a_retirement_leaves_no_survivor_and_no_further_inference() {
    let mut rig = rig().await;
    let before = hold_a_call(&mut rig).await;
    let pinned: Vec<ProcId> = before
        .iter()
        .map(|pid| ProcId {
            pid: *pid,
            start: HostProc.stat(*pid).unwrap().unwrap().start,
        })
        .collect();
    let Rig {
        mock,
        session,
        ledger,
        _dir,
    } = rig;
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    let gate = Gate {
        reached: std::sync::Mutex::new(Some(reached_tx)),
        go: std::sync::Mutex::new(go_rx),
    };
    let owner = tokio::spawn(async move {
        let mut session = session;
        let _ = session.retire_with(&gate, Duration::from_secs(600)).await;
        unreachable!("the gate fails the retirement before it returns");
    });

    // The owner is inside its retirement, nothing killed yet. Seen from outside, every
    // process of the old tree (the launcher, the namespace's init, node, the CLI) runs.
    reached_rx.await.expect("the owner reached the first look");
    assert_eq!(
        running_of(&pinned),
        pinned,
        "the whole old tree lives at the failure"
    );
    assert_eq!(mock.requests().len(), 1);
    go_tx.send(()).unwrap();

    let payload = owner.await.unwrap_err().into_panic();
    assert!(
        payload.downcast_ref::<InjectedRetireFailure>().is_some(),
        "the owner failed by the injected failure and by nothing else"
    );
    // Nothing of the tree is a child of this process: it is looked at until all are gone.
    while !running_of(&pinned).is_empty() {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        mock.requests().len(),
        1,
        "no further inference on the old side"
    );
    assert_ledger_clean(&ledger).await;
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_tree_that_cannot_be_observed_is_unknown_for_good_yet_the_session_is_still_reaped() {
    let mut rig = rig().await;
    let before = hold_a_call(&mut rig).await;
    let error = rig
        .session
        .retire_with(&Blind, Duration::from_secs(60))
        .await
        .unwrap_err();
    assert!(matches!(error, RetireError::Unobservable(_)), "{error}");
    // Killed regardless: not knowing is no reason to leave it running. Nothing confirmed
    // that, so the processes are waited for here, from outside.
    assert_eq!(rig.mock.requests().len(), 1);
    assert_all_gone(&before).await;
    // Looking later, once /proc is readable again, cannot make up for the tree that was
    // never taken: the leader is gone by now, and that alone confirms nothing.
    let error = rig.session.retire().await.unwrap_err();
    assert!(matches!(error, RetireError::Unobservable(_)), "{error}");
    assert!(rig.session.retired().is_none());
    // What the drop of a run's session does after a failed retirement still ends in the ledger.
    rig.session.kill().await.unwrap();
    assert_ledger_clean(&rig.ledger).await;
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn cancelling_from_the_host_first_is_still_confirmed_by_the_retirement() {
    let mut rig = rig().await;
    let before = hold_a_call(&mut rig).await;
    rig.session.kill_handle().kill().unwrap();
    drain_to_eof(&mut rig.session).await;
    rig.session.retire().await.unwrap();
    assert_old_side_is_silent(&rig, &before);
    assert_ledger_clean(&rig.ledger).await;
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn session_cost_is_measured() {
    let bundle = bundle();
    eprintln!(
        "MEASURE env: node {} sdk {} claude-code {} linux {}",
        bundle.node_version(),
        bundle.sdk_version(),
        bundle.claude_code_version(),
        std::fs::read_to_string("/proc/version")
            .unwrap_or_default()
            .split(' ')
            .nth(2)
            .unwrap_or("?")
    );
    for run in 1..=3 {
        let mut rig = rig().await;
        let timings = rig.session.timings();
        let idle_ready = settled(&rig.session).await;
        run_turn(&mut rig.session, "t1", "hello").await;
        let idle_after_turn = settled(&rig.session).await;
        eprintln!(
            "MEASURE run {run}: bundle_verify {:?}; launch->hello {:?}; start->ready {:?}; launch->ready {:?} (excl. verify)",
            timings.bundle_verify,
            timings.launch_to_hello,
            timings.start_to_ready,
            timings.launch_to_ready
        );
        for (label, procs) in [
            ("idle after ready", &idle_ready),
            ("idle after 1 turn", &idle_after_turn),
        ] {
            eprintln!(
                "MEASURE run {run}: {label}: {} processes ({}), RSS {:.1} MiB, PSS {} MiB",
                procs.len(),
                tree::breakdown(procs),
                tree::rss_mib(procs),
                tree::pss_mib(procs).map_or("n/a".to_owned(), |v| format!("{v:.1}")),
            );
        }
        eprintln!(
            "MEASURE run {run}: relay {:?}; other upstream paths {:?}",
            rig.session.egress_stats(),
            rig.mock.other_paths()
        );
        let pids: Vec<u32> = idle_after_turn.iter().map(|p| p.pid).collect();
        rig.session.shutdown().await.unwrap();
        assert_all_gone(&pids).await;
    }
}

// ---- PR 1A-ii -------------------------------------------------------------------

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn the_effective_catalog_is_one_evorch_server_with_no_builtin_tool() {
    let mut rig = rig().await;
    let isolation = &rig.session.identity().isolation;
    #[cfg(target_os = "linux")]
    {
        assert_eq!(isolation.interfaces, vec!["lo".to_owned()]);
        assert!(
            isolation
                .direct
                .values()
                .all(|outcome| outcome == "ENETUNREACH")
        );
    }
    #[cfg(target_os = "macos")]
    {
        let outcome = |name: &str| isolation.direct.get(name).map(String::as_str);
        for name in ["ipv4", "ipv6", "canary", "unix"] {
            assert_eq!(outcome(name), Some("EPERM"), "{name}: {isolation:?}");
        }
        assert_eq!(outcome("proxy"), Some("CONNECTED"), "{isolation:?}");
        assert_eq!(outcome("security"), Some("standin"), "{isolation:?}");
    }
    let servers = &rig.session.ready().mcp_servers;
    assert_eq!(servers.len(), 1, "{servers:?}");
    assert_eq!(
        (servers[0].name.as_str(), servers[0].status.as_str()),
        ("evorch", "connected")
    );
    assert_eq!(
        rig.session.ready().mcp_timeout_ms,
        100_000_000,
        "the default MCP timeout is explicit"
    );

    let frames = run_turn(&mut rig.session, "t1", "hello").await;
    let BridgeFrame::SessionInit {
        tools, mcp_servers, ..
    } = frames
        .iter()
        .find(|f| matches!(f, BridgeFrame::SessionInit { .. }))
        .expect("session_init")
    else {
        unreachable!()
    };
    assert_eq!(
        tools,
        &["mcp__evorch__read_file", "mcp__evorch__write_file"],
        "no built-in tool"
    );
    assert_eq!(
        mcp_servers.len(),
        1,
        "no external MCP server: {mcp_servers:?}"
    );
    assert_eq!(mcp_servers[0]["name"], "evorch");
    let wire = &rig.mock.requests()[0];
    assert_eq!(
        wire.tools,
        ["mcp__evorch__read_file", "mcp__evorch__write_file"],
        "the model sees exactly the catalog"
    );
    rig.session.shutdown().await.unwrap();
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn an_unrepresentable_catalog_is_refused_at_start() {
    let duplicate = rig_with(|config| config.catalog.push(config.catalog[0].clone())).await;
    let Err((BridgeError::Fatal { code, .. }, ledger)) = duplicate else {
        panic!("a duplicate tool name must be refused");
    };
    assert_eq!(code, "catalog_rejected");
    assert_ledger_clean(&ledger).await;
    let not_object =
        rig_with(|config| config.catalog[0].input_schema = json!({"type":"array"})).await;
    assert!(matches!(not_object, Err((BridgeError::Fatal { .. }, _))));
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_new_session_cannot_opt_out_of_a_saved_snapshot() {
    // Only a resume has a saved system prompt and catalog to opt out of: the bridge refuses the
    // start before the CLI is launched, and nothing of the sandbox stays behind.
    let result = rig_with(|config| config.system_snapshot = false).await;
    let Err((BridgeError::Fatal { code, message, .. }, ledger)) = result else {
        panic!("a fresh start without a snapshot must be refused");
    };
    assert_eq!(code, "protocol");
    assert!(message.contains("system_snapshot"), "{message}");
    assert_ledger_clean(&ledger).await;
}

#[cfg(target_os = "linux")]
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_bubblewrap_refuses_to_start_and_spawns_nothing() {
    let result =
        rig_with(|config| config.bwrap_program = Some(PathBuf::from("/nonexistent/bwrap"))).await;
    let Err((error, ledger)) = result else {
        panic!("start must fail without bubblewrap");
    };
    assert!(matches!(error, BridgeError::Sandbox(_)), "{error}");
    assert_eq!(
        ledger.child_stats().registered,
        0,
        "no process of any kind was started"
    );
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn an_unavailable_relay_refuses_to_start_and_nothing_reaches_the_upstream() {
    let mock = Mock::start().await;
    mock.separate_cli_system_entries();
    mock.user_strings_as_text_blocks();
    let dir = private_dir();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let ledger = SpawnLedger::new();
    // A Unix socket path longer than sun_path. On Linux the relay socket cannot be created; on
    // macOS the relay is a loopback listener and starts, and the boundary probe socket below the
    // run area cannot be bound.
    let work_dir = dir.path().join("s".repeat(120));
    let config = BridgeConfig::offline(
        bundle(),
        work_dir.clone(),
        "claude-sonnet-5-5".to_owned(),
        "Offline test.".to_owned(),
        catalog(),
        ledger.clone(),
        LoopbackUpstream::new(mock.addr, ca).unwrap(),
    );
    let Err(error) = BridgeSession::start(config).await else {
        panic!("start must fail when the relay cannot be created");
    };
    assert!(matches!(error, BridgeError::Spawn(_)), "{error}");
    assert_eq!(
        error.to_string().contains("the boundary probe socket"),
        cfg!(target_os = "macos"),
        "the failure is the one of this platform: {error}"
    );
    assert_eq!(
        ledger.child_stats().registered,
        0,
        "neither the probe nor the bridge was registered"
    );
    assert!(
        mock.requests().is_empty() && mock.other_paths().is_empty(),
        "nothing reached the upstream"
    );
    assert!(
        !work_dir.join("relay/e.sock").exists(),
        "no relay socket was left behind"
    );
}

// Given: a macOS launch whose session started, so the bridge's first frame closed the probe window
// When: the session is still alive and the Unix probe of its boundary frame is looked at
// Then: the probe's socket is gone and a connection to its path is refused, before any retirement
#[cfg(target_os = "macos")]
#[ignore = "固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_started_session_no_longer_listens_on_its_unix_probe() {
    let mut rig = rig().await;
    let probe = rig._dir.path().join("session").join("p").join("s");
    assert!(
        rig.session.host_pid().is_some(),
        "the control: the bridge is still running"
    );
    assert!(
        !probe.exists(),
        "the probe socket was removed at the first frame"
    );
    assert!(
        std::os::unix::net::UnixStream::connect(&probe).is_err(),
        "nothing listens on the probe's path"
    );
    let reply = run_turn(&mut rig.session, "t1", "hello").await;
    assert!(text_of(&reply).starts_with("Mock reply"), "{reply:#?}");
}

#[cfg(target_os = "linux")]
const PROBE: &str = r#"
const fs = require("node:fs");
const net = require("node:net");
const { paths, relay } = JSON.parse(process.argv[1]);
const connect = (opts) => new Promise((resolve) => {
  const s = net.createConnection(opts);
  s.setTimeout(2000, () => { s.destroy(); resolve("TIMEOUT"); });
  s.once("error", (e) => resolve(e.code ?? "ERROR"));
  s.once("connect", () => { s.destroy(); resolve("CONNECTED"); });
});
const viaRelay = (target, payload) => new Promise((resolve) => {
  const s = net.createConnection({ path: relay });
  let data = "";
  s.setTimeout(3000, () => { s.destroy(); resolve(data || "TIMEOUT"); });
  s.on("data", (d) => { data += d; if (!payload || data.includes("pong")) { s.destroy(); resolve(data); } });
  s.once("error", (e) => resolve(e.code ?? "ERROR"));
  s.once("close", () => resolve(data));
  s.write(`CONNECT ${target} HTTP/1.1\r\nHost: ${target}\r\n\r\n` + (payload ?? ""));
});
(async () => {
  const out = {
    visible: Object.fromEntries(paths.map((p) => [p, fs.existsSync(p)])),
    root: fs.readdirSync("/").sort(),
    procPids: fs.readdirSync("/proc").filter((n) => /^\d+$/.test(n)).length,
    direct: {
      v4_doc: await connect({ host: "192.0.2.1", port: 443 }),
      v4_public: await connect({ host: "1.1.1.1", port: 443 }),
      v6_doc: await connect({ host: "2001:db8::1", port: 443 }),
    },
    relayDenied: (await viaRelay("example.com:443")).split("\r\n")[0],
    relayAllowed: (await viaRelay("api.anthropic.com:443", "ping")).split("\r\n")[0],
    relayEcho: (await viaRelay("api.anthropic.com:443", "ping")).endsWith("pong"),
  };
  process.stdout.write(JSON.stringify(out));
})();
"#;

#[cfg(target_os = "linux")]
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn the_child_reaches_only_the_allowed_destination_and_sees_no_host_state() {
    let bundle = bundle();
    let dir = private_dir();
    let echo = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_addr = echo.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = echo.accept().await {
            tokio::spawn(async move {
                let mut buffer = [0u8; 4];
                if stream.read_exact(&mut buffer).await.is_ok() && &buffer == b"ping" {
                    let _ = stream.write_all(b"pong").await;
                }
            });
        }
    });
    // Host state that must stay invisible: a fake core socket and keyring directory
    // next to the session, the workspace, HOME and the runtime directory.
    let core_socket = dir.path().join("core.sock");
    let _core = tokio::net::UnixListener::bind(&core_socket).unwrap();
    let keyring = dir.path().join("keyring");
    std::fs::create_dir(&keyring).unwrap();
    let mut paths: Vec<String> = [
        core_socket.clone(),
        keyring,
        PathBuf::from(env!("CARGO_MANIFEST_DIR")),
        dir.path().to_path_buf(),
    ]
    .iter()
    .map(|p| p.to_string_lossy().into_owned())
    .collect();
    for name in [
        "HOME",
        "XDG_RUNTIME_DIR",
        "SSH_AUTH_SOCK",
        "EVORCH_PROCESS_GUARD_BUNDLE",
    ] {
        if let Some(value) = std::env::var_os(name) {
            paths.push(value.to_string_lossy().into_owned());
        }
    }
    paths.push("/etc/passwd".to_owned());

    let relay_dir = dir.path().join("relay");
    let config_dir = dir.path().join("config");
    std::fs::create_dir_all(&relay_dir).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();
    let relay = EgressRelay::start(
        relay_dir.join("e.sock"),
        EgressPolicy::anthropic_inference(),
        to_mock(echo_addr),
    )
    .unwrap();
    let ledger = SpawnLedger::new();
    let sandbox = InferenceSandbox::detect(
        bundle.ro_paths().to_vec(),
        bundle.loader().map(Path::to_path_buf),
        config_dir,
        relay.socket_path().unwrap().to_path_buf(),
        Some(&ledger),
    )
    .unwrap();
    let probe =
        json!({"paths": paths, "relay": sandbox::inference::SANDBOX_RELAY_SOCKET}).to_string();
    let mut command = sandbox.command(
        bundle.node(),
        &["-e".to_owned(), PROBE.to_owned(), probe],
        &[],
    );
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = OwnedChild::spawn_blocking(
        Some(ledger.clone()),
        ChildKind::ClaudeAgentSdk,
        None,
        command,
    )
    .await
    .unwrap();
    let (mut stdout, mut stderr) = (child.take_stdout().unwrap(), child.take_stderr().unwrap());
    let (mut out, mut err) = (String::new(), String::new());
    tokio::time::timeout(WAIT, async {
        tokio::try_join!(
            stdout.read_to_string(&mut out),
            stderr.read_to_string(&mut err)
        )
        .unwrap();
        child.wait().await.unwrap();
    })
    .await
    .expect("probe finished");
    let report: Value = serde_json::from_str(&out)
        .unwrap_or_else(|_| panic!("probe output {out:?} stderr {err:?}"));
    eprintln!("MEASURE isolation probe: {report}");

    // ③ Nothing of the host is visible.
    for (path, visible) in report["visible"].as_object().unwrap() {
        assert_eq!(visible, &json!(false), "{path} is visible to the child");
    }
    let root: Vec<&str> = report["root"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for entry in &root {
        assert!(
            [
                "bin", "dev", "home", "lib64", "nix", "proc", "run", "session", "tmp", "work"
            ]
            .contains(entry),
            "unexpected root entry {entry}: {root:?}"
        );
    }
    assert!(
        report["procPids"].as_u64().unwrap() <= 3,
        "host processes are visible: {report}"
    );
    // ② Direct connections fail; the relay refuses an unlisted destination.
    for (name, outcome) in report["direct"].as_object().unwrap() {
        assert_eq!(outcome, "ENETUNREACH", "direct connection {name}");
    }
    assert!(
        report["relayDenied"].as_str().unwrap().contains("403"),
        "{report}"
    );
    // ① The allowed destination is reached through the relay.
    assert!(
        report["relayAllowed"].as_str().unwrap().contains("200"),
        "{report}"
    );
    assert_eq!(report["relayEcho"], json!(true));
    let stats = relay.stats();
    assert!(stats.allowed >= 1);
    assert!(
        stats
            .denied_destinations
            .contains(&"example.com:443".to_owned()),
        "{stats:?}"
    );
    assert_ledger_clean(&ledger).await;
}

/// A bundle whose bridge is another build: it greets with `protocol` and nothing more.
/// The real bundle's Node, loader and read-only closure are reused; its entry point and
/// "CLI" are stand-ins inside a directory of their own.
fn old_bridge_bundle(dir: &Path, protocol: u32) -> BridgeBundle {
    use sha2::{Digest, Sha256};
    let real = std::env::var_os("EVORCH_CLAUDE_AGENT_SDK_BUNDLE").expect("the bundle");
    let mut manifest: Value =
        serde_json::from_slice(&std::fs::read(Path::new(&real).join("bundle.json")).unwrap())
            .unwrap();
    let stub = dir.join("bridge.mjs");
    std::fs::write(
        &stub,
        r#"
const body = Buffer.from(JSON.stringify({
  type: "hello", protocol: STUB_PROTOCOL, bridge: "1", node: process.version,
  sdk: process.env.STUB_SDK, claude_code: process.env.STUB_CLI,
  isolation: { interfaces: ["lo"], direct: {} },
}));
const head = Buffer.alloc(4);
head.writeUInt32BE(body.length);
process.stdout.write(Buffer.concat([head, body]));
process.stdin.on("data", () => process.exit(0));
process.stdin.on("end", () => process.exit(0));
"#
        .replace("STUB_PROTOCOL", &protocol.to_string())
        .replace("process.env.STUB_SDK", &manifest["sdk_version"].to_string())
        .replace(
            "process.env.STUB_CLI",
            &manifest["claude_code_version"].to_string(),
        ),
    )
    .unwrap();
    let cli = dir.join("claude");
    std::fs::write(&cli, "not the Claude Code executable").unwrap();
    manifest["entry"] = json!(stub);
    manifest["cli"] = json!(cli);
    manifest["cli_sha256"] = json!(
        Sha256::digest(std::fs::read(&cli).unwrap())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );
    mock::copy_standin(&mut manifest, dir);
    manifest["ro_paths"]
        .as_array_mut()
        .unwrap()
        .push(json!(dir));
    std::fs::write(dir.join("bundle.json"), manifest.to_string()).unwrap();
    BridgeBundle::open(dir).expect("the stand-in bundle")
}

// Given: a bridge bundle built before the frame protocol changed (it says the previous protocol)
// When: the core starts a session with it
// Then: the start is refused at the handshake with the rebuild instructions, before any
// frame is sent; nothing reaches the upstream and no process outlives the attempt.
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_bundle_of_the_previous_protocol_is_refused_before_anything_is_sent() {
    refuse_bundle_of_protocol(PROTOCOL_VERSION - 1).await;
}

// Given: the bridge bundle of 1B-b2 1b-N (protocol 5), which answers a queued input with
// `input_consumed` alone and never reports what the CLI did to a queued image
// When: this core starts a session with it
// Then: it is refused at the handshake like any other protocol, before any frame is sent.
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_bundle_that_does_not_report_queued_images_protocol_5_is_refused_before_anything_is_sent()
{
    refuse_bundle_of_protocol(5).await;
}

async fn refuse_bundle_of_protocol(protocol: u32) {
    let stub_dir = private_dir();
    let old = old_bridge_bundle(stub_dir.path(), protocol);
    let mock = Mock::start().await;
    mock.separate_cli_system_entries();
    mock.user_strings_as_text_blocks();
    let dir = private_dir();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let ledger = SpawnLedger::new();
    let config = BridgeConfig::offline(
        old,
        dir.path().join("session"),
        "claude-sonnet-5-5".to_owned(),
        "Offline test.".to_owned(),
        catalog(),
        ledger.clone(),
        LoopbackUpstream::new(mock.addr, ca).unwrap(),
    );
    let Err(error) = BridgeSession::start(config).await else {
        panic!("a bundle of another protocol must be refused");
    };
    let BridgeError::Startup(message) = &error else {
        panic!("not a handshake refusal: {error}");
    };
    assert!(
        message.contains(&format!("protocol {protocol}"))
            && message.contains("nix build .#claude-agent-sdk-bridge")
            && message.contains("offline_mock.bundle"),
        "{message}"
    );
    assert!(
        mock.requests().is_empty() && mock.other_paths().is_empty(),
        "nothing reached the upstream"
    );
    assert_ledger_clean(&ledger).await;
}

// Given: every model the pinned Claude Code has an output-limit row for, a model it has
// none for, and a limit far above all of them (sent straight to the bridge, past the
// host's own check)
// When: one turn runs
// Then: the request carries `output_upper(model)`: the CLI lowers a larger limit to
// exactly the value the host's table says. This is the re-measurement to repeat, and
// `limits.rs` to update, whenever the Claude Code pin moves.
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn the_pinned_cli_lowers_a_larger_limit_to_the_upper_limit_the_host_assumes() {
    use providers::provider::claude_agent_sdk::{
        ASSUMED_OUTPUT_UPPER, OUTPUT_UPPER_ROWS, output_upper,
    };
    let mut ids: Vec<&str> = OUTPUT_UPPER_ROWS.iter().map(|(id, _)| *id).collect();
    ids.extend([
        "claude-sonnet-4-6",
        "claude-opus-4-1",
        "claude-opus-4-20250514",
        "claude-unknown-9",
    ]);
    for id in ids {
        let rig = rig_with(|config| {
            config.model = id.to_owned();
            config.max_output_tokens = Some(1_000_000);
        })
        .await
        .unwrap_or_else(|(error, _)| panic!("{id}: {error}"));
        let mut rig = rig;
        run_turn(&mut rig.session, "t1", "hello").await;
        let requests = rig.mock.requests();
        assert_eq!(requests.len(), 1, "{id}");
        assert_eq!(
            requests[0].body["max_tokens"],
            output_upper(id),
            "{id}: the CLI's upper limit (rows differ from {ASSUMED_OUTPUT_UPPER}, the rest do not)"
        );
        rig.session.shutdown().await.unwrap();
    }
}

/// What the pinned CLI put on the wire for one model and one effort.
#[derive(Debug, PartialEq)]
struct Observed {
    /// The `model` of the request.
    model: String,
    /// `output_config.effort`, when the request carries one.
    effort: Option<String>,
    thinking: Value,
    max_tokens: Value,
    /// What the session's own `ready` said about effort, for the model it was launched with.
    reported: EffortReport,
}

async fn observe_model_effort(model: &str, effort: Option<&str>) -> Result<Observed, String> {
    let mut rig = match rig_with(|config| {
        config.model = model.to_owned();
        config.effort = effort.map(str::to_owned);
        config.max_output_tokens = Some(1_000_000);
    })
    .await
    {
        Ok(rig) => rig,
        Err((error, _)) => return Err(error.to_string()),
    };
    run_turn(&mut rig.session, "t1", "hello").await;
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 1, "{model} {effort:?}");
    let body = &requests[0].body;
    let observed = Observed {
        model: requests[0].model.clone(),
        effort: body["output_config"]["effort"].as_str().map(str::to_owned),
        thinking: body["thinking"].clone(),
        max_tokens: body["max_tokens"].clone(),
        reported: rig.session.ready().efforts.clone(),
    };
    rig.session.shutdown().await.unwrap();
    Ok(observed)
}

/// Model IDs the pinned Claude Code 2.1.355 names, found as strings in its executable. Its
/// model table is compiled without source and cannot be read, so this list is not derived
/// from the host's tables (which are added to it below): a model the CLI knows and the host
/// has no row for is still measured. Recorded in `sidecars/claude-agent-sdk/GATE.md`.
const CLI_CANDIDATES: &[&str] = &[
    "claude-opus-4",
    "claude-opus-4-0",
    "claude-opus-4-1",
    "claude-opus-4-5",
    "claude-opus-4-6",
    "claude-opus-4-7",
    "claude-opus-4-8",
    "claude-opus-5",
    "claude-opus-5-5",
    "claude-opus-5-6",
    "claude-sonnet-4",
    "claude-sonnet-4-0",
    "claude-sonnet-4-5",
    "claude-sonnet-4-6",
    "claude-sonnet-5",
    "claude-sonnet-5-5",
    "claude-sonnet-5-6",
    "claude-haiku-4-5",
    "claude-haiku-5-5",
    "claude-3-5-haiku",
    "claude-3-5-sonnet",
    "claude-3-7-sonnet",
    "claude-fable-5",
    "claude-fable-5-1",
    "claude-fable-5-2",
    "claude-mythos-5",
    "claude-mythos-5-1",
    "claude-mythos-5-2",
    "claude-mythos-preview",
];

/// The (model, level) pairs the CLI carries as asked and the host does not offer, with the
/// basis that is missing. `model_lacks_level`: the model's own levels (the shared reasoning
/// profile, `provider::claude::effort_levels`) do not include the level, so the CLI carries
/// what the model would not take. `no_model_basis`: nothing shows the model takes the level.
/// A pair whose basis exists and which the CLI carries belongs in the offered table instead.
const NOT_OFFERED: &[(&str, &str, &str)] =
    &[("claude-mythos-preview", "xhigh", "model_lacks_level")];

// Given: every model the pinned Claude Code names or the host has a row for, at every level
// the SDK's `effort` option takes, with a limit far above every model's
// When: one turn runs per pair
// Then: every level the host offers is on the wire exactly as asked, a level the CLI carries
// without the host offering it is listed with the basis it lacks, and the request's
// `max_tokens` is the upper limit the host assumes. The observed table is printed: it is the
// per-model record in GATE.md, to repeat (and `limits.rs` to update) whenever the pin moves.
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn the_pinned_cli_carries_the_offered_efforts_and_lowers_each_limit_as_assumed() {
    use providers::provider::claude_agent_sdk::{
        EFFORT_MODELS, OUTPUT_UPPER_ROWS, SDK_EFFORTS, SDK_ONLY_EFFORT_ROWS, effort_levels,
        output_upper,
    };
    // The efforts are offered for exact model IDs only; the dated spellings of the limit
    // table are measured for their limit alone.
    let mut effort_ids: Vec<&str> = CLI_CANDIDATES.to_vec();
    effort_ids.extend(EFFORT_MODELS);
    effort_ids.extend(SDK_ONLY_EFFORT_ROWS.iter().map(|(id, _)| *id));
    effort_ids.sort_unstable();
    effort_ids.dedup();

    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(4));
    let mut runs = tokio::task::JoinSet::new();
    let mut spawn = |id: &'static str, level: &'static str| {
        let gate = gate.clone();
        runs.spawn(async move {
            let _slot = gate.acquire().await.unwrap();
            (id, level, observe_model_effort(id, Some(level)).await)
        });
    };
    for id in &effort_ids {
        for level in SDK_EFFORTS {
            spawn(id, level);
        }
    }
    for (id, _) in OUTPUT_UPPER_ROWS {
        if !effort_ids.contains(id) {
            spawn(id, SDK_EFFORTS[0]);
        }
    }
    let mut table = std::collections::BTreeMap::new();
    while let Some(done) = runs.join_next().await {
        let (id, level, observed) = done.unwrap();
        table.insert(
            (id, level),
            observed.unwrap_or_else(|error| panic!("{id} {level}: {error}")),
        );
    }

    let mut listed = BTreeSet::new();
    for ((id, level), observed) in &table {
        eprintln!(
            "PROBE {id} {level} -> served={} effort={:?} thinking={} max_tokens={}",
            observed.model, observed.effort, observed.thinking, observed.max_tokens
        );
        assert_eq!(
            observed.max_tokens,
            output_upper(id),
            "{id} {level}: the CLI's upper limit"
        );
        if !effort_ids.contains(id) {
            continue;
        }
        let carried = observed.model == *id && observed.effort.as_deref() == Some(*level);
        if effort_levels(id).contains(level) {
            assert!(
                carried,
                "{id} {level}: offered, yet the CLI sent {observed:?}"
            );
        } else if carried {
            assert!(
                NOT_OFFERED.contains(&(id, level, "no_model_basis"))
                    || NOT_OFFERED.contains(&(id, level, "model_lacks_level")),
                "{id} {level}: the CLI carries it, the host does not offer it, and NOT_OFFERED does not say why"
            );
            listed.insert((*id, *level));
        }
    }
    for (id, level, _) in NOT_OFFERED {
        assert!(
            listed.contains(&(*id, *level)),
            "{id} {level}: listed in NOT_OFFERED, but the CLI does not carry it"
        );
    }
}

/// Aliases and long-context spellings a session's model list may carry next to the ids; each
/// is launched as a model of its own, so that a model the host has no row for is still measured.
const ALIASES: &[&str] = &[
    "default",
    "sonnet",
    "opus",
    "haiku",
    "best",
    "sonnet[1m]",
    "opus[1m]",
    "claude-sonnet-4-6[1m]",
    "claude-opus-4-6[1m]",
    "claude-opus-5-5[1m]",
    "claude-sonnet-5-5[1m]",
];

/// What `ready` of a launch with `model` reports as the levels it takes (`Err`: why it cannot
/// say) and the wire model it resolves to.
fn reported_levels(report: &EffortReport, model: &str) -> Result<Vec<&'static str>, String> {
    match report.verdict(model) {
        Verdict::Levels(levels) => Ok(levels),
        Verdict::Unusable(why) => Err(format!("{why:?}")),
    }
}

fn resolved_of(report: &EffortReport, model: &str) -> Option<String> {
    let EffortReport::Rows(rows) = report else {
        return None;
    };
    rows.iter()
        .filter(|row| row.value == model)
        .find_map(|row| row.resolved.clone())
}

// Given: every model the pinned Claude Code names or the host has a row for, the aliases of its
// list, at every level the SDK's `effort` option takes
// When: one turn runs per pair, and the session's own `ready` is read
// Then: P1 a level the session reports for its model is on the wire exactly as asked, or the
// pair is a `REPORTED_NOT_CARRIED` row naming what the CLI does instead (and the rows name
// nothing else); P2 every level the old table offered is one the session reports and the host
// would not refuse; P3 at least one model outside the old table has a reported level that
// reaches the wire as asked. The table is printed: it is the record of GATE.md.
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn the_pinned_cli_carries_the_levels_it_reports_and_the_guard_names_the_rest() {
    use providers::provider::claude_agent_sdk::{
        EFFORT_MODELS, REPORTED_NOT_CARRIED, SDK_EFFORTS, SDK_ONLY_EFFORT_ROWS, effort_levels,
    };
    let mut ids: Vec<&str> = CLI_CANDIDATES.to_vec();
    ids.extend(EFFORT_MODELS);
    ids.extend(SDK_ONLY_EFFORT_ROWS.iter().map(|(id, _)| *id));
    ids.extend(ALIASES);
    ids.sort_unstable();
    ids.dedup();

    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(4));
    let mut runs = tokio::task::JoinSet::new();
    for id in &ids {
        for level in SDK_EFFORTS {
            let gate = gate.clone();
            let id: &'static str = id;
            runs.spawn(async move {
                let _slot = gate.acquire().await.unwrap();
                (id, level, observe_model_effort(id, Some(level)).await)
            });
        }
    }
    let mut table = std::collections::BTreeMap::new();
    while let Some(done) = runs.join_next().await {
        let (id, level, observed) = done.unwrap();
        table.insert(
            (id, level),
            observed.unwrap_or_else(|error| panic!("{id} {level}: {error}")),
        );
    }

    let mut not_carried = BTreeSet::new();
    let mut beyond_the_old_table = BTreeSet::new();
    for ((id, level), observed) in &table {
        let reported = reported_levels(&observed.reported, id);
        let resolved = resolved_of(&observed.reported, id);
        eprintln!(
            "PROBE2 {id} {level} -> reported={reported:?} resolved={resolved:?} served={} effort={:?} thinking={}",
            observed.model, observed.effort, observed.thinking
        );
        let Ok(levels) = reported else { continue };
        if !levels.contains(level) {
            continue;
        }
        let carried = observed.effort.as_deref() == Some(*level);
        let guard = REPORTED_NOT_CARRIED
            .iter()
            .find(|row| row.model == *id && row.level == *level);
        if carried {
            assert!(
                guard.is_none(),
                "{id} {level}: carried as asked, yet in REPORTED_NOT_CARRIED"
            );
            let in_old_table =
                EFFORT_MODELS.contains(id) || SDK_ONLY_EFFORT_ROWS.iter().any(|(row, _)| row == id);
            if !in_old_table {
                beyond_the_old_table.insert((*id, *level));
            }
        } else {
            let guard = guard.unwrap_or_else(|| {
                panic!(
                    "{id} {level}: reported as supported, but the CLI sent {observed:?} and REPORTED_NOT_CARRIED has no row"
                )
            });
            assert_eq!(guard.sent_as, observed.effort.as_deref(), "{id} {level}");
            not_carried.insert((*id, *level));
        }
    }
    for row in REPORTED_NOT_CARRIED {
        assert!(
            not_carried.contains(&(row.model, row.level)),
            "{} {}: in REPORTED_NOT_CARRIED, but the CLI reports it as supported and carries it, or does not report it",
            row.model,
            row.level
        );
    }
    // P2
    for id in EFFORT_MODELS
        .iter()
        .chain(SDK_ONLY_EFFORT_ROWS.iter().map(|(id, _)| id))
    {
        for level in effort_levels(id) {
            let observed = &table[&(*id, level)];
            let allowed = reported_levels(&observed.reported, id)
                .is_ok_and(|levels| levels.contains(&level))
                && !not_carried.contains(&(*id, level));
            assert!(
                allowed,
                "{id} {level}: the old table offered it, the session reports {:?} (Q-B)",
                reported_levels(&observed.reported, id)
            );
        }
    }
    // P3
    assert!(
        !beyond_the_old_table.is_empty(),
        "no model outside the old table has a reported level the CLI carries (Q-A)"
    );
    eprintln!("PROBE2 beyond the old table: {beyond_the_old_table:?}");
}

// Given: a session of an explicit effort that ran a turn and was shut down, and its resume from
// the same transcript copy (what a restart or a member switch back launches)
// When: the resumed session's `ready` is read and one more turn runs
// Then: it reports the same effort data for the model as the first launch did, and the request
// carries the effort that was asked again.
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_session_reports_the_effort_data_of_its_model() {
    let mock = Mock::start().await;
    mock.separate_cli_system_entries();
    mock.user_strings_as_text_blocks();
    let dir = private_dir();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let config_dir = dir.path().join("config");
    let ledger = SpawnLedger::new();
    let launch = |work: &str, resume: bool| {
        let mut config = BridgeConfig::offline(
            bundle(),
            dir.path().join(work),
            "claude-opus-4-6".to_owned(),
            "Offline test.".to_owned(),
            catalog(),
            ledger.clone(),
            LoopbackUpstream::new(mock.addr, ca.clone()).unwrap(),
        );
        config.config_dir = Some(config_dir.clone());
        config.session_id = "3a1d1d6e-5f1b-4a53-9b0e-0000000000e1".to_owned();
        config.resume = resume;
        config.effort = Some("max".to_owned());
        config
    };
    let mut first = BridgeSession::start(launch("first", false)).await.unwrap();
    let before = first.ready().efforts.verdict("claude-opus-4-6");
    run_turn(&mut first, "t1", "hello").await;
    first.shutdown().await.unwrap();
    let mut second = BridgeSession::start(launch("second", true)).await.unwrap();
    let after = second.ready().efforts.verdict("claude-opus-4-6");
    run_turn(&mut second, "t2", "again").await;
    second.shutdown().await.unwrap();
    eprintln!("PROBE3 resume: first={before:?} resumed={after:?}");
    assert_eq!(
        before,
        Verdict::Levels(vec!["low", "medium", "high", "max"])
    );
    assert_eq!(after, before);
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request.body["output_config"]["effort"], "max");
    }
}

// Stage B of G0 runs on Linux only; its helpers are unused elsewhere.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod continuation {
    use super::*;
    use mock::{BYTES_PER_TOKEN, Recorded};
    use providers::{ContentBlock, Message, Role, ToolResultContent, ToolSpec};
    use std::fs;

    // A red and a blue 1×1 RGB PNG make a user/tool provenance swap observable.
    const USER_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAAD0lEQVR4AQEEAPv/AP8AAAMBAQCNHeWCAAAAAElFTkSuQmCC";
    const TOOL_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAAD0lEQVR4AQEEAPv/AAAA/wEDAQB8wnTbAAAAAElFTkSuQmCC";
    const FIRST: &str = "toolu_g0_first";
    const SECOND: &str = "toolu_g0_second";
    const ARTIFACT: &str = "artifact://g0/unique-image";
    const AFTER_IMAGE: &str = "G0 host: text after its image";
    const BOUNDARY: &str = "G0 host: first new question";
    const NEXT: &str = "G0 host: next normal question";
    const ANSWER: &str = "G0 mock: boundary response";
    const NEXT_ANSWER: &str = "G0 mock: normal response";
    const SYSTEM: &str = "G0 host: answer from the supplied history.";

    fn text(text: impl AsRef<str>) -> Value {
        json!({"type":"text","text":text.as_ref()})
    }

    fn img(media_type: &str, data: &str) -> Value {
        json!({"type":"image","source":{"type":"base64","media_type":media_type,"data":data}})
    }

    fn message(role: &str, blocks: &[Value]) -> Value {
        json!({"role":role,"content":blocks})
    }

    fn list(value: &Value) -> &[Value] {
        value.as_array().expect("list")
    }

    fn opaque(label: &str) -> Vec<Value> {
        // These stand for opaque server-supplied blocks. They are only emitted by
        // the mock; a host seed must not turn them into purported signatures.
        vec![
            json!({"type":"thinking","thinking":format!("mock thought {label}"),
                "signature":format!("mock-signature-{label}")}),
            json!({"type":"redacted_thinking","data":format!("mock-redacted-{label}")}),
        ]
    }

    struct Specimen([Message; 6]);

    impl Specimen {
        fn new(label: &str) -> Self {
            let host_text = |t: &str| ContentBlock::Text { text: t.into() };
            let result_text = |t: &str| ToolResultContent::Text { text: t.into() };
            let thought = |label: &str| ContentBlock::Reasoning {
                text: format!("mock thought {label}"),
            };
            let mut batch = vec![
                thought("batch"),
                host_text("G0 mock: calling the same tool twice"),
            ];
            batch.extend([FIRST, SECOND].map(|id| ContentBlock::ToolUse {
                id: id.into(),
                name: "read_file".into(),
                input: json!({"path":"g0.txt"}),
            }));
            let host = |role, content| Message { role, content };
            Self([
                host(
                    Role::User,
                    vec![
                        host_text(&format!(
                            "G0 host: {label} {}",
                            format!("{label} ").repeat(330)
                        )),
                        ContentBlock::Image {
                            media_type: "image/png".into(),
                            data: USER_PNG.into(),
                        },
                        host_text(AFTER_IMAGE),
                    ],
                ),
                host(
                    Role::Assistant,
                    vec![
                        thought("past"),
                        host_text("G0 mock: finished answer before the tool batch"),
                    ],
                ),
                host(Role::User, vec![host_text("G0 host: use both tools")]),
                host(Role::Assistant, batch),
                host(
                    Role::User,
                    vec![
                        ContentBlock::ToolResult {
                            tool_call_id: FIRST.into(),
                            is_error: true,
                            content: vec![result_text("G0 host: error on first call")],
                        },
                        ContentBlock::ToolResult {
                            tool_call_id: SECOND.into(),
                            is_error: false,
                            content: vec![
                                ToolResultContent::Image {
                                    media_type: "image/png".into(),
                                    data: TOOL_PNG.into(),
                                    source: Some("/host-only/tool-result.png".into()),
                                },
                                result_text(ARTIFACT),
                            ],
                        },
                    ],
                ),
                host(
                    Role::Assistant,
                    vec![host_text("G0 mock: tool turn completed")],
                ),
            ])
        }

        fn history(&self, terminal_result: bool, keep_opaque: bool) -> Vec<Value> {
            self.0.iter().take(if terminal_result { 5 } else { 6 }).enumerate().map(|(i, m)| {
                // SDK-owned opaque blocks come separately from the mock response fixture.
                // For B only the confirmed host Message is projected, never the mock's opaque input.
                let mut blocks = if keep_opaque && matches!(i, 1 | 3) {
                    opaque(if i == 1 { "past" } else { "batch" })
                } else { Vec::new() };
                for b in &m.content {
                    blocks.push(match b {
                        ContentBlock::Text { text: t } => text(t),
                        ContentBlock::Image { media_type, data } => img(media_type, data),
                        ContentBlock::ToolUse { id, name, input } => {
                            json!({"type":"tool_use","id":id,"name":format!("mcp__evorch__{name}"),"input":input})
                        }
                        ContentBlock::ToolResult { tool_call_id, is_error, content } => {
                            let content: Vec<_> = content.iter().map(|part| match part {
                                ToolResultContent::Text {text:t} => text(t),
                                ToolResultContent::Image {media_type,data,..} => img(media_type,data),
                                ToolResultContent::Video { .. } => unreachable!("no video in the bridge fixture"),
                            }).collect();
                            let mut result = json!({"type":"tool_result","tool_use_id":tool_call_id,"content":content});
                            if *is_error { result["is_error"] = json!(true); }
                            result
                        }
                        ContentBlock::Reasoning { .. } => continue,
                        other => panic!("unexpected host fixture block: {other:?}"),
                    });
                }
                json!({"role": m.role, "content": blocks})
            }).collect()
        }
    }

    fn is_opaque(block: &Value) -> bool {
        matches!(
            block["type"].as_str(),
            Some("thinking" | "redacted_thinking")
        )
    }

    fn tool_specs(upgraded: bool) -> Vec<ToolSpec> {
        let mut tools: Vec<_> = catalog()
            .into_iter()
            .map(|t| ToolSpec {
                name: t.name,
                description: t.description,
                input_schema: t.input_schema,
                description_overridden: false,
                codex_nullable_closed_v1: false,
            })
            .collect();
        if upgraded {
            tools[1].description = "G0: updated write_file description.".into();
            tools[1].input_schema["properties"]["content"]["minLength"] = json!(1);
        }
        tools
    }

    fn mcp_catalog(tools: &[ToolSpec]) -> Vec<Value> {
        tools
            .iter()
            .map(
                |t| json!({"name":t.name,"description":t.description,"inputSchema":t.input_schema}),
            )
            .collect()
    }

    fn wire_catalog(tools: &[ToolSpec]) -> Vec<Value> {
        tools
            .iter()
            .map(|t| {
                json!({"name":format!("mcp__evorch__{}",t.name),"description":t.description,
                    "input_schema":t.input_schema})
            })
            .collect()
    }

    fn wire_tools(request: &Recorded) -> Vec<Value> {
        list(&request.body["tools"])
            .iter()
            .cloned()
            .map(|mut t| {
                t.as_object_mut().unwrap().remove("cache_control");
                t
            })
            .collect()
    }

    fn cli_reminder(block: &Value) -> bool {
        let Some(t) = block["text"].as_str().filter(|_| block["type"] == "text") else {
            return false;
        };
        let Some(t) = t.strip_prefix("<system-reminder>\n") else {
            return false;
        };
        !t.contains("G0 ")
            && !t.contains(ARTIFACT)
            && t.trim_end().ends_with("</system-reminder>")
            && [
                "# Environment\n",
                "You are powered by the model named ",
                "<total_tokens>",
                "Today's date is ",
            ]
            .iter()
            .any(|head| t.starts_with(head))
    }

    fn cli_image_source(block: &Value) -> bool {
        block["type"] == "text"
            && block["text"].as_str().is_some_and(|t| {
                // The CLI's temporary directory (`/tmp` on Linux, the launch's real one on
                // macOS) and the config directory (`/session/config` or its real path).
                t.starts_with("[Image: source: /")
                    && (t.contains("/claude-") && t.contains("/images/")
                        || t.contains("/projects/") && t.contains("/tool-results/mcp-evorch-blob-"))
                    && t.ends_with(".png]")
                    && !t.contains("G0 ")
                    && !t.contains(ARTIFACT)
            })
    }

    fn normalize_blocks(content: &Value) -> Vec<Value> {
        if let Some(t) = content.as_str() {
            return vec![text(t)];
        }
        let blocks = list(content);
        blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| {
                if cli_reminder(b) || cli_image_source(b) {
                    return None;
                }
                let mut b = b.clone();
                b.as_object_mut().unwrap().remove("cache_control");
                // The CLI adds a newline when joining its source annotation or token
                // reminder to a preceding text block. Undo only those known joins.
                if let Some(next) = blocks.get(i + 1) {
                    if cli_image_source(next)
                        && b["text"].as_str() == Some(&format!("{AFTER_IMAGE}\n"))
                    {
                        b["text"] = json!(AFTER_IMAGE);
                    }
                    if cli_reminder(next) && b["text"].as_str() == Some(&format!("{ARTIFACT}\n")) {
                        b["text"] = json!(ARTIFACT);
                    }
                }
                if b["type"] == "tool_result" {
                    b["content"] = json!(normalize_blocks(&b["content"]));
                }
                Some(b)
            })
            .collect()
    }

    fn wire_messages(request: &Recorded) -> Vec<Value> {
        list(&request.body["messages"])
            .iter()
            .map(|m| {
                message(
                    m["role"].as_str().unwrap(),
                    &normalize_blocks(&m["content"]),
                )
            })
            .collect()
    }

    fn system(request: &Recorded) -> Vec<Value> {
        list(&request.body["system"])
            .iter()
            .filter_map(|b| {
                let t = b["text"].as_str().unwrap();
                (!t.starts_with("x-anthropic-billing-header")).then(|| {
                    let mut b = b.clone();
                    b.as_object_mut().unwrap().remove("cache_control");
                    b
                })
            })
            .collect()
    }

    fn assert_wire(request: &Recorded, expected: &[Value], tools: &[ToolSpec]) {
        assert_eq!(request.model, "claude-sonnet-4-6");
        assert_eq!(
            system(request)
                .iter()
                .filter(|b| b["text"] == SYSTEM)
                .count(),
            1
        );
        assert_eq!(wire_tools(request), wire_catalog(tools));
        assert_eq!(wire_messages(request), expected);
    }

    fn cache_reused(b: &Recorded, n: &Recorded) -> bool {
        n.cached_bytes + 32 * BYTES_PER_TOKEN >= b.prompt_bytes
    }

    fn assert_next(b: &Recorded, n: &Recorded, history: &[Value], tools: &[ToolSpec]) {
        let mut expected = history.to_vec();
        expected.extend([
            message("assistant", &[text(ANSWER)]),
            message("user", &[text(NEXT)]),
        ]);
        assert_wire(n, &expected, tools);
        assert_eq!(system(b), system(n));
        assert!(
            cache_reused(b, n),
            "cache reused only {}/{} bytes",
            n.cached_bytes,
            b.prompt_bytes
        );
    }

    fn exercise_oracles(b: &Recorded, n: &Recorded, expected: &[Value], tools: &[ToolSpec]) {
        let expected_tools = wire_catalog(tools);
        for (description, patch) in [
            ("description", json!("stale")),
            ("input_schema", json!({"type":"object"})),
        ] {
            let mut changed = b.clone();
            changed.body["tools"][1][description] = patch;
            assert_ne!(wire_tools(&changed), expected_tools, "{description}");
        }
        let mut changed = b.clone();
        changed.body["tools"].as_array_mut().unwrap().swap(0, 1);
        assert_ne!(wire_tools(&changed), expected_tools, "order");

        let mut role = b.clone();
        role.body["messages"][1]["role"] = json!("user");
        assert_ne!(wire_messages(&role), expected, "role");
        let mut signature = b.clone();
        signature.body["messages"][1]["content"][0]["signature"] = json!("different");
        assert_ne!(wire_messages(&signature), expected, "opaque signature");
        for (kind, field, value) in [
            ("tool_use", "input", json!({"path":"different"})),
            ("tool_result", "is_error", json!(false)),
            ("tool_result", "content", json!("different result")),
            (
                "image",
                "source",
                img("image/png", TOOL_PNG)["source"].clone(),
            ),
        ] {
            let mut changed = b.clone();
            let block = changed.body["messages"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .flat_map(|m| m["content"].as_array_mut().unwrap())
                .find(|b| b["type"] == kind)
                .unwrap();
            block[field] = value;
            assert_ne!(wire_messages(&changed), expected, "{kind}/{field}");
        }
        let mut hidden = b.clone();
        let last = hidden.body["messages"]
            .as_array_mut()
            .unwrap()
            .last_mut()
            .unwrap();
        *last["content"].as_array_mut().unwrap().last_mut().unwrap() = text(format!(
            "<system-reminder>\nToday's date is not the input.\n{BOUNDARY}\n</system-reminder>"
        ));
        assert_ne!(
            wire_messages(&hidden),
            expected,
            "host input disguised as an SDK reminder"
        );

        // A correct wire shape does not make a lost underlying prefix a hit.
        let mut cold = n.clone();
        cold.cached_bytes = 0;
        assert_eq!(wire_messages(&cold), wire_messages(n));
        assert!(!cache_reused(b, &cold));
    }

    struct Lab {
        _dir: tempfile::TempDir,
        entry: PathBuf,
        bin: PathBuf,
        ca: PathBuf,
        manifest: Value,
    }

    impl Lab {
        fn new() -> Self {
            use sha2::{Digest, Sha256};
            let real = bundle();
            let product_entry = real.entry().to_path_buf();
            let root = product_entry.parent().unwrap().parent().unwrap();
            let pin: Value =
                serde_json::from_slice(&fs::read(root.join("pin.json")).unwrap()).unwrap();
            let sdk = product_entry
                .with_file_name("node_modules")
                .join("@anthropic-ai/claude-agent-sdk/sdk.mjs");
            assert_eq!(
                pin["sdk"]["sdkMjsSha256"],
                format!("{:x}", Sha256::digest(fs::read(sdk).unwrap()))
            );
            let dir = private_dir();
            let bin = dir.path().join("bundle");
            fs::create_dir(&bin).unwrap();
            let entry = bin.join("continuation-probe.mjs");
            fs::write(
                &entry,
                include_str!("../../../sidecars/claude-agent-sdk/test/continuation-probe.mjs"),
            )
            .unwrap();
            let ca = dir.path().join("ca.pem");
            let mut manifest: Value =
                serde_json::from_slice(&fs::read(root.join("bundle.json")).unwrap()).unwrap();
            let cli = bin.join("claude");
            fs::copy(real.cli(), &cli).unwrap();
            mock::copy_standin(&mut manifest, &bin);
            manifest["entry"] = json!(entry);
            manifest["cli"] = json!(cli);
            manifest["ro_paths"]
                .as_array_mut()
                .unwrap()
                .push(json!(bin));
            fs::write(bin.join("bundle.json"), manifest.to_string()).unwrap();
            Self {
                _dir: dir,
                entry: product_entry,
                bin,
                ca,
                manifest,
            }
        }

        async fn launch(
            &self,
            mock: &Mock,
            config_dir: &Path,
            session: &str,
            resume: bool,
            tools: &[ToolSpec],
            mut options: Value,
        ) -> Result<(BridgeSession, SpawnLedger), BridgeError> {
            options["entry"] = json!(self.entry);
            let work_dir = self._dir.path().join("relay");
            if cfg!(target_os = "macos") {
                // No mount points on macOS: the probe is told the real paths the launch uses.
                let real = |path: &Path| {
                    let existing = path.ancestors().find(|dir| dir.exists()).unwrap();
                    let rest = path.strip_prefix(existing).unwrap();
                    existing.canonicalize().unwrap().join(rest)
                };
                options["config_dir"] = json!(real(config_dir));
            }
            fs::write(self.bin.join("probe.json"), options.to_string()).unwrap();
            fs::write(&self.ca, &mock.ca_pem).unwrap();
            let ledger = SpawnLedger::new();
            let mut config = BridgeConfig::offline(
                BridgeBundle::open(&self.bin).unwrap(),
                work_dir,
                "claude-sonnet-4-6".into(),
                SYSTEM.into(),
                tools
                    .iter()
                    .map(|t| CatalogTool {
                        name: t.name.clone(),
                        description: t.description.clone(),
                        input_schema: t.input_schema.clone(),
                    })
                    .collect(),
                ledger.clone(),
                LoopbackUpstream::new(mock.addr, self.ca.clone()).unwrap(),
            );
            config.config_dir = Some(config_dir.into());
            config.session_id = session.into();
            config.resume = resume;
            config.effort = Some("medium".into());
            Ok((BridgeSession::start(config).await?, ledger))
        }
    }

    fn audit(config: &Path, kind: &str) -> Vec<Value> {
        fs::read_to_string(config.join("g0-audit.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|v| v["kind"] == kind)
            .map(|v| v["value"].clone())
            .collect()
    }

    async fn next_event(
        session: &mut BridgeSession,
        stop: impl Fn(&BridgeFrame) -> bool,
    ) -> Vec<BridgeFrame> {
        let mut frames = Vec::new();
        loop {
            let frame = session.next_frame().await.unwrap();
            let done = stop(&frame);
            assert!(
                done || !matches!(
                    frame,
                    BridgeFrame::Fatal { .. }
                        | BridgeFrame::ToolCall { .. }
                        | BridgeFrame::TurnResult { .. }
                ),
                "unexpected frame: {frame:?}"
            );
            frames.push(frame);
            if done {
                return frames;
            }
        }
    }

    async fn g0_turn(session: &mut BridgeSession, input: &str) -> Vec<BridgeFrame> {
        session.send_turn(input, input).await.unwrap();
        next_event(session, |f| matches!(f, BridgeFrame::TurnResult { .. })).await
    }

    fn check_turn(frames: &[BridgeFrame], expected: &[Value]) {
        let completions: Vec<_> = frames
            .iter()
            .filter_map(|f| match f {
                BridgeFrame::Completed { content, .. } => Some(content.as_slice()),
                _ => None,
            })
            .collect();
        assert_eq!(completions, [expected], "exactly one new completion");
        assert!(matches!(
            frames.last(),
            Some(BridgeFrame::TurnResult {
                is_error: false,
                ..
            })
        ));
    }

    fn transcript(config: &Path, session: &str) -> PathBuf {
        jsonl_files(config)
            .into_iter()
            .find(|p| p.file_stem().is_some_and(|stem| stem == session))
            .expect("SDK-created JSONL")
    }

    fn snapshot(config: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files: Vec<_> = jsonl_files(&config.join("projects"))
            .into_iter()
            .map(|p| {
                (
                    p.strip_prefix(config).unwrap().into(),
                    fs::read(&p).unwrap(),
                )
            })
            .collect();
        files.sort_by(|a: &(PathBuf, _), b| a.0.cmp(&b.0));
        files
    }

    fn copy_snapshot(dst: &Path, files: &[(PathBuf, Vec<u8>)]) {
        for (relative, original) in files {
            let path = dst.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, original).unwrap();
        }
    }

    async fn generate(
        lab: &Lab,
        specimen: &Specimen,
        config_dir: &Path,
        id: &str,
        no_snapshot: bool,
    ) -> Vec<Recorded> {
        let history = specimen.history(false, true);
        let [initial, past, ask_tool, batch, _, done] = history.as_slice() else {
            unreachable!("completed specimen")
        };
        let blocks = |m: &Value| list(&m["content"]).to_vec();
        let mock = Mock::scripted(vec![blocks(past), blocks(batch), blocks(done)]).await;
        let tools = tool_specs(false);
        let (mut s, ledger) = lab
            .launch(
                &mock,
                config_dir,
                id,
                false,
                &tools,
                json!({
                    "noSnapshot":no_snapshot,
                    "userWithImage":{"marker":"g0-first-user","blocks":initial["content"]}
                }),
            )
            .await
            .unwrap();
        assert_eq!(mock.requests().len(), 0);
        check_turn(
            &g0_turn(&mut s, "g0-first-user").await,
            list(&past["content"]),
        );
        s.send_turn("tools", ask_tool["content"][0]["text"].as_str().unwrap())
            .await
            .unwrap();
        for (i, id) in [FIRST, SECOND].iter().enumerate() {
            let frames = next_event(&mut s, |f| matches!(f, BridgeFrame::ToolCall { .. })).await;
            assert!(
                matches!(frames.last().unwrap(), BridgeFrame::ToolCall { call_id, name, input, .. }
                if call_id == id && name == "mcp__evorch__read_file" && *input == json!({"path":"g0.txt"}))
            );
            if i == 0 {
                assert!(frames.iter().any(|f| matches!(f, BridgeFrame::Completed {content,..} if content == list(&batch["content"]))));
            }
            let ContentBlock::ToolResult {
                content,
                is_error,
                tool_call_id,
            } = &specimen.0[4].content[i]
            else {
                unreachable!("tool result specimen")
            };
            assert_eq!(tool_call_id, id);
            let result = content
                .iter()
                .map(|block| match block {
                    ToolResultContent::Text { text } => ToolContent::Text { text: text.clone() },
                    ToolResultContent::Image {
                        media_type, data, ..
                    } => ToolContent::Image {
                        data: data.clone(),
                        mime_type: media_type.clone(),
                    },
                    ToolResultContent::Video { .. } => unreachable!("no video in the specimen"),
                })
                .collect();
            s.reply_tool(id, result, *is_error).await.unwrap();
        }
        check_turn(
            &next_event(&mut s, |f| matches!(f, BridgeFrame::TurnResult { .. })).await,
            list(&done["content"]),
        );
        s.shutdown().await.unwrap();
        assert_ledger_clean(&ledger).await;
        let sent = mock.requests();
        assert_eq!(sent.len(), 3);
        assert_eq!(audit(config_dir, "mcp_call").len(), 2);
        assert_wire(&sent[2], &history[..5], &tools);
        let _file = transcript(config_dir, id);
        sent
    }

    #[ignore = "Offline G0 experiment: bwrap and pinned EVORCH_CLAUDE_AGENT_SDK_BUNDLE required"]
    #[tokio::test(flavor = "multi_thread")]
    async fn g0_sdk_owned_restarts() {
        let lab = Lab::new();
        let original = uuid::Uuid::new_v4().to_string();
        let fresh = uuid::Uuid::new_v4().to_string();
        let fixture = Specimen::new("G0-R");
        let default = lab._dir.path().join("default");
        let no_snapshot = lab._dir.path().join("no-snapshot");
        let old = generate(&lab, &fixture, &default, &original, false).await;
        let new = generate(&lab, &fixture, &no_snapshot, &fresh, true).await;
        for (label, source, id, o, no_snap, fork, upgraded, wire_upgraded) in [
            (
                "unchanged",
                &default,
                &original,
                &old[2],
                false,
                false,
                false,
                false,
            ),
            (
                "old-catalog",
                &default,
                &original,
                &old[2],
                false,
                false,
                true,
                false,
            ),
            (
                "no-snapshot-at-start",
                &no_snapshot,
                &fresh,
                &new[2],
                true,
                false,
                true,
                true,
            ),
            (
                "no-snapshot-at-resume",
                &default,
                &original,
                &old[2],
                true,
                false,
                true,
                true,
            ),
            (
                "forkSession",
                &default,
                &original,
                &old[2],
                false,
                true,
                true,
                false,
            ),
        ] {
            let path = lab._dir.path().join(label);
            let saved = snapshot(source);
            copy_snapshot(&path, &saved);
            let tools = tool_specs(upgraded);
            let mock = Mock::scripted(vec![vec![text(ANSWER)], vec![text(NEXT_ANSWER)]]).await;
            let (mut s, ledger) = lab
                .launch(
                    &mock,
                    &path,
                    id,
                    true,
                    &tools,
                    json!({
                        "noSnapshot": no_snap, "fork": fork.then_some(id)
                    }),
                )
                .await
                .unwrap();
            assert_eq!(mock.requests().len(), 0);
            assert!(audit(&path, "mcp_call").is_empty());
            assert_eq!(audit(&path, "mcp_catalog"), [json!(mcp_catalog(&tools))]);
            let b = g0_turn(&mut s, BOUNDARY).await;
            check_turn(&b, &[text(ANSWER)]);
            let actual_id = b
                .iter()
                .find_map(|f| match f {
                    BridgeFrame::SessionInit { session_id, .. } => Some(session_id.as_str()),
                    _ => None,
                })
                .expect("SessionInit");
            if fork {
                assert_ne!(id, actual_id);
                assert_eq!(audit(&path, "fork"), [json!({"from":id,"to":actual_id})]);
            } else {
                assert_eq!(id, actual_id);
            }
            assert_eq!(mock.requests().len(), 1);
            check_turn(&g0_turn(&mut s, NEXT).await, &[text(NEXT_ANSWER)]);
            s.shutdown().await.unwrap();
            assert_ledger_clean(&ledger).await;
            assert!(audit(&path, "mcp_call").is_empty());
            assert_eq!(
                audit(&path, "sdk_input"),
                [
                    json!({"role":"user","content":BOUNDARY}),
                    json!({"role":"user","content":NEXT}),
                ]
            );
            let sent = mock.requests();
            assert_eq!(sent.len(), 2);
            let b = &sent[0];
            let n = &sent[1];
            assert_eq!(snapshot(source), saved);
            for (relative, old) in &saved {
                let current = fs::read(path.join(relative)).unwrap();
                if fork {
                    assert_eq!(&current, old);
                } else {
                    assert!(
                        current.starts_with(old),
                        "{label}: SDK rewrote earlier transcript"
                    );
                }
            }
            let expected_tools = tool_specs(wire_upgraded);
            let mut history = fixture.history(false, true);
            history.push(message("user", &[text(BOUNDARY)]));
            assert_wire(b, &history, &expected_tools);
            assert_next(b, n, &history, &expected_tools);
            assert_eq!(
                system(o),
                system(b),
                "{label}: instructions changed at the boundary"
            );
            if upgraded && !wire_upgraded {
                assert_ne!(
                    wire_tools(b),
                    wire_catalog(&tools),
                    "negative control must fail line 3"
                );
            }
            if label == "no-snapshot-at-resume" {
                exercise_oracles(b, n, &history, &tools);
            }
            eprintln!(
                "G0 {label}: {id} -> {actual_id}, MCP new={upgraded}, wire new={wire_upgraded}, cache={}/{} bytes",
                n.cached_bytes, b.prompt_bytes
            );
        }
        eprintln!(
            "pin: {} {} {} {}",
            lab.manifest["sdk_version"],
            lab.manifest["claude_code_version"],
            lab.manifest["node_version"],
            lab.manifest["cli_sha256"]
        );
    }

    // Experiment only; do not adopt B in production. ToolResult-ending
    // transcripts failed the G0 wire-history check.
    fn stage_b(lab: &Lab, config: &Path, id: &str, history: &[Value]) {
        // This is not a transcript exporter. In particular an update to pin.json
        // does not permit us to write these private rows for a different CLI.
        assert_eq!(lab.manifest["claude_code_version"], "2.1.329");
        assert_eq!(
            lab.manifest["cli_sha256"],
            "30e2724e2aecb1bf5dc9f3130901afb71c5fa229051c190a6d7ad9aff6378d6d"
        );
        fs::create_dir(config).expect("B requires a new empty private config dir");
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(config, fs::Permissions::from_mode(0o700)).unwrap();
        let project = config.join("projects/-work");
        fs::create_dir_all(&project).unwrap();
        let mut parent: Option<String> = None;
        let mut calls = std::collections::BTreeMap::new();
        let mut lines = String::new();
        for (turn, original) in history.iter().enumerate() {
            let role = original["role"].as_str().unwrap();
            let blocks = list(&original["content"]);
            let results = role == "user" && blocks.iter().all(|b| b["type"] == "tool_result");
            let parts: Vec<_> = if role == "assistant" || results {
                blocks.iter().map(std::slice::from_ref).collect()
            } else {
                vec![blocks]
            };
            for (index, part) in parts.into_iter().enumerate() {
                assert!(part.iter().all(|b| !is_opaque(b)));
                let uuid = uuid::Uuid::new_v4().to_string();
                let mut row = json!({
                    "type":role, "uuid":uuid, "parentUuid":parent, "sessionId":id, "cwd":"/work",
                    "isSidechain":false, "timestamp":"2025-01-01T00:00:00.000Z",
                    "version":"2.1.329", "userType":"external", "entrypoint":"sdk-ts",
                    "message":message(role, part)
                });
                if role == "assistant" {
                    row["apiBlockIndex"] = json!(index);
                    let message = row["message"].as_object_mut().unwrap();
                    message.extend([
                        ("id".into(), json!(format!("msg_seed_{turn}"))),
                        ("type".into(), json!("message")),
                        ("model".into(), json!("claude-sonnet-4-6")),
                        (
                            "stop_reason".into(),
                            json!(if blocks.iter().any(|b| b["type"] == "tool_use") {
                                "tool_use"
                            } else {
                                "end_turn"
                            }),
                        ),
                        ("stop_sequence".into(), Value::Null),
                        ("usage".into(), json!({"input_tokens":0,"output_tokens":0})),
                    ]);
                    if part[0]["type"] == "tool_use" {
                        let call = part[0]["id"].as_str().unwrap();
                        assert!(calls.insert(call, uuid.clone()).is_none());
                    }
                }
                if results {
                    let call = part[0]["tool_use_id"].as_str().unwrap();
                    row["sourceToolAssistantUUID"] =
                        json!(calls.remove(call).expect("result for a past call"));
                }
                lines.push_str(&row.to_string());
                lines.push('\n');
                parent = Some(uuid);
            }
        }
        assert!(
            calls.is_empty(),
            "no unresolved calls in the host's confirmed prefix"
        );
        fs::write(project.join(format!("{id}.jsonl")), lines).unwrap();
    }

    const RESULT_STEP: &str = "g0-resume-results-without-user-input";

    // A literal oracle for the fixed G0-B specimen. Do not derive it using the
    // host-to-seed projection: that would hide an omission in the projection.
    fn expected_b_history(tool_result_end: bool) -> Vec<Value> {
        let call = |id| {
            json!({
                "type":"tool_use","id":id,"name":"mcp__evorch__read_file","input":{"path":"g0.txt"}
            })
        };
        let mut messages = vec![
            message(
                "user",
                &[
                    text(format!("G0 host: G0-B {}", "G0-B ".repeat(330))),
                    img("image/png", USER_PNG),
                    text(AFTER_IMAGE),
                ],
            ),
            message(
                "assistant",
                &[text("G0 mock: finished answer before the tool batch")],
            ),
            message("user", &[text("G0 host: use both tools")]),
            message(
                "assistant",
                &[
                    text("G0 mock: calling the same tool twice"),
                    call(FIRST),
                    call(SECOND),
                ],
            ),
            message(
                "user",
                &[
                    json!({"type":"tool_result","tool_use_id":FIRST,"is_error":true,
                    "content":[text("G0 host: error on first call")]}),
                    json!({"type":"tool_result","tool_use_id":SECOND,
                    "content":[img("image/png", TOOL_PNG),text(ARTIFACT)]}),
                ],
            ),
        ];
        if !tool_result_end {
            messages.push(message(
                "assistant",
                &[text("G0 mock: tool turn completed")],
            ));
            messages.push(message("user", &[text(BOUNDARY)]));
        }
        messages
    }

    // Stage B writes transcript rows for the Linux CLI's exact bytes and its `/work` project.
    #[cfg(target_os = "linux")]
    #[ignore = "Offline G0 experiment: bwrap and pinned EVORCH_CLAUDE_AGENT_SDK_BUNDLE required"]
    #[tokio::test(flavor = "multi_thread")]
    async fn g0_synthetic_restarts() {
        let lab = Lab::new();
        let origin = lab._dir.path().join("origin");
        let old_id = uuid::Uuid::new_v4().to_string();
        let fixture = Specimen::new("G0-B");
        generate(&lab, &fixture, &origin, &old_id, false).await;
        let saved = snapshot(&origin);
        for (label, tool_result_end, omit_after_image) in [
            ("past-thinking", false, false),
            ("result-end", true, false),
            ("missing-after-image", false, true),
        ] {
            let path = lab._dir.path().join(label);
            let id = uuid::Uuid::new_v4().to_string();
            let expected = expected_b_history(tool_result_end);
            let mut seed = fixture.history(tool_result_end, false);
            if omit_after_image {
                let blocks = seed[0]["content"].as_array_mut().unwrap();
                let before = blocks.len();
                blocks.retain(|block| block["text"] != AFTER_IMAGE);
                assert_eq!(blocks.len() + 1, before);
            }
            let tools = tool_specs(true);
            let mut replies = vec![vec![text(ANSWER)]];
            if !tool_result_end && !omit_after_image {
                replies.push(vec![text(NEXT_ANSWER)]);
            }
            let mock = Mock::scripted(replies).await;
            stage_b(&lab, &path, &id, &seed);
            assert_eq!(mock.requests().len(), 0);
            let (mut s, ledger) = lab
                .launch(
                    &mock,
                    &path,
                    &id,
                    true,
                    &tools,
                    json!({
                        "resumeResults": tool_result_end.then_some(RESULT_STEP),
                    }),
                )
                .await
                .unwrap();
            assert_eq!(
                mock.requests().len(),
                0,
                "loading the synthesized history must not infer"
            );
            assert!(audit(&path, "mcp_call").is_empty());
            assert_eq!(audit(&path, "mcp_catalog"), [json!(mcp_catalog(&tools))]);
            let b = g0_turn(
                &mut s,
                if tool_result_end {
                    RESULT_STEP
                } else {
                    BOUNDARY
                },
            )
            .await;
            let actual_id = b.iter().find_map(|f| match f {
                BridgeFrame::SessionInit { session_id, .. } => Some(session_id.as_str()),
                _ => None,
            });
            assert_eq!(actual_id, Some(id.as_str()));
            check_turn(&b, &[text(ANSWER)]);
            assert!(audit(&path, "mcp_call").is_empty());
            let sent = mock.requests();
            assert_eq!(sent.len(), 1);
            let input = if tool_result_end {
                json!([])
            } else {
                json!(BOUNDARY)
            };
            assert_eq!(
                audit(&path, "sdk_input"),
                [json!({"role":"user","content":input})]
            );
            if tool_result_end || omit_after_image {
                let wire = wire_messages(&sent[0]);
                assert_ne!(
                    wire, expected,
                    "{label}: G0 line 2 must reject this history"
                );
                assert_eq!(wire_catalog(&tools), wire_tools(&sent[0]));
                let mut difference = expected;
                let reason = if tool_result_end {
                    difference.extend([
                        message("assistant", &[text("No response requested.")]),
                        message("user", &[]),
                    ]);
                    "injected assistant sentinel + empty user"
                } else {
                    assert_eq!(
                        difference[0]["content"].as_array_mut().unwrap().remove(2),
                        text(AFTER_IMAGE)
                    );
                    "seed-only omission of host text after the user image"
                };
                assert_eq!(wire, difference);
                s.shutdown().await.unwrap();
                assert_ledger_clean(&ledger).await;
                assert_eq!(snapshot(&origin), saved);
                assert_eq!(mock.requests().len(), 1);
                assert!(audit(&path, "mcp_call").is_empty());
                eprintln!(
                    "G0 B-{label}: {old_id} -> {id}, new catalog, G0 line 2 failed: {reason}; no N"
                );
                continue;
            }
            assert_wire(&sent[0], &expected, &tools);
            check_turn(&g0_turn(&mut s, NEXT).await, &[text(NEXT_ANSWER)]);
            s.shutdown().await.unwrap();
            assert_ledger_clean(&ledger).await;
            assert_eq!(snapshot(&origin), saved);
            assert_eq!(
                audit(&path, "sdk_input"),
                [
                    json!({"role":"user","content":BOUNDARY}),
                    json!({"role":"user","content":NEXT}),
                ]
            );
            assert!(audit(&path, "mcp_call").is_empty());
            let sent = mock.requests();
            assert_eq!(sent.len(), 2);
            assert_next(&sent[0], &sent[1], &expected, &tools);
            eprintln!(
                "G0 B-{label}: {old_id} -> {id}, new catalog, cache={}/{} bytes",
                sent[1].cached_bytes, sent[0].prompt_bytes
            );
        }
    }
}

// ---- ordered user input blocks (1B-b2 1a) --------------------------------------------

mod block_input {
    use super::*;

    // A red 1×1 RGB PNG: small enough that the CLI sends it as it is.
    const SMALL_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAAD0lEQVR4AQEEAPv/AP8AAAMBAQCNHeWCAAAAAElFTkSuQmCC";

    /// A valid PNG of about 3.9 MB (stored deflate blocks of pseudo-random pixels): its
    /// base64 form is above one 4 MiB frame, and a damaged byte makes it undecodable.
    fn huge_png() -> Vec<u8> {
        const WIDTH: u32 = 1024;
        const HEIGHT: u32 = 1270;
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut raw = Vec::with_capacity((1 + 3 * WIDTH as usize) * HEIGHT as usize);
        for _ in 0..HEIGHT {
            raw.extend_from_slice(&[0u8]);
            for _ in 0..3 * WIDTH {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                raw.push((state >> 24) as u8);
            }
        }
        let mut zlib = vec![0x78, 0x01];
        let mut blocks = raw.chunks(65_535).peekable();
        while let Some(block) = blocks.next() {
            zlib.push(u8::from(blocks.peek().is_none()));
            zlib.extend_from_slice(&(block.len() as u16).to_le_bytes());
            zlib.extend_from_slice(&(!(block.len() as u16)).to_le_bytes());
            zlib.extend_from_slice(block);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for byte in &raw {
            a = (a + u32::from(*byte)) % 65_521;
            b = (b + a) % 65_521;
        }
        zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());
        let crc = |bytes: &[u8]| {
            let mut crc = 0xFFFF_FFFF_u32;
            for byte in bytes {
                crc ^= u32::from(*byte);
                for _ in 0..8 {
                    crc = if crc & 1 == 1 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        };
        let chunk = |out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let mut body = kind.to_vec();
            body.extend_from_slice(data);
            out.extend_from_slice(&body);
            out.extend_from_slice(&crc(&body).to_be_bytes());
        };
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut header = Vec::new();
        header.extend_from_slice(&WIDTH.to_be_bytes());
        header.extend_from_slice(&HEIGHT.to_be_bytes());
        header.extend_from_slice(&[8, 2, 0, 0, 0]);
        chunk(&mut png, b"IHDR", &header);
        chunk(&mut png, b"IDAT", &zlib);
        chunk(&mut png, b"IEND", &[]);
        png
    }

    /// The content blocks of the last user message of a Messages request, as the CLI sent it.
    fn last_user_blocks(body: &Value) -> Vec<Value> {
        let message = body["messages"]
            .as_array()
            .and_then(|messages| messages.iter().rev().find(|m| m["role"] == "user"))
            .expect("a user message");
        match &message["content"] {
            Value::String(text) => vec![json!({"type":"text","text":text})],
            Value::Array(blocks) => blocks.clone(),
            other => panic!("unexpected content {other}"),
        }
    }

    /// The cache markers the CLI moves from request to request are not input.
    fn without_cache_control(value: &Value) -> Value {
        match value {
            Value::Object(map) => Value::Object(
                map.iter()
                    .filter(|(key, _)| *key != "cache_control")
                    .map(|(key, value)| (key.clone(), without_cache_control(value)))
                    .collect(),
            ),
            Value::Array(items) => Value::Array(items.iter().map(without_cache_control).collect()),
            other => other.clone(),
        }
    }

    /// A short description of blocks for failure messages: no image data, cut text.
    fn outline(blocks: &[Value]) -> String {
        blocks
            .iter()
            .map(|b| match b["type"].as_str() {
                Some("text") => {
                    let text = b["text"].as_str().unwrap_or_default();
                    format!(
                        "text({} bytes: {:?})",
                        text.len(),
                        text.chars().take(24).collect::<String>()
                    )
                }
                Some("image") => format!(
                    "image({}, {} bytes)",
                    b["source"]["media_type"],
                    b["source"]["data"].as_str().map_or(0, str::len)
                ),
                other => format!("{other:?}"),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The CLI ends the last text block of an input with a newline; nothing else is added
    /// to the host's blocks.
    fn is_text(block: &Value, text: &str) -> bool {
        block["type"] == "text"
            && block["text"]
                .as_str()
                .is_some_and(|got| got == text || got.strip_suffix('\n') == Some(text))
    }

    // Given: a turn of text, an image and text
    // When: the core sends it as blocks to the resident bridge
    // Then: the SDK takes it as one user message whose blocks keep their order, and the
    // text and the image reach the upstream byte for byte; a following text-only turn
    // is unchanged.
    #[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
    #[tokio::test(flavor = "multi_thread")]
    async fn text_image_text_crosses_the_pipe_in_order_and_unchanged() {
        let mut rig = rig().await;
        // A text above one frame cannot reach the model (the CLI answers "Prompt is too long"),
        // so that case is covered where the stream is built and received; here the text
        // is the largest the CLI takes, in the UTF-8 the chunker must not split.
        let long = format!("長い文é{}", "😀日本語".repeat(14_000));
        rig.session
            .send_turn_blocks(
                "t1",
                &[
                    ToolContent::Text {
                        text: "before the picture".into(),
                    },
                    ToolContent::Image {
                        data: SMALL_PNG.into(),
                        mime_type: "image/png".into(),
                    },
                    ToolContent::Text { text: long.clone() },
                ],
            )
            .await
            .unwrap();
        let frames = until(&mut rig.session, |f| {
            matches!(f, BridgeFrame::TurnResult { .. })
        })
        .await;
        assert!(text_of(&frames).starts_with("Mock reply"), "{frames:#?}");
        let requests = rig.mock.requests();
        assert_eq!(requests.len(), 1);
        // What the host sent, checked on the wire from the host's own inputs: the order,
        // the text, the image's MIME type and bytes.
        let check_input = |blocks: &[Value]| {
            let image_at = blocks
                .iter()
                .position(|b| b["type"] == "image")
                .expect("an image");
            let find = |text: &str| {
                blocks
                    .iter()
                    .position(|b| is_text(b, text))
                    .unwrap_or_else(|| panic!("{text:.20} is missing: {}", outline(blocks)))
            };
            let (before, after) = (find("before the picture"), find(&long));
            assert!(
                before < image_at && image_at < after,
                "order: {}",
                outline(blocks)
            );
            assert_eq!(blocks[image_at]["source"]["type"], "base64");
            assert_eq!(blocks[image_at]["source"]["media_type"], "image/png");
            assert_eq!(blocks[image_at]["source"]["data"], SMALL_PNG);
        };
        let blocks = last_user_blocks(&requests[0].body);
        check_input(&blocks);

        // The turn after it is plain text: the earlier text, image and order are still the
        // prefix of its request, and the cache the input derived reuses all of the first
        // request's input (the long text keeps a hit on the shared preamble alone from
        // passing).
        let second = run_turn(&mut rig.session, "t2", "plain follow-up").await;
        assert!(text_of(&second).starts_with("Mock reply"));
        let requests = rig.mock.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].last_user_text.contains("plain follow-up"));
        let (first, next) = (&requests[0], &requests[1]);
        let carried = without_cache_control(&next.body["messages"]);
        let carried = carried.as_array().expect("messages");
        let sent_first = without_cache_control(&first.body["messages"]);
        let sent_first = sent_first.as_array().expect("messages");
        assert_eq!(
            carried[..sent_first.len()],
            sent_first[..],
            "the first request's messages are the exact prefix of the second"
        );
        check_input(&last_user_blocks(
            &json!({"messages": [carried[0].clone()]}),
        ));
        assert!(
            first.prompt_bytes > long.len(),
            "the first input carries the long text"
        );
        assert!(
            next.cached_bytes + 32 * mock::BYTES_PER_TOKEN >= first.prompt_bytes,
            "the follow-up reused {} of {} input bytes",
            next.cached_bytes,
            first.prompt_bytes
        );

        let tmp = PathBuf::from(rig.session.child_tmp_dir());
        let image =
            base64::engine::Engine::decode(&base64::engine::general_purpose::STANDARD, SMALL_PNG)
                .unwrap();
        if cfg!(target_os = "macos") {
            assert!(
                files_below(&tmp)
                    .iter()
                    .any(|file| std::fs::read(file).is_ok_and(|got| got == image)),
                "the CLI keeps the input image below its TMPDIR while the session runs"
            );
        }

        let ledger = rig.ledger.clone();
        rig.session.shutdown().await.unwrap();
        assert_ledger_clean(&ledger).await;
        if cfg!(target_os = "macos") {
            assert!(tmp.is_dir(), "the stable path stays");
            assert_eq!(
                files_below(&tmp),
                Vec::<PathBuf>::new(),
                "nothing outlasts the launch"
            );
        }
    }

    fn files_below(dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    pending.push(path);
                } else {
                    found.push(path);
                }
            }
        }
        found
    }

    // Given: an image whose base64 form is above one 4 MiB frame, between two texts
    // When: the core sends it as a turn
    // Then: it crosses the pipe in chunks and the CLI decodes it as a picture (a lost,
    // repeated or reordered byte would break the PNG), after the text that precedes it and
    // before the text that follows it. The CLI re-encodes a large image, so its bytes on
    // the wire are the CLI's; the transfer's integrity is what is shown here.
    #[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
    #[tokio::test(flavor = "multi_thread")]
    async fn an_image_above_one_frame_reaches_the_cli_as_a_decodable_picture() {
        use base64::Engine as _;
        let data = base64::engine::general_purpose::STANDARD.encode(huge_png());
        assert!(
            data.len() > 4 * 1024 * 1024,
            "above one frame: {}",
            data.len()
        );
        let mut rig = rig().await;
        rig.session
            .send_turn_blocks(
                "t1",
                &[
                    ToolContent::Text {
                        text: "above".into(),
                    },
                    ToolContent::Image {
                        data,
                        mime_type: "image/png".into(),
                    },
                    ToolContent::Text {
                        text: "below".into(),
                    },
                ],
            )
            .await
            .unwrap();
        let frames = until(&mut rig.session, |f| {
            matches!(f, BridgeFrame::TurnResult { .. })
        })
        .await;
        assert!(
            matches!(
                frames.last(),
                Some(BridgeFrame::TurnResult {
                    is_error: false,
                    ..
                })
            ),
            "{frames:#?}"
        );
        let requests = rig.mock.requests();
        assert_eq!(requests.len(), 1);
        let blocks = last_user_blocks(&requests[0].body);
        let at = |what: &dyn Fn(&Value) -> bool| blocks.iter().position(what).unwrap();
        eprintln!("wire blocks: {}", outline(&blocks));
        let above = at(&|b| is_text(b, "above"));
        let image = at(&|b| b["type"] == "image");
        let below = at(&|b| is_text(b, "below"));
        assert!(above < image && image < below, "order: {blocks:#?}");
        assert_eq!(blocks[image]["source"]["type"], "base64");
        assert_eq!(
            blocks[image]["source"]["media_type"], "image/jpeg",
            "the CLI decoded the PNG and re-encoded it, so every byte of it arrived"
        );
        let ledger = rig.ledger.clone();
        rig.session.shutdown().await.unwrap();
        assert_ledger_clean(&ledger).await;
    }

    // Given: no turn is running
    // When: an image is queued for the running turn
    // Then: the bridge rejects it after the whole stream arrived, sends nothing upstream,
    // and the session goes on to serve a normal turn.
    #[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_that_cannot_start_a_turn_is_rejected_whole() {
        let mut rig = rig().await;
        rig.session
            .queue_input_blocks(
                "q1",
                &[ToolContent::Image {
                    data: SMALL_PNG.into(),
                    mime_type: "image/png".into(),
                }],
            )
            .await
            .unwrap();
        let frames = until(&mut rig.session, |f| {
            matches!(f, BridgeFrame::Rejected { .. })
        })
        .await;
        assert!(matches!(
            frames.last(),
            Some(BridgeFrame::Rejected { reason, .. }) if reason == "no_turn_in_progress"
        ));
        let turn = run_turn(&mut rig.session, "t1", "still alive").await;
        assert!(text_of(&turn).starts_with("Mock reply"));
        assert_eq!(
            rig.mock.requests().len(),
            1,
            "the rejected input sent nothing"
        );
        let ledger = rig.ledger.clone();
        rig.session.shutdown().await.unwrap();
        assert_ledger_clean(&ledger).await;
    }
}
