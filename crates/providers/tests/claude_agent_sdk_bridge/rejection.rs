//! A tool batch outside the host catalog, rejected by the Claude Code CLI itself (ADR 0048,
//! "Calls outside the catalog"): what the bridge reports, what it never lets through, and how it
//! holds and releases the CLI. Offline, against the loopback mock, with the observing bundle
//! (`nix build .#claude-agent-sdk-bridge-mcp-observed`; its output is `EVORCH_CLAUDE_AGENT_SDK_BUNDLE`
//! for these tests).

use super::*;

/// The JSON lines the observing bundle wrote under the session's directories.
fn observed(root: &Path, file: &str) -> Vec<Value> {
    observer_files(root, file)
        .iter()
        .flat_map(|path| {
            std::fs::read_to_string(path)
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .map(|line| serde_json::from_str(&line).expect("observer line"))
        .collect()
}

fn observer_files(root: &Path, file: &str) -> Vec<PathBuf> {
    fn find(dir: &Path, file: &str, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                find(&path, file, out);
            } else if path.file_name().is_some_and(|name| name == file)
                && path
                    .parent()
                    .is_some_and(|parent| parent.ends_with("evorch-observer"))
            {
                out.push(path);
            }
        }
    }
    let mut paths = Vec::new();
    find(root, file, &mut paths);
    paths
}

/// The observer directory of the session (it exists once the CLI listed the host tools).
fn observer_dir(root: &Path) -> PathBuf {
    observer_files(root, "tools-list.jsonl")
        .first()
        .and_then(|path| path.parent())
        .expect("the observer directory")
        .to_path_buf()
}

/// Frames up to the batch the bridge holds, or the end of the turn.
async fn until_held(session: &mut BridgeSession) -> Vec<BridgeFrame> {
    until(session, |f| {
        matches!(
            f,
            BridgeFrame::ForeignRejected { .. }
                | BridgeFrame::TurnResult { .. }
                | BridgeFrame::Fatal { .. }
        )
    })
    .await
}

fn rejected(
    frames: &[BridgeFrame],
) -> (
    String,
    Vec<providers::provider::claude_agent_sdk::RejectedCall>,
) {
    match frames.last() {
        Some(BridgeFrame::ForeignRejected {
            message_id, calls, ..
        }) => (message_id.clone(), calls.clone()),
        other => panic!("expected a held rejection, got {other:?}\n{frames:#?}"),
    }
}

const PREFIX: &str = "<tool_use_error>Error: No such tool available: ";

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_batch_is_reported_once_with_nothing_run_and_released_once() {
    let mut rig = rig().await;
    let turns: [(&str, &[&str]); 5] = [
        (r#"[call-tool:!GetTask:{"id":"1"}]"#, &["GetTask"]),
        (r#"[call-tool:!Bash:{"command":"ls"}]"#, &["Bash"]),
        (r#"[call-tool:!Read:{"file_path":"/x"}]"#, &["Read"]),
        (r#"[call-tool:nothere:{"a":1}]"#, &["mcp__evorch__nothere"]),
        (
            r#"[call-many:[{"name":"!Bash","input":{"command":"ls"}},{"name":"!Zork","input":{}}]]"#,
            &["Bash", "Zork"],
        ),
    ];
    let mut requests = 0;
    for (index, (text, names)) in turns.iter().enumerate() {
        let id = format!("t{}", index + 1);
        rig.session.send_turn(&id, text).await.unwrap();
        let frames = until_held(&mut rig.session).await;
        let (message_id, calls) = rejected(&frames);
        // Exactly the finalized batch, answered with the CLI's own text.
        let completed: Vec<(String, String, Value)> = frames
            .iter()
            .filter_map(|frame| match frame {
                BridgeFrame::Completed { content, .. } => Some(
                    content
                        .iter()
                        .filter(|block| block["type"] == "tool_use")
                        .map(|block| {
                            (
                                block["id"].as_str().unwrap().to_owned(),
                                block["name"].as_str().unwrap().to_owned(),
                                block["input"].clone(),
                            )
                        }),
                ),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(
            completed,
            calls
                .iter()
                .map(|call| (call.call_id.clone(), call.name.clone(), call.input.clone()))
                .collect::<Vec<_>>(),
            "{text}"
        );
        assert_eq!(
            calls
                .iter()
                .map(|call| call.name.as_str())
                .collect::<Vec<_>>(),
            names.to_vec(),
            "{text}"
        );
        assert!(
            calls.iter().all(|call| call.is_error
                && call.content.starts_with(PREFIX)
                && call.content.ends_with("</tool_use_error>")),
            "{calls:?}"
        );
        assert!(
            !frames
                .iter()
                .any(|frame| matches!(frame, BridgeFrame::ToolCall { .. })),
            "nothing is dispatched: {frames:#?}"
        );
        requests += 1;
        assert_eq!(rig.mock.requests().len(), requests, "held at {text}");
        assert!(observed(rig._dir.path(), "mcp-received.jsonl").is_empty());
        assert!(observed(rig._dir.path(), "mcp-calls.jsonl").is_empty());
        // Released once: one more request, the turn's closing text.
        rig.session.release_batch(&message_id).await.unwrap();
        let after = until(&mut rig.session, |f| {
            matches!(
                f,
                BridgeFrame::TurnResult { .. } | BridgeFrame::Fatal { .. }
            )
        })
        .await;
        assert!(
            matches!(
                after.last(),
                Some(BridgeFrame::TurnResult {
                    is_error: false,
                    ..
                })
            ),
            "{after:#?}"
        );
        requests += 1;
        assert_eq!(rig.mock.requests().len(), requests, "released at {text}");
        let seen = rig.mock.requests();
        let released = &seen[requests - 1].tool_results;
        // The history of the turns before rides along; the batch's results are its tail.
        let released = &released[released.len() - calls.len()..];
        for (seen, call) in released.iter().zip(&calls) {
            assert_eq!(
                (seen.id.as_str(), seen.is_error),
                (call.call_id.as_str(), true)
            );
            assert!(seen.text.starts_with(PREFIX), "{}", seen.text);
        }
    }
    let log = observed(rig._dir.path(), "mcp-released.jsonl");
    assert_eq!(log.len(), turns.len(), "the observer saw each release");
    rig.session.shutdown().await.unwrap();
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn input_queued_during_a_hold_is_taken_by_the_one_request_after_the_release() {
    let mut rig = rig().await;
    rig.session
        .send_turn("t1", r#"[call-tool:!GetTask:{"id":"1"}]"#)
        .await
        .unwrap();
    let (message_id, _) = rejected(&until_held(&mut rig.session).await);
    rig.session
        .queue_input("i1", "queued-marker-77")
        .await
        .unwrap();
    rig.session.release_batch(&message_id).await.unwrap();
    let after = until(&mut rig.session, |f| {
        matches!(
            f,
            BridgeFrame::TurnResult { .. } | BridgeFrame::Fatal { .. }
        )
    })
    .await;
    assert!(
        after
            .iter()
            .any(|f| matches!(f, BridgeFrame::InputConsumed { input_id } if input_id == "i1")),
        "{after:#?}"
    );
    let seen = rig.mock.requests();
    assert_eq!(seen.len(), 2, "exactly one request after the release");
    assert!(
        seen[1].body.to_string().contains("queued-marker-77"),
        "the marker rides on the one request after the release"
    );
    rig.session.shutdown().await.unwrap();
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn retiring_a_held_rejection_with_input_queued_sends_nothing_more() {
    let mut rig = rig().await;
    let pids: Vec<u32> = descendants(&rig.session).iter().map(|p| p.pid).collect();
    rig.session
        .send_turn("t1", r#"[call-tool:!GetTask:{"id":"1"}]"#)
        .await
        .unwrap();
    rejected(&until_held(&mut rig.session).await);
    rig.session
        .queue_input("i1", "queued-marker-78")
        .await
        .unwrap();
    rig.session
        .retire()
        .await
        .expect("the tree is confirmed gone");
    assert_all_gone(&pids).await;
    assert_eq!(
        rig.mock.requests().len(),
        1,
        "the CLI never sent another request"
    );
    assert_ledger_clean(&rig.ledger).await;
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_shutdown_during_a_hold_kills_the_cli_before_any_followup_inference() {
    let mut rig = rig().await;
    let pids: Vec<u32> = descendants(&rig.session).iter().map(|p| p.pid).collect();
    rig.session
        .send_turn("t1", r#"[call-tool:!GetTask:{"id":"1"}]"#)
        .await
        .unwrap();
    rejected(&until_held(&mut rig.session).await);
    rig.session.shutdown().await.unwrap();
    assert_all_gone(&pids).await;
    assert_eq!(rig.mock.requests().len(), 1);
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_mixed_batch_stops_the_session_with_no_further_request() {
    let mut rig = rig().await;
    let pids: Vec<u32> = descendants(&rig.session).iter().map(|p| p.pid).collect();
    // The mock answers a many-calls marker only after a first message.
    run_turn(&mut rig.session, "t0", "hello").await;
    rig.session
        .send_turn(
            "t1",
            r#"[call-many:[{"name":"!Bash","input":{"command":"ls"}},{"name":"read_file","input":{"path":"a.txt"}}]]"#,
        )
        .await
        .unwrap();
    // The batch hook runs only once every call of the batch is answered, so the host call of the
    // mixed batch is answered here. The product never gets this far: it refuses a mixed batch at
    // its `Completed` frame (provider tests P1, R9).
    let frames = until(&mut rig.session, |f| {
        matches!(f, BridgeFrame::ToolCall { .. } | BridgeFrame::Fatal { .. })
    })
    .await;
    let Some(BridgeFrame::ToolCall { call_id, .. }) = frames.last() else {
        panic!("expected the host call: {frames:#?}")
    };
    let call_id = call_id.clone();
    rig.session
        .reply_tool(
            &call_id,
            vec![ToolContent::Text {
                text: "read".into(),
            }],
            false,
        )
        .await
        .unwrap();
    let frames = until(&mut rig.session, |f| {
        matches!(
            f,
            BridgeFrame::Fatal { .. } | BridgeFrame::ForeignRejected { .. }
        )
    })
    .await;
    let Some(BridgeFrame::Fatal { code, .. }) = frames.last() else {
        panic!("expected the session to stop: {frames:#?}")
    };
    assert_eq!(code, "rejection_gate", "{frames:#?}");
    drain_to_eof(&mut rig.session).await;
    assert_exited_but_launcher(&rig.session, &pids).await;
    assert_eq!(
        rig.mock.requests().len(),
        2,
        "no inference after a mixed batch"
    );
    rig.session.kill().await.unwrap();
    assert_all_gone(&pids).await;
    assert_ledger_clean(&rig.ledger).await;
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_batch_hook_ends_the_turn_with_no_further_request() {
    let mut rig = rig().await;
    // The observer's control: the gate fails (throws) before it decides anything.
    std::fs::write(
        observer_dir(rig._dir.path()).join("force-hook-failure"),
        b"",
    )
    .unwrap();
    rig.session
        .send_turn("t1", r#"[call-tool:!GetTask:{"id":"1"}]"#)
        .await
        .unwrap();
    let mut frames = Vec::new();
    loop {
        match tokio::time::timeout(WAIT, rig.session.next_frame()).await {
            Ok(Ok(frame)) => {
                let end = matches!(
                    frame,
                    BridgeFrame::TurnResult { .. } | BridgeFrame::Fatal { .. }
                );
                frames.push(frame);
                if end {
                    break;
                }
            }
            Ok(Err(_)) => break,
            Err(_) => panic!("timed out: {frames:#?}"),
        }
    }
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame, BridgeFrame::ForeignRejected { .. })),
        "{frames:#?}"
    );
    assert_eq!(
        rig.mock.requests().len(),
        1,
        "no inference after a hook failure"
    );
    rig.session.kill().await.unwrap();
    assert_ledger_clean(&rig.ledger).await;
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn host_batches_pass_the_gate_with_one_request_each() {
    let mut rig = rig().await;
    rig.session
        .send_turn("t1", r#"[call-tool:read_file:{"path":"a.txt"}]"#)
        .await
        .unwrap();
    let frames = until(&mut rig.session, |f| {
        matches!(f, BridgeFrame::ToolCall { .. })
    })
    .await;
    let Some(BridgeFrame::ToolCall { call_id, .. }) = frames.last() else {
        unreachable!()
    };
    let call_id = call_id.clone();
    rig.session
        .reply_tool(
            &call_id,
            vec![ToolContent::Text {
                text: "approved-a".into(),
            }],
            false,
        )
        .await
        .unwrap();
    until(&mut rig.session, |f| {
        matches!(f, BridgeFrame::TurnResult { .. })
    })
    .await;
    let seen = rig.mock.requests();
    assert_eq!(seen.len(), 2);
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame, BridgeFrame::ForeignRejected { .. }))
    );
    assert_eq!(
        seen[0].tools, seen[1].tools,
        "the tool catalog is unchanged"
    );
    assert!(observed(rig._dir.path(), "mcp-released.jsonl").is_empty());
    rig.session.shutdown().await.unwrap();
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn the_hello_names_the_pinned_sdk_bytes() {
    let rig = rig().await;
    let identity = rig.session.identity();
    let pin: Value = serde_json::from_str(include_str!(
        "../../../../sidecars/claude-agent-sdk/pin.json"
    ))
    .unwrap();
    assert_eq!(
        identity.sdk_sha256,
        pin["sdk"]["sdkMjsSha256"].as_str().unwrap()
    );
    assert_eq!(PROTOCOL_VERSION, 15);
    rig.session.shutdown().await.unwrap();
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_outside_the_catalog_after_a_host_result_is_held_and_released_once() {
    let mut rig = rig().await;
    rig.session
        .send_turn(
            "t1",
            r#"[then-foreign] [call-tool:read_file:{"path":"a.txt"}]"#,
        )
        .await
        .unwrap();
    let frames = until(&mut rig.session, |f| {
        matches!(f, BridgeFrame::ToolCall { .. })
    })
    .await;
    let Some(BridgeFrame::ToolCall { call_id, .. }) = frames.last() else {
        unreachable!()
    };
    let call_id = call_id.clone();
    rig.session
        .reply_tool(
            &call_id,
            vec![ToolContent::Text {
                text: "approved-a".into(),
            }],
            false,
        )
        .await
        .unwrap();
    let (message_id, calls) = rejected(&until_held(&mut rig.session).await);
    assert_eq!(
        calls
            .iter()
            .map(|call| call.name.as_str())
            .collect::<Vec<_>>(),
        ["GetTask"]
    );
    assert_eq!(rig.mock.requests().len(), 2, "held after the host result");
    for file in ["mcp-received.jsonl", "mcp-calls.jsonl"] {
        let seen = observed(rig._dir.path(), file);
        assert_eq!(seen.len(), 1, "only the host call reached MCP: {file}");
        assert!(
            seen[0].to_string().contains("read_file"),
            "{file}: {seen:?}"
        );
    }
    assert!(observed(rig._dir.path(), "mcp-released.jsonl").is_empty());
    rig.session.release_batch(&message_id).await.unwrap();
    until(&mut rig.session, |f| {
        matches!(
            f,
            BridgeFrame::TurnResult { .. } | BridgeFrame::Fatal { .. }
        )
    })
    .await;
    assert_eq!(
        rig.mock.requests().len(),
        3,
        "one request after the release"
    );
    assert_eq!(observed(rig._dir.path(), "mcp-released.jsonl").len(), 1);
    assert_eq!(observed(rig._dir.path(), "mcp-calls.jsonl").len(), 1);
    rig.session.shutdown().await.unwrap();
}
