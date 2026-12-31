//! ADR 0048 b2 5c-U: a run that stopped at a safe point (`ToolsApplied`) after a tool batch that
//! finished on the host, while the SDK session never received the results. The restart replaces
//! the history once by a host checkpoint and a new session takes the run over, with no wake,
//! under the restart's own boundary. `BeforeModelRequest` is the same state under another name:
//! its saved name cannot be set from a test without the seal of the stop refusing it (and a real
//! stop there is a window of milliseconds), so it is covered by unit tests of the runtime and of
//! the SDK client.
use super::*;
use claude_agent_sdk_support::no_boundary::allowance_used;

/// A run on the SDK backend whose last step called `read`, held for approval when the core is
/// asked to stop.
pub(super) struct Held {
    pub(super) rig: Rig,
    pub(super) run: RunId,
    pub(super) original: Recorded,
    pub(super) registry: Arc<sandbox::approval::ApprovalRegistry>,
    /// The approval requests of the run, followed from before the first one.
    pub(super) asked: event_bus::EventReceiver,
    pub(super) sent_before: usize,
    /// The calls the old session made and never got a result for, in its order, and the first.
    pub(super) calls: Vec<String>,
    pub(super) call: String,
    pub(super) old_session: String,
    pub(super) old_copy: std::path::PathBuf,
    pub(super) old_lists: Vec<Value>,
}

pub(super) async fn held() -> Held {
    held_with(1).await
}

/// A run whose last step made `count` calls (one or two), held for approval in turn.
async fn held_with(count: usize) -> Held {
    held_marked(count, "").await
}

/// [`held_with`] for a goal that starts with `marker` (a marker of the mock that only B, which
/// carries the checkpoint, answers).
async fn held_marked(count: usize, marker: &str) -> Held {
    let mut registry = None;
    let configure = gate_on_read(&mut registry);
    let rig = Rig::start_observing_mcp_with(configure)
        .await
        .with_storage();
    let registry = registry.unwrap();
    let mut events = rig.bus.subscribe();
    let mut asked = rig.bus.subscribe();
    let run = rig
        .runtime
        .delegate_chat(
            THREAD,
            runtime::Role::Worker,
            format!(
                r#"go {marker}[{}:{READ}:{{"path":"a.txt"}}]"#,
                if count == 1 { "call-tool" } else { "call-two" }
            ),
            run_config(),
        )
        .unwrap();
    until_approval(&mut events).await;
    until_approval(&mut asked).await;
    held_of(rig, run, registry, asked, count, 0, 0)
}

/// The run held for approval, read from what it stored: `earlier` is the number of turns that
/// ran before the held step and `earlier_executed` the number of calls of the fixture's host tools
/// among them.
pub(super) fn held_of(
    rig: Rig,
    run: RunId,
    registry: Arc<sandbox::approval::ApprovalRegistry>,
    asked: event_bus::EventReceiver,
    count: usize,
    earlier: usize,
    earlier_executed: usize,
) -> Held {
    let original = rig.mock.requests().last().unwrap().clone();
    let sent_before = rig.mock.requests().len();
    assert_eq!(sent_before, 1 + 2 * earlier);
    assert_eq!(rig.executed.count(), earlier_executed, "the call is held");
    let old_copy = rig.copy_of(run).expect("the run has a copy");
    let record = binding_of(&old_copy);
    assert_eq!(record["sdk"], Value::Null, "the SDK confirmed no position");
    let calls: Vec<String> = record["pending"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(calls.len(), count, "the calls open in the old session");
    let call = calls[0].clone();
    Held {
        old_session: record["session_id"].as_str().unwrap().to_owned(),
        old_lists: mcp_lists(&old_copy),
        old_copy,
        rig,
        run,
        original,
        registry,
        asked,
        sent_before,
        calls,
        call,
    }
}

fn approve_one(registry: &sandbox::approval::ApprovalRegistry) {
    let pending = registry.list_pending(None, 1).pop().unwrap();
    registry
        .resolve(
            &pending.id,
            pending.revision,
            sandbox::approval::ApprovalDecision::Approve,
            sandbox::approval::ApprovalProvenance::DESKTOP,
        )
        .unwrap();
}

/// Answers the approvals of a batch of `count` calls: the held one now, and each later one as the
/// stopping run asks for it (the requests come in turn).
pub(super) fn approve(
    registry: &Arc<sandbox::approval::ApprovalRegistry>,
    count: usize,
    mut asked: event_bus::EventReceiver,
) {
    approve_one(registry);
    if count > 1 {
        let registry = registry.clone();
        tokio::spawn(async move {
            for _ in 1..count {
                until_approval(&mut asked).await;
                approve_one(&registry);
            }
        });
    }
}

/// The stored intent of the run names the safe point it stopped at: a real stop, taken by the
/// quiesce while the call was held (it is read, never changed: the seal of the stop covers it).
fn stopped_at_tools_applied(run: RunId) -> impl Fn(&Rig) {
    move |rig| {
        let conn = rusqlite::Connection::open(rig.dir.path().join("sdk-e2e.db")).unwrap();
        let payload: String = conn
            .query_row(
                "SELECT payload FROM resume_intents WHERE run_id=?1",
                [run.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let intent: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(intent["checkpoint"]["boundary"], "tools_applied");
    }
}

/// What the restart of a held run is changed by: a change of the old session's record while the
/// core is down (a cold one), and the compaction settings of the new process (a cold one).
#[derive(Default)]
struct Changes<'a> {
    /// A change of the host's saved record after the stop was sealed, made before the new
    /// process reads it.
    forge: Option<&'a dyn Fn(&Rig)>,
    edit_copy: Option<&'a dyn Fn(&std::path::Path)>,
    compaction: Option<config::CompactionConfig>,
    /// The process that takes over, when it needs more than the host tools (cold boot only).
    next_process: Option<&'a dyn Fn(&Rig) -> Process>,
    /// What the stop does to the run while it waits for its safe point (cold boot only), instead
    /// of answering the approval the run is held at.
    during_stop: Option<&'a dyn Fn()>,
}

async fn restart(held: Held, how: How, catalog: Catalog, changes: Changes<'_>) -> Restarted {
    let Held {
        rig,
        run,
        original,
        registry,
        asked,
        ..
    } = held;
    let changed = catalog != Catalog::Same;
    let count = held.calls.len();
    let stopped = stopped_at_tools_applied(run);
    let forge = changes.forge;
    let stopped_then_forged = |rig: &Rig| {
        stopped(rig);
        if let Some(forge) = forge {
            forge(rig);
        }
    };
    let forged: Option<&dyn Fn(&Rig)> = Some(&stopped_then_forged);
    match how {
        How::Cold => {
            let cold = Cold {
                changed_read: changed,
                consume_evidence: catalog == Catalog::Changed,
                forged,
                edit_copy: changes.edit_copy,
                compaction: changes.compaction,
                next_process: changes.next_process,
                ..Cold::default()
            };
            let during_stop = changes.during_stop;
            cold_boot_of(
                rig,
                run,
                original,
                Value::Null,
                cold,
                || match during_stop {
                    Some(during_stop) => during_stop(),
                    None => approve(&registry, count, asked),
                },
            )
            .await
        }
        How::Planned => {
            planned_of_with(
                rig,
                run,
                &[],
                original,
                forged,
                Planned {
                    delegated: false,
                    changed_read: changed,
                    consume_evidence: catalog != Catalog::Unproven,
                },
                || approve(&registry, count, asked),
            )
            .await
        }
    }
}

/// The fixture's own record of what the run stored before the stop: the position of the read's
/// result in the non-system history (what `history_read` points at).
fn stored_result_position(restarted: &Restarted, call: &str) -> usize {
    let raw = stored_messages(restarted.rig.dir.path(), restarted.run);
    raw.iter()
        .filter(|message| message["role"] != "system")
        .position(|message| {
            message["content"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|block| block["type"] == "tool_result" && block["tool_call_id"] == call)
        })
        .expect("the history holds the read's result")
}

/// What a restart of a run stopped after a finished batch must do: the history is replaced once
/// by a checkpoint with the whole batch, a new session (a new ID) takes the run over before
/// anything is sent and with no wake, the first request (B) is the goal and the checkpoint as
/// one user input, the request after it reuses all of B, nothing stored is dispatched or completed
/// again, and the boundary's marks stay out of every request of the run.
async fn assert_summarized(how: How, catalog: Catalog, compaction_disabled: bool) {
    let held = held().await;
    let (call, old_session, old_copy) = (
        held.call.clone(),
        held.old_session.clone(),
        held.old_copy.clone(),
    );
    let old_lists = held.old_lists.clone();
    let sent_before = held.sent_before;
    let changed = catalog != Catalog::Same;
    let proven = catalog == Catalog::Changed;
    // The run is kept inside the call B makes (the second the host runs), so that what the host
    // held for B can be read before the request that follows B replaces it.
    let hold = held.rig.executed.hold_at(2);
    let mut restarted = restart(
        held,
        how,
        catalog,
        Changes {
            compaction: compaction_disabled.then(|| config::CompactionConfig {
                enabled: false,
                max_compactions_per_run: 0,
                ..config::CompactionConfig::default()
            }),
            ..Changes::default()
        },
    )
    .await;
    let old_calls = observed(&old_copy, "mcp-calls.jsonl");
    let old_responses = observed(&old_copy, "mcp-responses.jsonl");
    let run = restarted.run;
    assert!(
        restarted.refusal.is_none(),
        "refused: {:?}",
        restarted.refusal
    );
    // The host holds the call's result, which the old session never got (the stored record).
    assert_eq!(restarted.binding_before["pending"], json!([call]));
    assert_eq!(restarted.binding_before["sdk"], Value::Null);
    // B is sent and its call is the second the host runs, which is held: what the host holds for
    // B itself is read now, before the request after it takes its place.
    tokio::time::timeout(std::time::Duration::from_secs(60), hold.reached())
        .await
        .expect("B's call reached the host");
    assert_eq!(
        restarted.rig.executed.count(),
        2,
        "the stored call ran once, before the stop, and B's own call is the second"
    );
    assert_eq!(
        restarted.rig.mock.requests().len(),
        sent_before + 1,
        "only B was sent"
    );
    let host_b = host_input(&restarted.process, run);
    hold.release();
    until_phase(&mut restarted.events, run, AgentRunPhase::Waiting).await;
    let copy = restarted.rig.copy_of(run).expect("the run has a copy");
    let requests = restarted.rig.mock.requests();
    assert_eq!(
        requests.len(),
        sent_before + 2,
        "B, then the request after the call B made: nothing was sent for the restart or a wake"
    );
    let (b, continued) = (
        requests[sent_before].clone(),
        requests[sent_before + 1].clone(),
    );
    assert_eq!(b.message_count, 1, "{:?}", b.body["messages"]);
    assert_eq!(b.body["messages"][0]["role"], "user");

    // The record names the restart, the batch, the checkpoint and both sessions.
    let checkpoint = format!("ckpt-{run}-0");
    let binding = binding_of(&copy);
    let new_session = binding["session_id"].as_str().unwrap().to_owned();
    assert_ne!(new_session, old_session, "a new ID");
    let transition = &binding["transition"];
    assert_eq!(transition["method"], "host_summary");
    assert_eq!(transition["replaced"], old_session);
    assert_eq!(transition["checkpoint"], checkpoint);
    assert_eq!(
        transition["reasons"],
        json!([how.reason(), "completed_batch", "compaction"])
    );
    let finding = if proven || !changed {
        "completed_batch:tools_applied"
    } else {
        "completed_batch:tools_applied+catalog_changed"
    }
    .to_owned();
    assert_eq!(transition["finding"], finding);
    let (old_build, new_build) = match how {
        How::Cold => (
            "predecessor-build".to_owned(),
            core_instance::handoff::running_elf_identity().unwrap(),
        ),
        How::Planned => (restarted.old_build.clone(), NEW_BUILD.to_owned()),
    };
    assert_ne!(old_build, new_build);
    assert_eq!(transition["old_build"], old_build);
    assert_eq!(transition["new_build"], new_build);
    let boundary_id = transition["boundary_id"].as_str().unwrap().to_owned();

    // B, written out from the fixture's own records: the goal, then the checkpoint whose one
    // result row is the stored call, in its place in the stored history.
    let position = stored_result_position(&restarted, &call);
    let goal = r#"go [call-tool:read:{"path":"a.txt"}]"#;
    let checkpoint_message = format!(
        "[COMPACTION CHECKPOINT {checkpoint}]\n{NOTICE}\n## 完了済み結果（1 件）\n\
         ### 1/1 呼出し=\"{call}\" 名前=\"read\" 結果=completed 対象={{\"path\":\"a.txt\"}} 原本=history_read(source=self, offset={position})\n\
         > contents of a.txt\n"
    );
    assert_eq!(
        host_first_input_texts(&b),
        [format!("{goal}\n\n{checkpoint_message}")],
    );
    assert_eq!(
        host_first_input_texts(&b)
            .iter()
            .map(|text| text.matches(&format!("呼出し=\"{call}\"")).count())
            .sum::<usize>(),
        1,
        "the call's result is described once"
    );
    // The call B made is the new session's own (the mock answers B with a read call), and the
    // host's input of the request after B is B's own with that call and its result.
    // On the wire, independently of the host's input below: exactly one call/result pair, B's own
    // call and the result the tool returned for it (`pairing` also checks every call has its
    // result, in order).
    let [(made, wire_result)]: [(String, String); 1] = pairing(&continued)
        .try_into()
        .expect("the wire holds B's one call and its result");
    // The result reaches the model as the tool returned it: the CLI appends no reminder to it for
    // the 5.x models.
    assert_eq!(
        wire_result, "contents of a.txt",
        "the result the tool returned: {wire_result:?}"
    );
    assert_eq!(
        original_calls(&continued),
        std::slice::from_ref(&made),
        "the wire's only call is the one paired"
    );
    assert_ne!(made, call, "a call of the new session");
    let host_n = host_input(&restarted.process, run);
    let host_user: Vec<&providers::Message> = host_n
        .request
        .messages
        .iter()
        .filter(|message| message.role != providers::Role::System)
        .collect();
    assert_eq!(
        host_user,
        [
            &providers::Message {
                role: providers::Role::User,
                content: vec![providers::ContentBlock::Text { text: goal.into() }],
            },
            &providers::Message {
                role: providers::Role::User,
                content: vec![providers::ContentBlock::Text {
                    text: checkpoint_message.clone()
                }],
            },
            &providers::Message {
                role: providers::Role::Assistant,
                content: vec![providers::ContentBlock::ToolUse {
                    id: made.clone(),
                    name: "read".into(),
                    input: json!({"path": "a.txt"}),
                }],
            },
            &providers::Message {
                role: providers::Role::User,
                content: vec![providers::ContentBlock::ToolResult {
                    tool_call_id: made.clone(),
                    content: vec![providers::ToolResultContent::Text {
                        text: "contents of a.txt".into()
                    }],
                    is_error: false,
                }],
            },
        ]
    );
    // B's own host input, read while B's call was held (the request after B replaced it since),
    // against the stopped process's last input and the host's fixtures, apart from the wire: the
    // same instructions, logical affinity, profile, model and settings, the current tools in the
    // old order, and the goal and the checkpoint as the only conversation.
    let host_old = restarted
        .old_input
        .clone()
        .expect("the stopped process's last input was captured");
    let settings = |input: &runtime::quiesce::ProviderInput| {
        let mut kept = input.clone();
        kept.request.messages.clear();
        kept.request.tools.clear();
        kept
    };
    let split = |input: &runtime::quiesce::ProviderInput| {
        input
            .request
            .messages
            .iter()
            .cloned()
            .partition::<Vec<providers::Message>, _>(|message| {
                message.role == providers::Role::System
            })
    };
    let (old_system, _) = split(&host_old);
    let (b_system, b_conversation) = split(&host_b);
    assert_eq!(
        b_system, old_system,
        "the instructions are the stopped run's"
    );
    assert_eq!(
        b_conversation,
        [
            providers::Message {
                role: providers::Role::User,
                content: vec![providers::ContentBlock::Text { text: goal.into() }],
            },
            providers::Message {
                role: providers::Role::User,
                content: vec![providers::ContentBlock::Text {
                    text: checkpoint_message.clone()
                }],
            },
        ],
        "B's conversation is the goal and the checkpoint, nothing else"
    );
    assert_eq!(host_old.affinity_key, run.to_string());
    assert_eq!(
        host_b.affinity_key, host_old.affinity_key,
        "the logical affinity is the run's, across the boundary"
    );
    assert_eq!(
        settings(&host_b),
        settings(&host_old),
        "profile, protocol, model and every request setting are the stopped run's"
    );
    assert_eq!(
        host_b.request.tools, restarted.new_tools,
        "the current catalog"
    );
    assert_eq!(
        host_b
            .request
            .tools
            .iter()
            .map(|tool| &tool.name)
            .collect::<Vec<_>>(),
        host_old
            .request
            .tools
            .iter()
            .map(|tool| &tool.name)
            .collect::<Vec<_>>(),
        "the same tools in the same order"
    );
    // The request after B keeps all of B's host input as its prefix, with the call B made and its
    // result appended, under the same logical identity.
    assert_eq!(host_n.affinity_key, host_b.affinity_key);
    assert_eq!(settings(&host_n), settings(&host_b));
    assert_eq!(host_n.request.tools, host_b.request.tools);
    assert_eq!(
        host_n.request.messages[..host_b.request.messages.len()],
        host_b.request.messages[..],
        "the request after B keeps B's input"
    );
    assert_eq!(
        host_n.request.messages.len(),
        host_b.request.messages.len() + 2,
        "and adds B's call and its result, nothing else"
    );
    let wire_types: Vec<&str> = b.body["messages"][0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|block| block["type"].as_str().unwrap())
        .collect();
    assert!(
        wire_types.iter().all(|kind| *kind == "text"),
        "B holds text blocks only: {wire_types:?}"
    );

    // The bus, followed from before the new process adopted anything: nothing lost, the stored
    // call neither started nor completed again (no wake), B's own call once, one summary.
    let (seen, lag) = restarted.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0, "no event of the new process was missed");
    assert!(!started_calls(&seen).contains(&call), "dispatched again");
    assert!(!completed_calls(&seen).contains(&call), "completed again");
    assert_eq!(
        started_calls(&seen)
            .iter()
            .filter(|id| **id == made)
            .count(),
        1
    );
    assert_eq!(
        restarted.rig.executed.count(),
        2,
        "the old call and B's own"
    );
    let compacted: Vec<String> = seen
        .iter()
        .filter_map(|event| match &event.kind {
            event_bus::EventKind::Compaction(event_bus::CompactionEvent::Compacted {
                run_id,
                checkpoint_id,
                ..
            }) if *run_id == run.to_string() => Some(checkpoint_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(compacted, std::slice::from_ref(&checkpoint));

    // The old session received the call and was never answered for it, then or later; the new
    // session's one call is B's.
    let call_ids = |calls: &[Value]| -> Vec<String> {
        calls
            .iter()
            .map(|call| call["tool_use_id"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(call_ids(&old_calls), std::slice::from_ref(&call));
    assert!(answered_calls(&old_calls, &old_responses).is_empty());
    assert_eq!(observed(&old_copy, "mcp-calls.jsonl"), old_calls);
    assert_eq!(observed(&old_copy, "mcp-responses.jsonl"), old_responses);
    let new_dir = copy.join("stage").join(&new_session);
    let new_calls = observed(&new_dir, "mcp-calls.jsonl");
    assert_eq!(call_ids(&new_calls), std::slice::from_ref(&made));
    assert_eq!(
        answered_calls(&new_calls, &observed(&new_dir, "mcp-responses.jsonl")).len(),
        1
    );

    // The user is told once, by the boundary's diagnostic, which is on no wire.
    let notice = assert_notice_not_wire(
        &seen,
        &requests,
        &[
            boundary_id.as_str(),
            old_session.as_str(),
            new_session.as_str(),
            checkpoint.as_str(),
            &format!("{}+completed_batch+compaction", how.reason()),
            finding.as_str(),
        ],
        &[
            boundary_id.as_str(),
            "host_summary",
            "completed_batch",
            finding.as_str(),
        ],
    );

    // The tool catalog: the old session's MCP server listed the old tools, the new session's the
    // current ones; the wire carries the host's tools in the old order, apart from the one schema
    // that changed.
    assert_eq!(restarted.old_tools != restarted.new_tools, changed);
    assert_eq!(host_n.request.tools, restarted.new_tools);
    assert_eq!(old_lists.last(), Some(&mcp_tools(&restarted.old_tools)));
    let new_lists = mcp_lists(&new_dir);
    assert!(
        !new_lists.is_empty(),
        "the new session's CLI listed the tools"
    );
    for list in &new_lists {
        assert_eq!(list, &mcp_tools(&restarted.new_tools));
    }
    let mut expected_wire = wire_tools(&restarted.original);
    if changed {
        let read = expected_wire
            .iter_mut()
            .find(|tool| tool["name"] == READ)
            .expect("read is on the wire");
        assert_eq!(read["inputSchema"], host_tool_schema());
        read["inputSchema"] = changed_read_schema();
    }
    assert_eq!(wire_tools(&b), expected_wire, "the host's tools, in order");
    assert_eq!(wire_tools(&continued), expected_wire);
    let mut wire_names: Vec<&str> = expected_wire
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    let mut host_names: Vec<&str> = restarted
        .new_tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    wire_names.sort_unstable();
    host_names.sort_unstable();
    assert_eq!(wire_names, host_names);
    let digest = sdk::effective_catalog_digest;
    assert_eq!(
        transition["old_catalog_digest"],
        digest(&restarted.old_tools)
    );
    assert_eq!(
        transition["new_catalog_digest"],
        digest(&restarted.new_tools)
    );
    assert_eq!(binding["catalog_digest"], digest(&restarted.new_tools));
    assert_eq!(
        notice.contains("the tool catalog is the current one"),
        changed,
        "{notice}"
    );
    let mut markers = vec![
        boundary_id.clone(),
        "host_summary".to_owned(),
        "completed_batch".to_owned(),
    ];
    if changed && !proven {
        // Nothing proved the change: the record names the two digests and no fingerprints, and the
        // notice says so; the digests stay out of every request.
        assert!(transition["old_catalog"].is_null() && transition["new_catalog"].is_null());
        assert_ne!(
            transition["old_catalog_digest"],
            transition["new_catalog_digest"]
        );
        assert!(restarted.catalog_evidence.is_none());
        assert!(
            notice.contains(&format!(
                "catalog digest {} -> {}",
                digest(&restarted.old_tools),
                digest(&restarted.new_tools)
            )),
            "{notice}"
        );
        for digest in ["old_catalog_digest", "new_catalog_digest"] {
            markers.push(transition[digest].as_str().unwrap().to_owned());
        }
    } else if changed {
        let (old_fingerprint, new_fingerprint) = (
            transition["old_catalog"].as_str().expect("old fingerprint"),
            transition["new_catalog"].as_str().expect("new fingerprint"),
        );
        assert_ne!(old_fingerprint, new_fingerprint);
        // The two fingerprints are the ones the same restart consumed as its comparison evidence,
        // each on its own side: the stopped build's tools and the current build's, which are the
        // ones the old and the new session's MCP server listed (checked above) and the wire carries.
        let evidence = restarted
            .catalog_evidence
            .as_ref()
            .expect("the restart consumed the comparison evidence");
        assert!(evidence.boundary, "the evidence names a catalog change");
        assert_eq!(old_fingerprint, evidence.old_catalog_fingerprint);
        assert_eq!(new_fingerprint, evidence.new_catalog_fingerprint);
        assert_ne!(
            evidence.old_catalog_fingerprint,
            evidence.new_catalog_fingerprint
        );
        assert_ne!(
            evidence.old_effective_fingerprint,
            evidence.new_effective_fingerprint
        );
        assert_eq!(
            evidence.old.effective,
            serde_json::to_value(&restarted.old_tools)
                .unwrap()
                .as_array()
                .cloned()
                .unwrap(),
            "the old side is the tools the old session was given"
        );
        // The current build compares its tools without the Codex wire projection mark that the
        // stopped build's capture kept on them: the one key apart, every tool is the same.
        let mut expected_new = serde_json::to_value(&restarted.new_tools)
            .unwrap()
            .as_array()
            .cloned()
            .unwrap();
        for tool in &mut expected_new {
            tool.as_object_mut()
                .unwrap()
                .remove("codex_nullable_closed_v1");
        }
        assert_eq!(
            evidence.new.effective, expected_new,
            "the new side is the tools the new session lists and the wire carries"
        );
        for fingerprint in [old_fingerprint, new_fingerprint] {
            assert!(
                notice.contains(fingerprint),
                "{fingerprint} not in {notice}"
            );
            markers.push(fingerprint.to_owned());
        }
    } else {
        assert!(transition["old_catalog"].is_null() && transition["new_catalog"].is_null());
        if let Some(evidence) = &restarted.catalog_evidence {
            assert!(!evidence.boundary, "nothing changed, so no boundary");
            assert_eq!(
                evidence.old_catalog_fingerprint,
                evidence.new_catalog_fingerprint
            );
        }
        assert_eq!(
            transition["old_catalog_digest"],
            transition["new_catalog_digest"]
        );
    }

    // B→N: the request after B reuses all of B, held against B by its content as well.
    let instructions = vec![
        host_n
            .request
            .messages
            .iter()
            .filter(|message| message.role == providers::Role::System)
            .flat_map(|message| &message.content)
            .map(|block| match block {
                providers::ContentBlock::Text { text } => text.as_str(),
                other => panic!("a system message holds only text: {other:?}"),
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
    ];
    assert_eq!(
        host_continuity_broken_with(&b, &continued, &instructions),
        None
    );
    assert!(
        reuses_previous_input(&b, &continued),
        "N reused {} of {} bytes",
        continued.cached_bytes,
        b.prompt_bytes
    );
    // The next normal turn reuses all of N, and the whole of every request of the run (the turn
    // after N included) carries none of the boundary's marks.
    turn(
        &restarted.process,
        &mut restarted.events,
        run,
        "the next normal turn",
    )
    .await;
    let requests = restarted.rig.mock.requests();
    assert_eq!(requests.len(), sent_before + 3);
    let next = requests.last().unwrap();
    assert_eq!(
        host_continuity_broken_with(&continued, next, &instructions),
        None
    );
    assert!(
        reuses_previous_input(&continued, next),
        "the next normal turn reused {} of {} bytes",
        next.cached_bytes,
        continued.prompt_bytes
    );
    // The host's own input of that turn continues the request after B: its prefix kept, the
    // reply and the new message appended, the same logical identity, settings and tools.
    let host_next = host_input(&restarted.process, run);
    assert_eq!(host_next.affinity_key, host_b.affinity_key);
    assert_eq!(settings(&host_next), settings(&host_b));
    assert_eq!(host_next.request.tools, host_b.request.tools);
    assert_eq!(
        host_next.request.messages[..host_n.request.messages.len()],
        host_n.request.messages[..],
        "the next turn keeps the request after B's input"
    );
    assert_eq!(
        host_next.request.messages[host_n.request.messages.len()..],
        [
            providers::Message {
                role: providers::Role::Assistant,
                content: vec![providers::ContentBlock::Text {
                    text: "Mock done after tool results".into()
                }],
            },
            providers::Message {
                role: providers::Role::User,
                content: vec![providers::ContentBlock::Text {
                    text: "the next normal turn".into()
                }],
            },
        ],
        "and adds the reply and the new message, nothing else"
    );
    for request in &requests {
        let wire = serde_json::to_string(&request.body).unwrap();
        for marker in &markers {
            assert!(!wire.contains(marker), "{marker} reached the model");
        }
    }
    assert_eq!(binding_of(&copy)["session_id"], new_session);
    assert_eq!(binding_of(&copy)["pending"], json!([]));
    let (later, lag) = restarted.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert!(!started_calls(&later).contains(&call));
    assert!(!completed_calls(&later).contains(&call));
    assert!(!later.iter().any(|event| matches!(
        &event.kind,
        event_bus::EventKind::Compaction(event_bus::CompactionEvent::Compacted { .. })
    )));
    let Restarted {
        rig, process, run, ..
    } = restarted;
    process.runtime.cancel(run).unwrap();
    process.runtime.wait(run).await.unwrap();
    rig.settle().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
    assert!(rig.session_dirs().is_empty(), "{:?}", rig.session_dirs());
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}

macro_rules! summarized {
    ($name:ident, $how:expr, $catalog:expr) => {
        // Given: a run stopped at the safe point after its read finished on the host (the SDK
        //        session never received the result), restarted as the case says
        // When: the run is activated and goes on to its next request
        // Then: see `assert_summarized`
        #[tokio::test(flavor = "multi_thread")]
        async fn $name() {
            assert_summarized($how, $catalog, false).await;
        }
    };
}

summarized!(
    a_batch_finished_at_tools_applied_is_summarized_after_a_cold_boot,
    How::Cold,
    Catalog::Same
);
summarized!(
    a_batch_finished_at_tools_applied_is_summarized_after_a_planned_restart,
    How::Planned,
    Catalog::Same
);
summarized!(
    a_batch_finished_at_tools_applied_is_one_boundary_with_the_current_catalog_after_a_cold_boot,
    How::Cold,
    Catalog::Changed
);
summarized!(
    a_batch_finished_at_tools_applied_is_one_boundary_with_the_current_catalog_after_a_planned_restart,
    How::Planned,
    Catalog::Changed
);
summarized!(
    a_batch_finished_at_tools_applied_beside_an_unproven_catalog_change_is_one_boundary_after_a_cold_boot,
    How::Cold,
    Catalog::Unproven
);
summarized!(
    a_batch_finished_at_tools_applied_beside_an_unproven_catalog_change_is_one_boundary_after_a_planned_restart,
    How::Planned,
    Catalog::Unproven
);

// Given: the same stop, and a core whose compaction is disabled in its settings
// When: the run is activated
// Then: the restart is verified all the same and summarized once: a restart is not the run's
//       own compaction, so its setting does not stop it
#[tokio::test(flavor = "multi_thread")]
async fn a_restarts_summary_of_a_finished_batch_does_not_depend_on_the_compaction_setting() {
    assert_summarized(How::Cold, Catalog::Same, true).await;
}

/// What `edit_record` left in the old session's record.
type Left = Arc<std::sync::Mutex<Option<Value>>>;

/// Changes the old session's record while the core is down, one field of it and nothing else.
fn edit_record(
    edit: impl Fn(&mut Value) + 'static,
    field: &'static str,
    left: Left,
) -> impl Fn(&std::path::Path) {
    move |copy| {
        let before = binding_of(copy);
        let mut after = before.clone();
        edit(&mut after);
        let mut paths = Vec::new();
        differing_paths(&before, &after, "", &mut paths);
        assert_eq!(paths, [field], "only {field} changed");
        std::fs::write(
            copy.join("binding.json"),
            serde_json::to_vec(&after).unwrap(),
        )
        .unwrap();
        assert_eq!(binding_of(copy), after);
        *left.lock().unwrap() = Some(after);
    }
}

/// A restart over a run whose record `edit` changed, which the host refuses before anything is
/// summarized or sent: the run ends with a reason that names the cause (and carries what to do),
/// no checkpoint is made, no new session is started, the record is the edited one and nothing
/// else, the model got nothing more, and no stored call was started or completed again (the
/// bus followed from before the new process adopted anything, without losing an event).
async fn assert_refused(
    edit: impl FnOnce(Left) -> Box<dyn Fn(&std::path::Path)>,
    reasons: &[&str],
) {
    let left = Left::default();
    let edit = edit(left.clone());
    let held = held().await;
    let call = held.call.clone();
    let sent_before = held.sent_before;
    let mut restarted = restart(
        held,
        How::Cold,
        Catalog::Same,
        Changes {
            edit_copy: Some(&*edit),
            ..Changes::default()
        },
    )
    .await;
    let run = restarted.run;
    assert!(restarted.refusal.is_none(), "{:?}", restarted.refusal);
    let edited = left.lock().unwrap().clone().expect("the record was edited");
    let copy = restarted.rig.copy_of(run).expect("the run has a copy");
    let held_record = binding_of(&copy);
    until_phase(&mut restarted.events, run, AgentRunPhase::Error).await;
    let (seen, lag) = restarted.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0, "no event was lost");
    let reason = error_reason(&seen);
    for needle in reasons.iter().chain(&["Recovery:"]) {
        assert!(reason.contains(needle), "{needle:?} not in {reason:?}");
    }
    assert!(!reason.contains("boundary"), "{reason:?}");
    assert!(!started_calls(&seen).contains(&call), "dispatched again");
    assert!(!completed_calls(&seen).contains(&call), "completed again");
    assert!(
        !seen.iter().any(|event| matches!(
            &event.kind,
            event_bus::EventKind::Compaction(event_bus::CompactionEvent::Compacted { .. })
        )),
        "no checkpoint was made"
    );
    assert!(
        !seen.iter().any(|event| matches!(
            &event.kind,
            event_bus::EventKind::Diagnostic(diagnostic)
                if diagnostic.code == event_bus::event::diagnostic_codes::PROVIDER_SESSION_BOUNDARY
        )),
        "no boundary was taken"
    );
    restarted.rig.settle().await;
    assert_eq!(
        restarted.rig.mock.requests().len(),
        sent_before,
        "nothing reached the model"
    );
    assert_eq!(
        restarted.rig.executed.count(),
        1,
        "the call was not run again"
    );
    assert_eq!(held_record, edited, "the record is as it was left");
    assert!(restarted.rig.children().is_empty());
}

fn refused_for(
    field: &'static str,
    edit: impl Fn(&mut Value) + Clone + 'static,
) -> impl FnOnce(Left) -> Box<dyn Fn(&std::path::Path)> {
    move |left| Box::new(edit_record(edit, field, left))
}

// Given: the saved stop of a finished batch (the safe point's name is the real one), whose record
//        vouches for another history than the host holds: one argument of the batch, as the
//        record's fingerprint saw it, is not the stored one
// When: the run is activated and goes on to its next request
// Then: it is refused with the history's own reason, not summarized
#[tokio::test(flavor = "multi_thread")]
async fn a_record_of_another_history_than_the_hosts_is_refused_and_not_summarized() {
    assert_refused(
        refused_for("/host/fingerprint", |binding| {
            binding["host"]["fingerprint"] = Value::String("0".repeat(64));
        }),
        &[
            "stopped while 1 tool call(s)",
            "were unanswered (",
            "cannot be returned",
        ],
    )
    .await;
}

// Given: the same stop, whose record names other calls than the batch the host holds results for:
//        a call the host never saw, one more call than it holds a result for, the same call twice
// When: the run is activated and goes on to its next request
// Then: each is refused, not summarized: the safe point's name is not what makes a batch
#[tokio::test(flavor = "multi_thread")]
async fn a_record_that_names_a_call_the_host_never_saw_is_refused_and_not_summarized() {
    assert_refused(
        refused_for("/pending/0", |binding| {
            binding["pending"] = json!(["toolu_unknown"]);
        }),
        &[
            "The record's 1 unanswered call(s) (toolu_unknown)",
            "not the calls of the step the record ends at",
        ],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_record_with_a_call_the_host_holds_no_result_for_is_refused_and_not_summarized() {
    assert_refused(
        refused_for("/pending", |binding| {
            binding["pending"]
                .as_array_mut()
                .unwrap()
                .push(Value::String("toolu_extra".into()));
        }),
        &[
            "The record's 2 unanswered call(s) (",
            "and 1 more)",
            "not the calls of the step the record ends at",
        ],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_record_that_names_the_call_twice_is_refused_and_not_summarized() {
    assert_refused(
        refused_for("/pending", |binding| {
            let call = binding["pending"][0].clone();
            binding["pending"].as_array_mut().unwrap().push(call);
        }),
        &[
            "The record's 2 unanswered call(s) (",
            "and 1 more)",
            "not the calls of the step the record ends at",
        ],
    )
    .await;
}

// Given: the same stop, whose record names no open call and no confirmed SDK position
// When: the run is activated and goes on to its next request
// Then: nothing explains it, so it is refused, not summarized
#[tokio::test(flavor = "multi_thread")]
async fn a_record_that_explains_nothing_is_refused_and_not_summarized() {
    assert_refused(
        refused_for("/pending", |binding| binding["pending"] = json!([])),
        &["holds no confirmed SDK position"],
    )
    .await;
}

// Given: the same stop, whose record holds a saved catalog digest that is not well formed, with
//        no restart evidence that proves why
// When: the run is activated and goes on to its next request
// Then: such a digest identifies no catalog, so the finished batch is refused beside it, not
//       summarized (a well-formed digest that differs is carried by the boundary, see above)
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_batch_beside_a_malformed_saved_catalog_digest_is_refused() {
    assert_refused(
        refused_for("/catalog_digest", |binding| {
            binding["catalog_digest"] = Value::String("not-a-digest".to_owned());
        }),
        &[
            "finished on the host; its SDK session cannot be resumed with them",
            "only where the host can show they were never returned",
        ],
    )
    .await;
}

/// A restart over a saved history that `forgery` changed after the stop was sealed (the stop is
/// the real one at the safe point; the change is the only difference from it). The successor
/// refuses it where it reads the seal's receipt of the history: nothing is restored, summarized or
/// sent, no stored call is dispatched again (the bus followed from before it adopted anything,
/// without losing an event), and the calls the SDK record holds open are as they were.
async fn assert_forged_history_refused(how: How, calls: usize, forgery: fn(&[String]) -> Edit) {
    let held = held_with(calls).await;
    let (run, sent_before, stored) = (held.run, held.sent_before, held.calls.clone());
    let open_before = Arc::new(std::sync::Mutex::new(Vec::new()));
    let forge = forge_saved_record(
        run,
        vec![run],
        open_before.clone(),
        Forged::Batch(forgery(&stored)),
    );
    let restarted = restart(
        held,
        how,
        Catalog::Same,
        Changes {
            forge: Some(&forge),
            ..Changes::default()
        },
    )
    .await;
    assert_forged_refused(
        restarted,
        how,
        &[run],
        &open_before,
        (sent_before, calls),
        RECEIPT,
        false,
        calls,
    )
    .await;
    assert_eq!(
        *open_before.lock().unwrap(),
        [stored],
        "the record held exactly the batch's calls open"
    );
}

/// The same call ID, with an argument other than the one the call was made with, and nothing else.
fn another_argument_of(stored: &[String]) -> Edit {
    let call = stored[0].clone();
    Box::new(move |messages| {
        let before = messages.clone();
        let mut changed = 0;
        for block in messages
            .iter_mut()
            .flat_map(|message| message["content"].as_array_mut().into_iter().flatten())
        {
            if block["type"] == "tool_use" && block["id"] == call.as_str() {
                assert_eq!(block["input"]["path"], "a.txt");
                block["input"]["path"] = json!("b.txt");
                changed += 1;
            }
        }
        assert_eq!(changed, 1, "one call has that ID");
        let mut paths = Vec::new();
        differing_paths(
            &Value::Array(before),
            &Value::Array(messages.clone()),
            "",
            &mut paths,
        );
        assert_eq!(paths.len(), 1, "{paths:?}");
        assert!(paths[0].ends_with("/input/path"), "{paths:?}");
    })
}

/// The result of the batch's second call, stored as a message of its own, is not in the history,
/// and nothing else differs.
fn without_the_second_result(stored: &[String]) -> Edit {
    let call = stored[1].clone();
    Box::new(move |messages| {
        let before = messages.clone();
        let holds = |message: &Value| {
            message["content"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|block| {
                    block["type"] == "tool_result" && block["tool_call_id"] == call.as_str()
                })
        };
        let at = messages
            .iter()
            .position(holds)
            .expect("the history holds the second call's result");
        assert_eq!(
            messages[at]["content"].as_array().unwrap().len(),
            1,
            "the result is a message of its own"
        );
        messages.remove(at);
        assert_eq!(messages.len(), before.len() - 1);
        assert_eq!(messages[..at], before[..at]);
        assert_eq!(messages[at..], before[at + 1..]);
        assert!(
            messages.iter().all(|message| !holds(message)),
            "the result is gone from the history"
        );
    })
}

// Given: the real stop at the safe point after a finished read, and the host's saved history in
//        which that call (same ID) has another argument than the one it was made with
// When: the restart reads it, cold or planned
// Then: it is refused where the seal's receipt of the history is read, with nothing restored,
//       summarized, sent or dispatched again
#[tokio::test(flavor = "multi_thread")]
async fn a_cold_boot_over_a_call_with_another_argument_is_refused_and_not_summarized() {
    assert_forged_history_refused(How::Cold, 1, another_argument_of).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_planned_restart_over_a_call_with_another_argument_is_refused_and_not_summarized() {
    assert_forged_history_refused(How::Planned, 1, another_argument_of).await;
}

// Given: the real stop after a batch of two finished reads, and the host's saved history without
//        the second call's result (the first stays)
// When: the restart reads it, cold or planned
// Then: as above: the batch is not whole, so nothing is summarized, sent or dispatched again
#[tokio::test(flavor = "multi_thread")]
async fn a_cold_boot_over_a_batch_with_a_result_missing_is_refused_and_not_summarized() {
    assert_forged_history_refused(How::Cold, 2, without_the_second_result).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_planned_restart_over_a_batch_with_a_result_missing_is_refused_and_not_summarized() {
    assert_forged_history_refused(How::Planned, 2, without_the_second_result).await;
}

// ---------------------------------------------------------------------------------------------
// B after a restart answered with a batch outside the catalog (ADR 0048, "Calls outside the
// catalog"): held and released only once B's answer is saved and acknowledged, or refused.
// ---------------------------------------------------------------------------------------------

/// A goal whose first step (before the stop) reads and whose B, the only request that carries the
/// checkpoint, answers with a call of a tool the new session does not have.
const B_OUTSIDE: &str = "[b-foreign:!GetTask] ";

// Given: the real stop after a finished read, whose B (the restart's first request, sent once)
//        is answered with a call the new session does not have
// When: the CLI rejects it
// Then: B's answer is saved and acknowledged before the release, which is held at the mock until
//       checked; the release goes to the new session; the stored read is not run again and the
//       new session's MCP server saw no call; the wire keeps B, the pair and the release as a
//       prefix, reading them from the cache; and the chat resumes from its own copy.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_outside_the_catalog_on_the_first_request_after_a_restart_is_held_and_released_once()
 {
    use claude_agent_sdk_support::outside_catalog::{
        assert_continues_with, assert_no_diag_in_wire, assert_pairs_kept, details, outside,
        reserved_pairs, run_diagnostics,
    };
    let held = held_marked(1, B_OUTSIDE).await;
    let sent_before = held.sent_before;
    // B is the request after the stop, the release the one after it. The hold is set before the
    // restart: the restart resumes the run by itself, and the mock refuses a request that has
    // already arrived.
    held.rig.mock.hold_response(sent_before + 2);
    let mut restarted = restart(held, How::Cold, Catalog::Same, Changes::default()).await;
    let run = restarted.run;
    assert!(restarted.refusal.is_none(), "{:?}", restarted.refusal);
    restarted.rig.mock.wait_requests(sent_before + 2).await;
    let copy = restarted.rig.copy_of(run).expect("the run has a copy");
    let held_record = binding_of(&copy);
    assert!(
        held_record["awaiting"].is_null(),
        "B's answer is acknowledged before the release: {held_record}"
    );
    let new_session = held_record["session_id"].as_str().unwrap().to_owned();
    let new_dir = copy.join("stage").join(&new_session);
    // The new session's MCP server listed the host's tools as the host ships them.
    let new_lists = mcp_lists(&new_dir);
    assert!(
        !new_lists.is_empty(),
        "the new session's CLI listed the tools"
    );
    for list in &new_lists {
        assert_eq!(list, &mcp_tools(&restarted.new_tools));
    }
    assert!(observed(&new_dir, "mcp-calls.jsonl").is_empty());
    assert!(observed(&new_dir, "mcp-received.jsonl").is_empty());
    assert_eq!(observed(&new_dir, "mcp-released.jsonl").len(), 1);
    let pairs = reserved_pairs(&stored_messages(restarted.rig.dir.path(), run));
    assert_eq!(pairs.len(), 1, "the pair is saved before the release");
    restarted.rig.mock.release();
    until_phase(&mut restarted.events, run, AgentRunPhase::Waiting).await;
    turn(
        &restarted.process,
        &mut restarted.events,
        run,
        "a question after the batch",
    )
    .await;
    let wire = restarted.rig.mock.requests();
    assert_eq!(wire.len(), sent_before + 3, "B, its release, the next turn");
    let (b, release, next) = (
        &wire[sent_before],
        &wire[sent_before + 1],
        &wire[sent_before + 2],
    );
    assert_eq!(b.message_count, 1, "B opens the new session alone");
    let instructions = instruction_blocks(b);
    assert_eq!(instructions.len(), 1);
    assert_continues_with(b, release, &pairs, &instructions);
    assert_continues_with(release, next, &pairs, &instructions);
    assert_pairs_kept(next, &pairs);
    assert_no_diag_in_wire(&wire[sent_before..]);
    assert_eq!(
        restarted.rig.executed.calls(),
        [(READ.to_owned(), json!({"path": "a.txt"}))],
        "the stored read ran once, before the stop, and nothing since"
    );
    let record = binding_of(&copy);
    assert!(record["awaiting"].is_null() && !record["sdk"].is_null());
    assert_eq!(record["transition"]["method"], "host_summary");
    assert_eq!(record["transition"]["checkpoint"], format!("ckpt-{run}-0"));
    let all = run_diagnostics(&mut restarted.audit, run);
    let seen: Vec<String> = details(&outside(all))
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen[0].starts_with(
            "outcome=held reason=none origin=boundary input=turn position=empty streak=1 "
        ),
        "{seen:?}"
    );
    // The chat resumes from its own copy: the same session, nothing run, the prefix kept.
    let (last, executed) = (wire.last().unwrap().clone(), restarted.rig.executed.count());
    sdk::suspend_all().await;
    restarted.rig.settle().await;
    turn(
        &restarted.process,
        &mut restarted.events,
        run,
        "a question after the resume",
    )
    .await;
    let after = restarted.rig.mock.requests();
    assert_eq!(after.len(), wire.len() + 1);
    let resumed = after.last().unwrap();
    assert_eq!(
        claude_agent_sdk_support::no_boundary::owner_of(resumed),
        claude_agent_sdk_support::no_boundary::owner_of(&last),
        "the same SDK session"
    );
    assert_continues_with(&last, resumed, &pairs, &instructions);
    assert_eq!(restarted.rig.executed.count(), executed, "nothing was run");
    finish(restarted).await;
}

// Given: the same stop, and a catalog that changed with the restart (the new session lists the
//        current tools), whose B is answered with a call the new session does not have
// When: the host reads B's answer
// Then: it is not held (a boundary's first request over a recorded catalog change is not one the
//       host releases): the run ends with the fixed text, the reason code and the name within the
//       bounds of the design, and the reason that B's outcome is unknown; B is not sent again, the
//       stored read is not run again, and no input is continued afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_outside_the_catalog_on_the_first_request_after_a_restart_that_changed_the_catalog_ends_the_run()
 {
    use claude_agent_sdk_support::outside_catalog::assert_reason_shape;
    let held = held_marked(1, B_OUTSIDE).await;
    let sent_before = held.sent_before;
    let mut restarted = restart(held, How::Cold, Catalog::Changed, Changes::default()).await;
    let run = restarted.run;
    assert!(restarted.refusal.is_none(), "{:?}", restarted.refusal);
    until_phase(&mut restarted.events, run, AgentRunPhase::Error).await;
    let (seen, lag) = restarted.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0, "no event was lost");
    let reason = error_reason(&seen);
    assert_reason_shape(&reason, "catalog_change", "GetTask", true);
    assert!(reason.contains("unknown outcome"), "{reason}");
    restarted.rig.settle().await;
    assert_eq!(
        restarted.rig.mock.requests().len(),
        sent_before + 1,
        "B was sent once and nothing after it"
    );
    assert_eq!(
        restarted.rig.executed.calls(),
        [(READ.to_owned(), json!({"path": "a.txt"}))],
        "the stored read was not run again"
    );
    assert!(
        restarted
            .process
            .runtime
            .send_message(run, "again".into())
            .is_err()
    );
    assert_eq!(restarted.rig.mock.requests().len(), sent_before + 1);
}

const SHELL: &str = "shell";
/// The step that is still running when the stop comes; the stop cuts it short.
const INTERRUPTED_STEP: usize = 15;
const INTERRUPTED_RESULT: &str = "shell job: job-173\nstatus: failed\ncursor: 0\nexit_code: -1";

fn shell_step(n: usize) -> String {
    format!(
        r#"[call-tool:{SHELL}:{}]"#,
        json!({"command": format!("sleep 20; echo step {n} >> progress.log")})
    )
}

/// What a `shell` was asked to run, as (call ID, command), in order.
type Commands = Arc<std::sync::Mutex<Vec<(String, String)>>>;

/// A `shell` that answers with nothing, except for the interrupted step: that one announces that
/// it started and then runs until the stop interrupts it, which it reports as the failure a
/// killed command leaves (`exit_code: -1`). It runs nothing and waits for no time.
struct SilentShell {
    ran: Commands,
    started: Arc<tokio::sync::Notify>,
    interrupt: Arc<tokio::sync::Notify>,
}

impl SilentShell {
    async fn run(&self, call: String, input: Value) -> Result<tools::ToolResult, tools::ToolError> {
        let command = input["command"].as_str().unwrap_or_default().to_owned();
        let running = command.contains(&format!("step {INTERRUPTED_STEP} "));
        self.ran.lock().unwrap().push((call, command));
        if !running {
            return Ok(tools::ToolResult::success(""));
        }
        self.started.notify_one();
        self.interrupt.notified().await;
        Ok(tools::ToolResult::error(INTERRUPTED_RESULT))
    }
}

#[async_trait::async_trait]
impl tools::Tool for SilentShell {
    fn name(&self) -> &str {
        SHELL
    }

    fn description(&self) -> &str {
        HOST_TOOL_DESCRIPTION
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"command": {"type": "string"}},
            "required": ["command"],
        })
    }

    fn permissions(&self) -> tools::Permissions {
        tools::Permissions::read_only()
    }

    async fn execute(&self, input: Value) -> Result<tools::ToolResult, tools::ToolError> {
        self.run(String::new(), input).await
    }

    async fn execute_with_context(
        &self,
        ctx: &tools::ToolExecutionContext,
        input: Value,
    ) -> Result<tools::ToolResult, tools::ToolError> {
        self.run(ctx.call_id.clone().unwrap_or_default(), input)
            .await
    }
}

/// A run whose earlier turns each ran one `shell` step (empty result, `steps` of them), and
/// whose last step is the one still running (it announced that it started) when the core is
/// asked to stop. `interrupt` is what ends that step.
async fn running_after_shell_steps(steps: usize) -> (Held, Commands, Arc<tokio::sync::Notify>) {
    let ran = Commands::default();
    let started = Arc::new(tokio::sync::Notify::new());
    let interrupt = Arc::new(tokio::sync::Notify::new());
    let tool = Arc::new(SilentShell {
        ran: ran.clone(),
        started: started.clone(),
        interrupt: interrupt.clone(),
    });
    let rig = Rig::start_observing_mcp_custom(
        |executor, _| {
            executor.register(tool).unwrap();
        },
        |_| {},
    )
    .await
    .with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig
        .runtime
        .delegate_chat(
            THREAD,
            runtime::Role::Worker,
            format!("go {}", shell_step(1)),
            run_config(),
        )
        .unwrap();
    for n in 1..=steps {
        until_phase(&mut events, run, AgentRunPhase::Waiting).await;
        if n < steps {
            rig.runtime.send_message(run, shell_step(n + 1)).unwrap();
        }
    }
    rig.runtime
        .send_message(run, shell_step(INTERRUPTED_STEP))
        .unwrap();
    started.notified().await;
    assert_eq!(ran.lock().unwrap().len(), steps + 1, "the last step runs");
    let registry = sandbox::approval::ApprovalRegistry::for_bus(&rig.bus);
    let asked = rig.bus.subscribe();
    (
        held_of(rig, run, registry, asked, 1, steps, 0),
        ran,
        interrupt,
    )
}

// Given: a run that ran 14 `shell` steps with empty results in earlier turns, then started a
//        15th, which is still running when the core is asked to stop; the stop interrupts it, it
//        fails with `exit_code: -1`, and its result is held by the host and not given to the SDK
//        session
// When: the restart summarizes the finished batch for a new session
// Then: B (the first input after the restart) shows the failed 15th call in the results column
//       and records the 14 earlier calls (name, input, outcome and original) in order; no
//       earlier call and not the 15th is run again (only B's own call is new, told apart by its
//       call ID); and the request after B and the next normal turn keep the input before them as
//       a wire prefix
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_summary_records_the_silent_steps_before_the_interrupted_one() {
    const STEPS: usize = INTERRUPTED_STEP - 1;
    let (held, ran, interrupt) = running_after_shell_steps(STEPS).await;
    let (call, sent_before) = (held.call.clone(), held.sent_before);
    let next_process = |rig: &Rig| {
        let tool = Arc::new(SilentShell {
            ran: ran.clone(),
            started: Arc::default(),
            interrupt: Arc::default(),
        });
        rig.next_process_custom(vec![tool], |_| {})
    };
    let interrupt_running_step = || interrupt.notify_one();
    let mut restarted = restart(
        held,
        How::Cold,
        Catalog::Same,
        Changes {
            next_process: Some(&next_process),
            during_stop: Some(&interrupt_running_step),
            ..Changes::default()
        },
    )
    .await;
    let run = restarted.run;
    assert!(restarted.refusal.is_none(), "{:?}", restarted.refusal);
    until_phase(&mut restarted.events, run, AgentRunPhase::Waiting).await;

    let requests = restarted.rig.mock.requests();
    assert_eq!(
        requests.len(),
        sent_before + 2,
        "B and the request after its call"
    );
    let (b, continued) = (&requests[sent_before], &requests[sent_before + 1]);
    assert_eq!(b.message_count, 1);
    let raw = stored_messages(restarted.rig.dir.path(), run);
    let earlier = earlier_calls_record(&raw, &call);
    assert_eq!(earlier.matches("- 呼出し=").count(), STEPS, "{earlier}");
    let [text] = host_first_input_texts(b).try_into().expect("B is one text");
    assert!(
        text.contains(&earlier),
        "B carries the record of the earlier calls: {text}"
    );
    // The failed 15th call, in the results column: its result is the one the interrupted step
    // left in the stored history.
    assert!(
        text.contains(&format!(
            "### 1/1 呼出し=\"{call}\" 名前=\"{SHELL}\" 結果=error"
        )),
        "{text}"
    );
    assert!(text.contains("> exit_code: -1"), "{text}");
    let rows: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("- 呼出し="))
        .collect();
    assert_eq!(rows.len(), STEPS, "{text}");
    for (index, row) in rows.iter().enumerate() {
        assert!(
            row.contains(&format!("名前=\"{SHELL}\" 結果=completed")),
            "{row}"
        );
        let command = format!("sleep 20; echo step {} >> progress.log", index + 1);
        assert!(
            text.contains(&format!("> {}\n", json!({ "command": command }))),
            "step {}",
            index + 1
        );
    }

    // Nothing stored was run again: the 14 steps and the interrupted one ran once, under the
    // call IDs the history holds, then B's own call, under a call ID of the new session (it
    // repeats the goal's command, so the ID is what tells it from step 1).
    let stored_ids: Vec<String> = raw
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .filter(|block| block["type"] == "tool_use")
        .map(|block| block["id"].as_str().unwrap().to_owned())
        .collect();
    let commands = ran.lock().unwrap().clone();
    let expected: Vec<(String, String)> = (1..=INTERRUPTED_STEP)
        .zip(&stored_ids)
        .map(|(n, id)| {
            (
                id.clone(),
                format!("sleep 20; echo step {n} >> progress.log"),
            )
        })
        .collect();
    assert_eq!(commands[..INTERRUPTED_STEP], expected[..]);
    let [dispatched] = &commands[INTERRUPTED_STEP..] else {
        panic!("only B's own call is new: {commands:?}");
    };
    assert_eq!(dispatched.1, "sleep 20; echo step 1 >> progress.log");
    assert!(
        !stored_ids[..INTERRUPTED_STEP].contains(&dispatched.0),
        "B's call has a new ID"
    );
    assert_eq!(
        original_calls(continued),
        std::slice::from_ref(&dispatched.0)
    );

    // The request after B holds B as a prefix, on the wire and by the host's own input; so does
    // the next normal turn after it.
    let host_n = host_input(&restarted.process, run);
    let instructions = vec![
        host_n
            .request
            .messages
            .iter()
            .filter(|message| message.role == providers::Role::System)
            .flat_map(|message| &message.content)
            .map(|block| match block {
                providers::ContentBlock::Text { text } => text.as_str(),
                other => panic!("a system message holds only text: {other:?}"),
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
    ];
    assert_eq!(
        host_continuity_broken_with(b, continued, &instructions),
        None
    );
    assert!(
        reuses_previous_input(b, continued),
        "the request after B reused {} of {} bytes",
        continued.cached_bytes,
        b.prompt_bytes
    );
    turn(
        &restarted.process,
        &mut restarted.events,
        run,
        "the next normal turn",
    )
    .await;
    let requests = restarted.rig.mock.requests();
    let next = requests.last().unwrap();
    assert_eq!(
        host_continuity_broken_with(continued, next, &instructions),
        None
    );
    assert!(
        reuses_previous_input(continued, next),
        "the next normal turn reused {} of {} bytes",
        next.cached_bytes,
        continued.prompt_bytes
    );
    finish(restarted).await;
}

// Given: a run that stopped at a safe point after a finished tool batch its SDK session never
//        received, restarted cold with the record of the old session's processes gone, so that the
//        stop of that session cannot be confirmed
// When: the activation's summary is refused (the run ends in the error phase, nothing is sent and
//       its records are the bytes they were), and the user then continues it explicitly
// Then: the run returns to the batch summary: one checkpoint over the batch, a new session that
//       replaces the old one, B the goal and that checkpoint, N the one call/result pair of B,
//       reusing all of B, and the stored call is not dispatched again
#[tokio::test(flavor = "multi_thread")]
async fn a_completed_batch_refused_for_its_stop_returns_to_the_batch_summary() {
    let held = held().await;
    let (call, old_session, sent_before) = (
        held.call.clone(),
        held.old_session.clone(),
        held.sent_before,
    );
    let hold = held.rig.executed.hold_at(2);
    let mut restarted = restart(
        held,
        How::Cold,
        Catalog::Same,
        Changes {
            edit_copy: Some(&stop_continue::drop_the_launch_record),
            ..Changes::default()
        },
    )
    .await;
    let run = restarted.run;
    assert!(restarted.refusal.is_none(), "{:?}", restarted.refusal);
    let before = stop_continue::records(&restarted.rig.copy_of(run).expect("the run has a copy"));
    let (reason, _) = stop_continue::expect_refusal(&mut restarted, &before, sent_before).await;
    assert!(reason.contains(sdk::STOP_UNCONFIRMED_TAG), "{reason}");
    assert_eq!(
        restarted.rig.executed.count(),
        1,
        "the stored call ran once"
    );
    let refusal = sdk::current_refusal(&run.to_string()).expect("a refusal is held");

    assert_eq!(
        stop_continue::continue_after_observing(&restarted),
        Some(refusal)
    );
    hold.reached().await;
    assert_eq!(
        restarted.rig.executed.count(),
        2,
        "the stored call ran once, before the stop, and B's own call is the second"
    );
    assert_eq!(
        restarted.rig.mock.requests().len(),
        sent_before + 1,
        "only B was sent"
    );
    let host_b = host_input(&restarted.process, run);
    hold.release();
    until_phase(&mut restarted.events, run, AgentRunPhase::Waiting).await;
    let requests = restarted.rig.mock.requests();
    assert_eq!(requests.len(), sent_before + 2, "B, then N");
    let (b, continued) = (
        requests[sent_before].clone(),
        requests[sent_before + 1].clone(),
    );
    assert_eq!(b.message_count, 1, "{:?}", b.body["messages"]);

    let copy = restarted.rig.copy_of(run).expect("the run has a copy");
    let checkpoint = format!("ckpt-{run}-0");
    let binding = binding_of(&copy);
    let new_session = binding["session_id"].as_str().unwrap().to_owned();
    assert_ne!(new_session, old_session, "a new ID");
    let transition = &binding["transition"];
    assert_eq!(transition["method"], "host_summary");
    assert_eq!(transition["replaced"], old_session);
    assert_eq!(transition["checkpoint"], checkpoint);
    assert_eq!(
        transition["reasons"],
        json!(["cold", "completed_batch", "compaction"])
    );
    assert_eq!(transition["finding"], "completed_batch:tools_applied");

    let position = stored_result_position(&restarted, &call);
    let goal = r#"go [call-tool:read:{"path":"a.txt"}]"#;
    let checkpoint_message = format!(
        "[COMPACTION CHECKPOINT {checkpoint}]\n{NOTICE}\n## 完了済み結果（1 件）\n\
         ### 1/1 呼出し=\"{call}\" 名前=\"read\" 結果=completed 対象={{\"path\":\"a.txt\"}} 原本=history_read(source=self, offset={position})\n\
         > contents of a.txt\n"
    );
    assert_eq!(
        host_first_input_texts(&b),
        [format!("{goal}\n\n{checkpoint_message}")],
    );
    let host_user: Vec<&providers::Message> = host_b
        .request
        .messages
        .iter()
        .filter(|message| message.role != providers::Role::System)
        .collect();
    assert_eq!(
        host_user,
        [
            &providers::Message {
                role: providers::Role::User,
                content: vec![providers::ContentBlock::Text { text: goal.into() }],
            },
            &providers::Message {
                role: providers::Role::User,
                content: vec![providers::ContentBlock::Text {
                    text: checkpoint_message
                }],
            },
        ],
        "B's conversation is the goal and the checkpoint, nothing else"
    );
    assert_eq!(host_b.request.tools, restarted.new_tools);
    let new_lists = mcp_lists(&copy.join("stage").join(&new_session));
    assert!(!new_lists.is_empty(), "the new session listed the tools");
    for list in &new_lists {
        assert_eq!(list, &mcp_tools(&restarted.new_tools));
    }
    let [(made, wire_result)]: [(String, String); 1] = pairing(&continued)
        .try_into()
        .expect("the wire holds B's one call and its result");
    assert_eq!(wire_result, "contents of a.txt");
    assert_ne!(made, call, "a call of the new session");
    // B→N, held against B by its content as well as by the bytes the mock cache reports: the
    // host's own instructions (the system text B was sent with), the ordered tool catalog and
    // every earlier message are unchanged.
    let instructions = vec![
        host_b
            .request
            .messages
            .iter()
            .filter(|message| message.role == providers::Role::System)
            .flat_map(|message| &message.content)
            .map(|block| match block {
                providers::ContentBlock::Text { text } => text.as_str(),
                other => panic!("a system message holds only text: {other:?}"),
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
    ];
    assert_eq!(
        host_continuity_broken_with(&b, &continued, &instructions),
        None
    );
    assert!(
        reuses_previous_input(&b, &continued),
        "N reused {} of {} bytes",
        continued.cached_bytes,
        b.prompt_bytes
    );

    let (seen, lag) = restarted.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0, "no event of the new process was missed");
    assert!(
        !started_calls(&seen).contains(&call),
        "{call} was dispatched again"
    );
    let compacted = seen
        .iter()
        .filter(|event| {
            matches!(
                &event.kind,
                event_bus::EventKind::Compaction(event_bus::CompactionEvent::Compacted { .. })
            )
        })
        .count();
    assert_eq!(compacted, 1, "one summary");
    finish(restarted).await;
}

// Given: a run stopped after a finished tool batch whose restart summary was refused for its old
//        session's stop, and a core restart after that
// When: the user continues the run in the new core
// Then: no grant and no restart entry exist for the batch either: nothing is staged, sent,
//       summarized or recorded as a stop judgement, the stored call is not run again, and the run
//       is refused for an existing reason
#[tokio::test(flavor = "multi_thread")]
async fn after_a_core_restart_a_refused_completed_batch_has_no_grant_and_no_restart_entry() {
    let held = held().await;
    let (call, sent_before) = (held.call.clone(), held.sent_before);
    let mut restarted = restart(
        held,
        How::Cold,
        Catalog::Same,
        Changes {
            edit_copy: Some(&stop_continue::drop_the_launch_record),
            ..Changes::default()
        },
    )
    .await;
    let run = restarted.run;
    let before = stop_continue::records(&restarted.rig.copy_of(run).expect("the run has a copy"));
    stop_continue::expect_refusal(&mut restarted, &before, sent_before).await;

    let mut core = stop_continue::new_core_over(&restarted, false);
    assert_eq!(core.continue_run(run), None, "no refusal to confirm");
    let (reason, seen) = core.refusal(&restarted).await;
    stop_continue::assert_an_existing_refusal(&reason, &seen, &restarted, sent_before);
    assert_eq!(restarted.rig.executed.count(), 1, "{call} ran once");
    restarted.rig.settle().await;
}

// Given: a run stopped after a finished tool batch, restarted cold and continued by one summary
//        whose new turn makes a call
// When: the core stops after that call's batch too, before its turn completed, and restarts again
// Then: the second restart's summary is not refused either: it replaces the history once more
//       (the goal and the second checkpoint as its host input, the current catalog listed to its
//       new session, its own call paired with its result), the allowance stays used until the
//       turn completes, and the next request reuses its input
#[tokio::test(flavor = "multi_thread")]
async fn a_second_cold_restart_before_any_completed_turn_is_summarized_again() {
    let held = held().await;
    let (first_call, original) = (held.call.clone(), held.original.clone());
    let hold = held.rig.executed.hold_at(2);
    let first = restart(held, How::Cold, Catalog::Same, Changes::default()).await;
    assert!(first.refusal.is_none(), "refused: {:?}", first.refusal);
    // B's call is the second the host runs: its turn has not completed.
    hold.reached().await;
    let run = first.run;
    assert!(allowance_used(&first.rig, run));
    let first_binding = binding_of(&first.rig.copy_of(run).unwrap());
    let first_session = first_binding["session_id"].clone();
    // The call of the first summary's session, which the second stop cuts before its answer.
    let [second_call]: [String; 1] =
        serde_json::from_value(first_binding["pending"].clone()).expect("one open call");
    assert_ne!(second_call, first_call);
    let Restarted {
        rig,
        process,
        _keep,
        old_tools,
        old_input,
        ..
    } = first;
    // What the run's first process last built: the instructions, settings and tools to keep.
    let host_old = old_input.expect("the stopped process's last input was captured");
    drop(_keep);
    let last = rig.mock.requests().last().unwrap().clone();
    let sent_before = rig.mock.requests().len();
    let after = rig.executed.hold_at(3);
    let stopped_build = core_instance::handoff::running_elf_identity().unwrap();
    let cold = Cold {
        record: Some(StopRecord {
            id: "sdk-cold-boot-again",
            epoch: 2,
            old_build: &stopped_build,
            excluded: &[],
        }),
        old: Some(&process.runtime),
        ..Cold::default()
    };

    // The stop waits for its safe point inside the call, which is then let finish.
    let mut again = cold_boot_of(rig, run, last, Value::Null, cold, || hold.release()).await;
    assert!(again.refusal.is_none(), "refused: {:?}", again.refusal);
    after.reached().await;

    assert!(allowance_used(&again.rig, run));
    assert_eq!(stored_checkpoints(again.rig.dir.path(), run).len(), 2);
    let binding = binding_of(&again.rig.copy_of(run).unwrap());
    assert_ne!(binding["session_id"], first_session, "a new session");
    let transition = &binding["transition"];
    assert_eq!(transition["method"], "host_summary");
    assert_eq!(transition["checkpoint"], format!("ckpt-{run}-1"));
    assert_eq!(
        transition["reasons"],
        json!([How::Cold.reason(), "completed_batch", "compaction"])
    );
    // B's call is held: what the host holds for B is read before the request after it.
    let host_b = host_input(&again.process, run);
    after.release();
    until_phase(&mut again.events, run, AgentRunPhase::Waiting).await;
    assert!(!allowance_used(&again.rig, run), "the turn completed");
    let requests = again.rig.mock.requests();
    assert_eq!(requests.len(), sent_before + 2, "B and the step after it");
    let (b, continued) = (&requests[sent_before], &requests[sent_before + 1]);
    assert_eq!(b.message_count, 1, "{:?}", b.body["messages"]);

    // B, written out from the fixture's own records: the goal, then the second checkpoint, whose
    // result row is the call of the first summary's session and whose record of earlier calls is
    // the call before the first restart.
    let goal = r#"go [call-tool:read:{"path":"a.txt"}]"#;
    let position = stored_result_position(&again, &second_call);
    let earlier = earlier_calls_record(&stored_messages(again.rig.dir.path(), run), &second_call);
    assert_eq!(
        earlier.matches(&format!("呼出し=\"{first_call}\"")).count(),
        1
    );
    let checkpoint_message = format!(
        "[COMPACTION CHECKPOINT ckpt-{run}-1]\n{NOTICE}\n## 完了済み結果（1 件）\n\
         ### 1/1 呼出し=\"{second_call}\" 名前=\"read\" 結果=completed 対象={{\"path\":\"a.txt\"}} 原本=history_read(source=self, offset={position})\n\
         > contents of a.txt\n{earlier}"
    );
    assert_eq!(
        host_first_input_texts(b),
        [format!("{goal}\n\n{checkpoint_message}")]
    );
    assert!(pairing(b).is_empty(), "B holds no call of an old session");

    // The host's own input of B, apart from the wire.
    let split = |input: &runtime::quiesce::ProviderInput| {
        input
            .request
            .messages
            .iter()
            .cloned()
            .partition::<Vec<providers::Message>, _>(|message| {
                message.role == providers::Role::System
            })
    };
    let settings = |input: &runtime::quiesce::ProviderInput| {
        let mut kept = input.clone();
        kept.request.messages.clear();
        kept.request.tools.clear();
        kept
    };
    let user = |text: &str| providers::Message {
        role: providers::Role::User,
        content: vec![providers::ContentBlock::Text { text: text.into() }],
    };
    let (b_system, b_conversation) = split(&host_b);
    assert_eq!(b_system, split(&host_old).0);
    assert_eq!(b_conversation, [user(goal), user(&checkpoint_message)]);
    assert_eq!(host_b.affinity_key, run.to_string());
    assert_eq!(settings(&host_b), settings(&host_old));
    assert_eq!(host_b.request.tools, old_tools, "the unchanged catalog");

    // The catalog the new session's MCP server really listed, and the one on the wire.
    let copy = again.rig.copy_of(run).expect("the run has a copy");
    let new_dir = copy
        .join("stage")
        .join(binding["session_id"].as_str().unwrap());
    let new_lists = mcp_lists(&new_dir);
    assert!(
        !new_lists.is_empty(),
        "the new session's CLI listed the tools"
    );
    for list in &new_lists {
        assert_eq!(list, &mcp_tools(&old_tools));
    }
    assert_eq!(wire_tools(b), wire_tools(&original));
    assert_eq!(wire_tools(continued), wire_tools(&original));

    // B's call is the new session's own, paired with its result on the wire, in the new
    // session's MCP exchange and in the host's input of the request after B.
    let [(made, wire_result)]: [(String, String); 1] = pairing(continued)
        .try_into()
        .expect("the wire holds B's one call and its result");
    assert_eq!(wire_result, "contents of a.txt");
    assert_eq!(original_calls(continued), std::slice::from_ref(&made));
    assert!(made != first_call && made != second_call, "a new call");
    let new_calls = observed(&new_dir, "mcp-calls.jsonl");
    assert_eq!(
        new_calls
            .iter()
            .map(|call| call["tool_use_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [made.as_str()]
    );
    assert_eq!(
        answered_calls(&new_calls, &observed(&new_dir, "mcp-responses.jsonl")).len(),
        1
    );
    let host_n = host_input(&again.process, run);
    assert_eq!(host_n.affinity_key, host_b.affinity_key);
    assert_eq!(settings(&host_n), settings(&host_b));
    assert_eq!(host_n.request.tools, host_b.request.tools);
    let kept = host_b.request.messages.len();
    assert_eq!(host_n.request.messages[..kept], host_b.request.messages[..]);
    assert_eq!(
        host_n.request.messages[kept..],
        [
            providers::Message {
                role: providers::Role::Assistant,
                content: vec![providers::ContentBlock::ToolUse {
                    id: made.clone(),
                    name: "read".into(),
                    input: json!({"path": "a.txt"}),
                }],
            },
            providers::Message {
                role: providers::Role::User,
                content: vec![providers::ContentBlock::ToolResult {
                    tool_call_id: made,
                    content: vec![providers::ToolResultContent::Text {
                        text: "contents of a.txt".into()
                    }],
                    is_error: false,
                }],
            },
        ]
    );

    assert_eq!(host_continuity_broken(b, continued), None);
    assert!(
        reuses_previous_input(b, continued),
        "reused {} of {} input bytes",
        continued.cached_bytes,
        b.prompt_bytes
    );
    finish(again).await;
}
