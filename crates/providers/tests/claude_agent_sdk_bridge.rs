//! PR 1A-ii / 1A-iii: the product sandbox, egress relay and resident bridge, run
//! for real against a loopback TLS stand-in for the upstream (no real account,
//! no real Anthropic traffic; dummy credential only).
//!
//! Needs bubblewrap with user namespaces and the pinned bundle:
//!
//! ```text
//! nix build .#claude-agent-sdk-bridge --out-link $TMPDIR/bridge
//! EVORCH_CLAUDE_AGENT_SDK_BUNDLE=$TMPDIR/bridge cargo nextest run -p providers \
//!     --test claude_agent_sdk_bridge --run-ignored only --no-capture
//! ```

#![cfg(target_os = "linux")]

#[path = "claude_agent_sdk_bridge/mock.rs"]
mod mock;
#[path = "claude_agent_sdk_bridge/tree.rs"]
mod tree;

use std::{
    collections::BTreeSet,
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use mock::Mock;
use providers::provider::claude_agent_sdk::{
    BridgeBundle, BridgeConfig, BridgeError, BridgeFrame, BridgeSession, CatalogTool,
    LoopbackUpstream, ToolContent,
};
use sandbox::{
    ChildKind, SpawnLedger,
    egress::{Connector, EgressPolicy, EgressRelay},
    inference::InferenceSandbox,
    owned::OwnedChild,
};
use serde_json::{Value, json};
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
    let dir = private_dir();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let ledger = SpawnLedger::new();
    let mut config = BridgeConfig::offline(
        bundle(),
        dir.path().join("session"),
        "claude-sonnet-4-6".to_owned(),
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
    assert!(requests.iter().all(|r| r.model == "claude-sonnet-4-6"));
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
    assert_all_gone(&pids).await;
    assert_eq!(
        rig.mock.requests().len(),
        1,
        "no inference after the timeout"
    );
    rig.session.kill().await.unwrap();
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
    assert_eq!(
        rig.session.identity().isolation.interfaces,
        vec!["lo".to_owned()]
    );
    assert!(
        rig.session
            .identity()
            .isolation
            .direct
            .values()
            .all(|outcome| outcome == "ENETUNREACH")
    );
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
    let dir = private_dir();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let ledger = SpawnLedger::new();
    // A Unix socket path longer than sun_path: the relay socket cannot be created.
    let work_dir = dir.path().join("s".repeat(120));
    let config = BridgeConfig::offline(
        bundle(),
        work_dir.clone(),
        "claude-sonnet-4-6".to_owned(),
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
        Some(bundle.loader().to_path_buf()),
        config_dir,
        relay.socket_path().to_path_buf(),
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

/// A bundle whose bridge is an older build: it greets with protocol 1 and nothing more.
/// The real bundle's Node, loader and read-only closure are reused; its entry point and
/// "CLI" are stand-ins inside a directory of their own.
fn old_bridge_bundle(dir: &Path) -> BridgeBundle {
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
  type: "hello", protocol: 1, bridge: "1", node: process.version,
  sdk: process.env.STUB_SDK, claude_code: process.env.STUB_CLI,
  isolation: { interfaces: ["lo"], direct: {} },
}));
const head = Buffer.alloc(4);
head.writeUInt32BE(body.length);
process.stdout.write(Buffer.concat([head, body]));
process.stdin.on("data", () => process.exit(0));
process.stdin.on("end", () => process.exit(0));
"#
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
    manifest["ro_paths"]
        .as_array_mut()
        .unwrap()
        .push(json!(dir));
    std::fs::write(dir.join("bundle.json"), manifest.to_string()).unwrap();
    BridgeBundle::open(dir).expect("the stand-in bundle")
}

// Given: a bridge bundle built before the frame protocol changed (it says protocol 1)
// When: the core starts a session with it
// Then: the start is refused at the handshake with the rebuild instructions, before any
// frame is sent; nothing reaches the upstream and no process outlives the attempt.
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_bundle_of_the_previous_protocol_is_refused_before_anything_is_sent() {
    let stub_dir = private_dir();
    let old = old_bridge_bundle(stub_dir.path());
    let mock = Mock::start().await;
    let dir = private_dir();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let ledger = SpawnLedger::new();
    let config = BridgeConfig::offline(
        old,
        dir.path().join("session"),
        "claude-sonnet-4-6".to_owned(),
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
        message.contains("protocol 1")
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
