use super::*;

const CHILD_REPORT: &str = "terminal report from the foreground child";

#[derive(Default)]
struct Gate {
    started: Notify,
    release: Notify,
}

#[derive(Default)]
struct GatedReads {
    child: Gate,
    parent: Gate,
}

#[async_trait::async_trait]
impl Tool for GatedReads {
    fn name(&self) -> &'static str {
        BulkRead.name()
    }

    fn schema(&self) -> Value {
        BulkRead.schema()
    }

    fn permissions(&self) -> Permissions {
        BulkRead.permissions()
    }

    async fn execute(&self, input: Value) -> Result<ToolResult, ToolError> {
        let gate = match input["index"].as_u64().unwrap() {
            0 => Some(&self.child),
            1 => Some(&self.parent),
            _ => None,
        };
        if let Some(gate) = gate {
            gate.started.notify_one();
            gate.release.notified().await;
        }
        Ok(ToolResult::success("controlled read finished"))
    }
}

fn foreground_call() -> ScriptedResponse {
    call(
        "foreground-child",
        "delegate",
        json!({"target":{"role":"worker"},"prompt":"Foreground work"}),
    )
}

fn items(request: &Value) -> &[Value] {
    request
        .get("messages")
        .or_else(|| request.get("input"))
        .unwrap()
        .as_array()
        .unwrap()
}

fn result_index(request: &Value, id: &str) -> usize {
    items(request)
        .iter()
        .position(|item| {
            item["role"] == "tool" && item["tool_call_id"] == id
                || item["type"] == "function_call_output" && item["call_id"] == id
        })
        .unwrap_or_else(|| panic!("missing wire result {id}"))
}

pub(super) fn result_body(request: &Value, id: &str) -> Value {
    let item = &items(request)[result_index(request, id)];
    let body = item.get("content").or_else(|| item.get("output")).unwrap();
    serde_json::from_str(body.as_str().unwrap()).unwrap()
}

async fn interrupted_foreground_wire(wire: Wire, idle: bool) {
    let read = Arc::new(GatedReads::default());
    let mut f = Fixture::new_with_read(wire, read.clone()).await;
    let start = f.requests().len();
    f.h.mock.enqueue(vec![
        foreground_call(),
        read_response(0),
        if idle {
            text_response("idle until terminal report")
        } else {
            read_response(1)
        },
    ]);
    f.h.runtime
        .send_message(f.lead, "Start a foreground delegate".into())
        .unwrap();
    read.child.started.notified().await;
    f.events
        .extend(through_phase(&mut f.h.receiver, f.lead, AgentRunPhase::Waiting).await);
    let child =
        f.h.runtime
            .list_agents()
            .into_iter()
            .find(|run| run.parent_run_id == Some(f.lead))
            .unwrap()
            .run_id;
    f.report(0, event_bus::LaneStatus::Ready, 15);
    assert_eq!(
        f.h.runtime
            .drive_lane_deliveries(&f.host.thread)
            .await
            .unwrap(),
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    if idle {
        f.events
            .extend(through_phase(&mut f.h.receiver, f.lead, AgentRunPhase::Waiting).await);
    } else {
        read.parent.started.notified().await;
    }
    #[cfg(feature = "recovery-test-support")]
    let (synthetic_secret, provider_report) = {
        let secret = format!("ghp_{}", "A".repeat(36));
        f.h.runtime
            .seed_terminal_output_for_test(child, format!("{CHILD_REPORT} {secret}"));
        (secret, "child provider finished")
    };
    #[cfg(not(feature = "recovery-test-support"))]
    let provider_report = CHILD_REPORT;
    f.h.mock.enqueue(vec![
        text_response(provider_report),
        read_response(2),
        text_response("observed the foreground completion"),
    ]);
    read.child.release.notify_one();
    f.events
        .extend(through_phase(&mut f.h.receiver, child, AgentRunPhase::Done).await);
    // Terminal publication and mailbox enqueue share the registry lock.
    assert_eq!(
        f.h.runtime.inspect_agent(child).unwrap().phase,
        AgentRunPhase::Done
    );
    if idle {
        f.events
            .extend(through_phase(&mut f.h.receiver, f.lead, AgentRunPhase::Running).await);
    } else {
        read.parent.release.notify_one();
    }
    f.events
        .extend(through_phase(&mut f.h.receiver, f.lead, AgentRunPhase::Waiting).await);
    let requests = f.requests();
    let [_, interrupted, delivered, following] = &requests[start..] else {
        panic!("expected delegate, interrupted result, report and follow-up requests");
    };
    let interrupted_result = result_body(interrupted, "foreground-child");
    assert_eq!(interrupted_result["phase"], "Running");
    assert!(
        interrupted_result["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["kind"] == "lane")
    );
    assert_eq!(interrupted.to_string().matches(CHILD_REPORT).count(), 0);
    for request in [delivered, following] {
        #[cfg(feature = "recovery-test-support")]
        assert!(!request.to_string().contains(&synthetic_secret));
        assert_eq!(result_body(request, "foreground-child"), interrupted_result);
        let positions: Vec<_> = items(request)
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                let encoded = item.to_string();
                (encoded.contains("[agent-message") && encoded.contains(CHILD_REPORT)).then_some(i)
            })
            .collect();
        let [position] = positions[..] else {
            panic!("child notice must occur exactly once")
        };
        #[cfg(feature = "recovery-test-support")]
        assert!(
            items(request)[position]
                .to_string()
                .contains("[REDACTED:github-token]")
        );
        let last_call = if idle { "foreground-child" } else { "call-1" };
        assert!(position > result_index(request, last_call));
    }
    f.verify(0);
    assert_eq!(f.h.mock.remaining_scripts(), 0);
    f.h.runtime.cancel_subtree(f.lead).unwrap();
    f.h.runtime.wait(f.lead).await.unwrap();
}

#[tokio::test]
async fn foreground_lane_interruption_appends_completion_after_running_tool_batch() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        interrupted_foreground_wire(wire, false).await;
    }
}

#[tokio::test]
async fn foreground_lane_interruption_wakes_idle_parent_without_replacing_history() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        interrupted_foreground_wire(wire, true).await;
    }
}

#[tokio::test]
async fn foreground_or_lone_wait_presents_bounded_child_snapshot_without_an_automatic_notice() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        for foreground in [true, false] {
            let read = Arc::new(GatedReads::default());
            let mut h = harness_with_wire(
                wire,
                vec![
                    if foreground {
                        foreground_call()
                    } else {
                        read_response(1)
                    },
                    read_response(0),
                ],
                1_000_000,
                read.clone(),
                Vec::new(),
                None,
                0.9,
                |_| {},
            );
            h.runtime = h.runtime.with_sequential_run_ids();
            let prompt = "Lead coordinating the in-band completion";
            let parent = h.runtime.delegate_background(
                Role::Orchestrator,
                prompt.into(),
                RunConfig::default(),
            );
            if !foreground {
                read.parent.started.notified().await;
                h.runtime
                    .delegate_background_as_child(
                        parent,
                        Role::Worker,
                        "Background work for explicit wait",
                        RunConfig::default(),
                    )
                    .unwrap();
            }
            read.child.started.notified().await;
            if !foreground {
                h.mock.enqueue(vec![call(
                    "observe-child",
                    "wait",
                    json!({"run_id":"run-2"}),
                )]);
                read.parent.release.notify_one();
            }
            let mut events = through_phase(&mut h.receiver, parent, AgentRunPhase::Waiting).await;
            let output = format!("{CHILD_REPORT} {}", "試".repeat(1500));
            h.mock.enqueue(vec![
                text_response(&output),
                call("reread-child", "run_output", json!({"run_id":"run-2"})),
                text_response("verified result"),
            ]);
            read.child.release.notify_one();
            events.extend(through_phase(&mut h.receiver, parent, AgentRunPhase::Done).await);
            let requests = h
                .mock
                .recorded_requests()
                .into_iter()
                .filter(|r| {
                    r.path == wire.path()
                        && items(&r.body)
                            .iter()
                            .any(|m| m.to_string().contains(prompt))
                })
                .map(|r| r.body)
                .collect::<Vec<_>>();
            let id = if foreground {
                "foreground-child"
            } else {
                "observe-child"
            };
            let last = &requests[requests.len() - 2..];
            let result = result_body(&last[0], id);
            let snapshot = if foreground {
                &result
            } else {
                &result["runs"][0]
            };
            let full = result_body(&last[1], "reread-child");
            assert_eq!(snapshot["phase"], "Done");
            assert_eq!(snapshot["output_bytes"], output.len());
            assert_eq!(snapshot["output_ref"], full["output_ref"]);
            assert_eq!(snapshot["output_bytes"], full["output_bytes"]);
            assert_eq!(full["output"], output);
            assert_eq!(snapshot["output_truncated"], true);
            let preview = snapshot["output"].as_str().unwrap();
            assert!(preview.starts_with(CHILD_REPORT));
            assert!(preview.len() < output.len());
            assert_eq!(result_body(&last[1], id), result);
            assert!(
                requests
                    .iter()
                    .all(|r| !r.to_string().contains("[agent-message"))
            );
            assert_eq!(h.mock.remaining_scripts(), 0);
            let usage = completed_requests(&events, parent);
            assert_eq!(usage.len(), requests.len());
            for ((previous, next), usage) in requests
                .iter()
                .zip(requests.iter().skip(1))
                .zip(usage.windows(2))
            {
                assert_append_only(wire.protocol(), previous, next).unwrap();
                assert_eq!(previous["tools"], next["tools"]);
                assert!(usage[0].0 > 0 && usage[1].1 >= usage[0].0);
            }
        }
    }
}
