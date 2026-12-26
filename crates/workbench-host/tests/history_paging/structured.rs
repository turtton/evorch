//! Tool rows, reasoning, notices and errors as clients read and receive them.
use super::*;
use event_bus::{AgentRunPhase, LifecycleEvent, ProviderEvent, ProviderFailureKind, ToolEvent};
use workbench_protocol::views::{ToolCallStatus, ToolCallView};

fn artifact(
    id: u8,
    title: &str,
    caption: Option<&str>,
    media_type: &str,
) -> event_bus::PresentedArtifact {
    event_bus::PresentedArtifact {
        artifact_id: format!("artifact-{id:032x}"),
        title: title.into(),
        caption: caption.map(Into::into),
        media_type: media_type.into(),
        path: "/store/blobs/never-published.png".into(),
        byte_len: 3,
        sha256: format!("{id:064x}"),
    }
}
fn presented(
    title: Option<&str>,
    caption: Option<&str>,
    artifacts: Vec<event_bus::PresentedArtifact>,
) -> ToolEvent {
    ToolEvent::ArtifactsPresented {
        run_id: "run-1".into(),
        presentation: event_bus::ArtifactPresentation {
            presentation_id: "presentation-1".into(),
            title: title.map(Into::into),
            caption: caption.map(Into::into),
            artifacts,
        },
    }
}
fn artifacts_row(
    message: &CommittedMessage,
) -> &workbench_protocol::namespaces::artifacts::ArtifactPresentationView {
    assert_eq!(message.role, MessageRole::Artifacts);
    assert!(message.tool.is_none());
    message.presentation.as_ref().unwrap()
}

fn save(f: &Fixture, kind: impl Into<event_bus::EventKind>) {
    f.store
        .handle()
        .append_event(None, &Event::new(kind))
        .unwrap();
}
fn started(call: &str, name: &str, input: serde_json::Value) -> ToolEvent {
    ToolEvent::ToolStarted {
        tool_name: name.into(),
        call_id: call.into(),
        input: Some(input),
        run_id: Some("run-1".into()),
        parent_call_id: None,
    }
}
fn completed(call: &str, name: &str, output: Option<String>, is_error: bool) -> ToolEvent {
    ToolEvent::ToolCompleted {
        tool_name: name.into(),
        call_id: call.into(),
        is_error,
        output,
        detail: None,
        run_id: Some("run-1".into()),
        parent_call_id: None,
    }
}
pub(super) fn read_all(
    f: &Fixture,
    direction: HistoryDirection,
    indexed: bool,
) -> Vec<CommittedMessage> {
    let mut items = Vec::new();
    let mut cursor = None;
    loop {
        let Query::Conversation(ConversationQuery::ReadCommittedHistory(mut q)) =
            history(PageRequest { cursor, limit: 3 })
        else {
            panic!()
        };
        q.direction = direction;
        let QueryReply::Conversation(ConversationReply::CommittedHistory(page)) = f.query(
            Query::Conversation(ConversationQuery::ReadCommittedHistory(q)),
        ) else {
            panic!()
        };
        assert_eq!(
            f.host.projection().history_route() == Some(HistoryRoute::Indexed),
            indexed
        );
        if direction == HistoryDirection::Backward {
            items.splice(0..0, page.items);
        } else {
            items.extend(page.items);
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            return items;
        }
    }
}
fn body_text(f: &Fixture, content: &MessageContent) -> String {
    let MessageContent::Body(reference) = content else {
        panic!("expected a deferred body")
    };
    let mut text = String::new();
    let mut offset = ByteOffset(0);
    loop {
        let QueryReply::Projection(ProjectionReply::Body(chunk)) =
            f.query(Query::Projection(ProjectionQuery::ReadBody(ReadBody {
                body_id: reference.body_id.clone(),
                offset,
                max_bytes: 65536,
            })))
        else {
            panic!()
        };
        text.push_str(&chunk.text);
        match chunk.next_offset {
            Some(next) => offset = next,
            None => return text,
        }
    }
}
fn inline(text: &str) -> MessageContent {
    MessageContent::Inline { text: text.into() }
}
fn tool(message: &CommittedMessage) -> &ToolCallView {
    assert_eq!(message.role, MessageRole::Tool);
    message.tool.as_ref().unwrap()
}

// Longer than the 2048 bytes from which a stored string is a body token, and within the 1000
// characters `present` accepts.
fn long_japanese(ch: char) -> String {
    ch.to_string().repeat(1000)
}
// Short, but a string that starts with the escape character is stored as a body as well.
const ESCAPED_TITLE: &str = "\u{e000}evorch-body:v1:looks like a token";
fn seeded_artifacts() -> Vec<event_bus::PresentedArtifact> {
    vec![
        artifact(2, "Chart\n1", Some(&long_japanese('い')), "image/png"),
        artifact(1, "\u{1}", Some("line one\nline two\u{7}"), "text/html"),
        artifact(2, "Chart again", None, "image/png"),
    ]
}

fn seed_every_kind(f: &Fixture) {
    save(
        f,
        started("call-1", "shell", serde_json::json!({"command": "ls -l"})),
    );
    save(
        f,
        MessageEvent::ReasoningCompleted {
            run_id: "run-1".into(),
            text: "look first".into(),
        },
    );
    save(
        f,
        MessageEvent::MessageCompleted {
            run_id: "run-1".into(),
            text: "listing".into(),
        },
    );
    save(f, completed("call-1", "shell", Some("a\nb".into()), false));
    save(
        f,
        started(
            "call-2",
            "grep",
            serde_json::json!({"pattern": "x", "path": "src"}),
        ),
    );
    save(
        f,
        ToolEvent::ToolCompleted {
            tool_name: "grep".into(),
            call_id: "call-2".into(),
            is_error: true,
            output: None,
            detail: Some(serde_json::json!({"request_id": "r-9"})),
            run_id: Some("run-1".into()),
            parent_call_id: Some("call-1".into()),
        },
    );
    save(f, started("call-p", "present", serde_json::json!({})));
    save(
        f,
        presented(
            Some(ESCAPED_TITLE),
            Some(&long_japanese('あ')),
            seeded_artifacts(),
        ),
    );
    save(
        f,
        completed("call-p", "present", Some("shown".into()), false),
    );
    save(
        f,
        ProviderEvent::RequestFailed {
            cursor_transport: None,
            request_id: "r".into(),
            provider: "anthropic".into(),
            profile: None,
            protocol: "p".into(),
            model: "m".into(),
            streaming: true,
            duration_ms: 1,
            failure: ProviderFailureKind::Timeout,
            run_id: Some("run-1".into()),
            purpose: None,
            detail: None,
        },
    );
    save(
        f,
        LifecycleEvent::AgentRunStateChanged {
            run_id: "run-1".into(),
            from: AgentRunPhase::Running,
            to: AgentRunPhase::Error,
            reason: Some("gave up".into()),
            waiting: None,
        },
    );
}

// Given: a thread with every kind of structured row
// Then: the indexed route, the legacy route and the live stream describe the same rows
#[test]
fn indexed_and_live_structured_history_agree() {
    let f = current_thread_fixture();
    let mut sub = f.subscribe();
    seed_every_kind(&f);
    let forward = read_all(&f, HistoryDirection::Forward, true);
    let live: Vec<_> = (0..forward.len())
        .map(|_| next_message(&f, &mut sub))
        .collect();
    assert_eq!(read_all(&f, HistoryDirection::Backward, true), forward);
    dirty(&f);
    assert_eq!(read_all(&f, HistoryDirection::Forward, false), forward);
    assert_eq!(read_all(&f, HistoryDirection::Backward, false), forward);
    let json = |rows: &[CommittedMessage]| serde_json::to_value(rows).unwrap();
    assert_eq!(json(&live), json(&forward));

    let roles: Vec<_> = forward.iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        vec![
            MessageRole::Reasoning,
            MessageRole::Assistant,
            MessageRole::Tool,
            MessageRole::Tool,
            MessageRole::Artifacts,
            MessageRole::Tool,
            MessageRole::Error,
            MessageRole::Error,
        ]
    );
    let card = artifacts_row(&forward[4]);
    assert_eq!(card.title.as_deref(), Some(ESCAPED_TITLE));
    assert_eq!(card.caption.as_deref(), Some(long_japanese('あ').as_str()));
    let shown: Vec<_> = card
        .artifacts
        .iter()
        .map(|a| {
            (
                a.artifact_id.clone(),
                a.title.as_str(),
                a.caption.clone(),
                a.media_type.as_str(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            (
                format!("artifact-{:032x}", 2),
                "Chart1",
                Some(long_japanese('い')),
                "image/png"
            ),
            (
                format!("artifact-{:032x}", 1),
                "Artifact",
                Some("line one\nline two".to_owned()),
                "text/html"
            ),
            (
                format!("artifact-{:032x}", 2),
                "Chart again",
                None,
                "image/png"
            ),
        ]
    );
    assert_eq!(card.artifacts[0].digest, format!("{:064x}", 2));
    assert_eq!(forward[4].content, inline(""));
    assert!(
        !serde_json::to_string(&forward)
            .unwrap()
            .contains("never-published")
    );
    let first = tool(&forward[2]);
    assert_eq!(first.tool_name, "shell");
    assert_eq!(first.input_summary.as_deref(), Some("ls -l"));
    assert_eq!(first.input, Some(inline("command: ls -l")));
    assert_eq!(first.status, ToolCallStatus::Succeeded);
    assert_eq!(forward[2].content, inline("a\nb"));
    let second = tool(&forward[3]);
    assert_eq!(second.status, ToolCallStatus::Failed);
    assert_eq!(second.parent_call_id.as_deref(), Some("call-1"));
    assert_eq!(second.input_summary.as_deref(), Some("\"x\" in src"));
    assert_eq!(forward[3].content, inline(""));
    assert!(second.detail.is_some());
    assert_eq!(forward[0].content, inline("look first"));
    assert!(forward.iter().all(|m| m.validate().is_ok()));
}

// Given: a large script and a secret in an argument of a completed call, with a page of
//        one row
// Then: reading pages resolves no blob, the script comes back as written and the secret
//       is masked
#[test]
fn run_js_input_preserves_source_and_redacts_secrets() {
    let f = current_thread_fixture();
    let secret = format!("sk-{}", "a".repeat(32));
    let code = format!("// {secret}\n{}", "console.log(1);\n".repeat(500));
    save(
        &f,
        started(
            "js",
            "run_js",
            serde_json::json!({"code": code, "timeout_ms": 1000}),
        ),
    );
    save(&f, completed("js", "run_js", Some("ok".into()), false));
    let meter = read_meter(&f);
    let rows = read_all(&f, HistoryDirection::Forward, true);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        meter.counts(),
        storage::test_support::BodyReadCounts::default(),
        "a page must not resolve large inputs"
    );
    let input = tool(&rows[0]).input.clone().unwrap();
    let shown = body_text(&f, &input);
    assert!(!shown.contains(&secret));
    assert!(shown.contains("[REDACTED:openai-style-key]"));
    assert!(shown.ends_with("console.log(1);\n"));
    assert!(
        shown.starts_with("// ") && !shown.contains("timeout_ms"),
        "the script is shown as written, not as an argument list: {shown:.40}"
    );
    assert_eq!(shown.matches("console.log(1);").count(), 500);
    assert!(
        tool(&rows[0])
            .input_summary
            .as_deref()
            .is_some_and(|s| s.starts_with("code ("))
    );
}

// Given: a small script run with a timeout argument
// Then: the input is the script exactly (the secret masked), whatever else the call sets
#[test]
fn run_js_input_is_the_script_even_with_other_arguments() {
    let f = current_thread_fixture();
    let secret = format!("sk-{}", "b".repeat(32));
    let code = format!("// {secret}\nreturn 1;\n");
    save(
        &f,
        started(
            "js",
            "run_js",
            serde_json::json!({"timeout_ms": 1000, "code": code}),
        ),
    );
    save(&f, completed("js", "run_js", Some("1".into()), false));
    for (indexed, dirty_first) in [(true, false), (false, true)] {
        if dirty_first {
            dirty(&f);
        }
        let rows = read_all(&f, HistoryDirection::Forward, indexed);
        let input = tool(&rows[0]).input.clone().unwrap();
        let MessageContent::Inline { text } = &input else {
            panic!("a small script stays inline")
        };
        assert!(text.ends_with("\nreturn 1;\n") && text.starts_with("// "));
        assert!(!text.contains("timeout_ms") && !text.contains(&secret));
    }
}

// Given: nested edit strings with JSON-sensitive characters around the tokenization
//       threshold, and a live input large enough to require a Body itself
// Then: live and actual committed inputs read back identically on both routes,
//       while neither observation nor paging resolves a stored blob
#[test]
fn nested_input_strings_match_live_before_and_after_tokenization() {
    use workbench_protocol::namespaces::ExecutionEvent;
    for bytes in [2047, 2048, 2049, 20 * 1024] {
        let f = current_thread_fixture();
        let special = "α\n\"quoted\"\\path\t\r\u{0001}";
        let first = format!("{special}{}", "x".repeat(bytes - special.len()));
        let second = first.replace("quoted", "second");
        assert_eq!(first.len(), bytes);
        let meter = read_meter(&f);
        let before = meter.counts();
        let mut sub = f.subscribe();
        let start = Event::new(started(
            "edit",
            "edit",
            serde_json::json!({
                "path": "src/lib.rs",
                "edits": [
                    {"old_string": "a\n\"before\"", "new_string": first},
                    {"old_string": "b\\before", "new_string": second},
                ],
            }),
        ));
        f.store.handle().append_event(None, &start).unwrap();
        f.runtime.event_bus().emit(start);
        let live = f.rt.block_on(async {
            loop {
                let envelope = sub.recv().await.unwrap();
                if let UiEvent::Execution(ExecutionEvent::ToolStarted { tool }) = envelope.event {
                    break tool;
                }
            }
        });
        assert_eq!(meter.counts(), before, "observing a start resolves no blob");
        let read = |input: &MessageContent| match input {
            MessageContent::Inline { text } => text.clone(),
            MessageContent::Body(_) => body_text(&f, input),
        };
        let live_input = live.input.as_ref().unwrap();
        assert_eq!(
            matches!(live_input, MessageContent::Body(_)),
            bytes == 20 * 1024
        );
        let shown_live = read(live_input);
        save(&f, completed("edit", "edit", Some("ok".into()), false));
        for (indexed, dirty_first) in [(true, false), (false, true)] {
            if dirty_first {
                dirty(&f);
            }
            let before = meter.counts();
            let rows = read_all(&f, HistoryDirection::Forward, indexed);
            assert_eq!(meter.counts(), before, "paging resolves no nested blob");
            assert_eq!(rows.len(), 1);
            let input = tool(&rows[0]).input.as_ref().unwrap();
            assert_eq!(matches!(input, MessageContent::Body(_)), bytes >= 2048);
            let shown = read(input);
            assert_eq!(shown, shown_live, "bytes={bytes}, indexed={indexed}");
            if bytes >= 2048 {
                assert!(shown.contains(&first) && shown.contains(&second));
            }
        }
    }
}

fn long_id(fill: char, len: usize) -> String {
    std::iter::repeat_n(fill, len).collect()
}

// Given: tool call ids at the protocol limit, and two ids that only differ after it
// Then: the limit's ids come back whole with their parent link; an id past it is refused
//       with a structured error and never shortened into another call's id
#[test]
fn tool_call_ids_are_kept_whole_or_refused() {
    let limit = workbench_protocol::limits::MAX_NAME_BYTES;
    let (call, parent) = (long_id('a', limit), long_id('p', limit));
    let f = current_thread_fixture();
    save(
        &f,
        started(&call, "shell", serde_json::json!({"command": "ls"})),
    );
    save(
        &f,
        ToolEvent::ToolCompleted {
            tool_name: "shell".into(),
            call_id: call.clone(),
            is_error: false,
            output: Some("x".into()),
            detail: None,
            run_id: Some("run-1".into()),
            parent_call_id: Some(parent.clone()),
        },
    );
    for (indexed, dirty_first) in [(true, false), (false, true)] {
        if dirty_first {
            dirty(&f);
        }
        let rows = read_all(&f, HistoryDirection::Forward, indexed);
        let view = tool(&rows[0]);
        assert_eq!(view.call_id, call);
        assert_eq!(view.parent_call_id.as_deref(), Some(parent.as_str()));
    }

    let (one, two) = (
        format!("{}1", long_id('c', limit)),
        format!("{}2", long_id('c', limit)),
    );
    for id in [&one, &two] {
        save(&f, completed(id, "shell", Some("y".into()), false));
    }
    assert_eq!(
        query_error(
            &f,
            history(PageRequest {
                cursor: None,
                limit: 10
            })
        ),
        ErrorCode::LimitExceeded
    );
}

// Given: a subscriber and a tool call whose id the protocol cannot carry
// Then: the stream does not skip the row or shorten its id: it asks clients to read again
#[test]
fn a_tool_call_id_past_the_limit_resyncs_the_stream() {
    let f = current_thread_fixture();
    let mut sub = f.subscribe();
    let id = long_id('z', workbench_protocol::limits::MAX_NAME_BYTES + 1);
    save(&f, completed(&id, "shell", Some("y".into()), false));
    f.rt.block_on(async {
        loop {
            match sub.recv().await.expect("open subscription").event {
                UiEvent::Projection(ProjectionEvent::ResyncRequired { .. }) => break,
                UiEvent::Conversation(ConversationEvent::MessageCommitted { message }) => {
                    panic!("a row with an unrepresentable id was published: {message:?}")
                }
                _ => {}
            }
        }
    });
}

// Wall clock stamps are explicit: the test does not depend on time spent executing it.
#[test]
fn durations_match_in_indexed_live_and_legacy_history_for_all_tool_names() {
    use std::time::{Duration, UNIX_EPOCH};
    let f = current_thread_fixture();
    let mut sub = f.subscribe();
    let at = |kind: ToolEvent, millis| {
        let mut event = Event::new(kind);
        event.meta.wall_clock = UNIX_EPOCH + Duration::from_millis(millis);
        f.store.handle().append_event(None, &event).unwrap();
    };
    for (call, name, input, start, end) in [
        (
            "shell",
            "shell",
            Some(serde_json::json!({"command":"true"})),
            Some(1000),
            2240,
        ),
        (
            "poll",
            "shell",
            Some(serde_json::json!({"action":"poll","job_id":"job-1"})),
            Some(3000),
            3100,
        ),
        ("wait", "wait", None, Some(4000), 4999),
        (
            "js",
            "run_js",
            Some(serde_json::json!({"code":"1"})),
            Some(6000),
            5000,
        ),
        ("missing", "delegate", None, None, 7000),
    ] {
        if let Some(start) = start {
            let mut kind = started(call, name, serde_json::Value::Null);
            if let ToolEvent::ToolStarted { input: value, .. } = &mut kind {
                *value = input;
            }
            at(kind, start);
        }
        at(completed(call, name, None, false), end);
    }
    let indexed = read_all(&f, HistoryDirection::Forward, true);
    assert_eq!(
        indexed
            .iter()
            .map(|m| tool(m).duration_ms)
            .collect::<Vec<_>>(),
        [Some(1240), Some(100), Some(999), None, None]
    );
    let live: Vec<_> = (0..indexed.len())
        .map(|_| next_message(&f, &mut sub))
        .collect();
    assert_eq!(live, indexed);
    // Invalidate via the existing trigger without changing a timestamp: `dirty`
    // advances the first start by 1ns, which correctly changes a floored duration.
    let db = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
    db.execute("UPDATE events SET wall_clock_ns=wall_clock_ns WHERE id=(SELECT MIN(id) FROM events WHERE run_id='run-1')", []).unwrap();
    assert_eq!(read_all(&f, HistoryDirection::Forward, false), indexed);
    rebuild(&f);
    assert_eq!(read_all(&f, HistoryDirection::Backward, true), indexed);
}

#[test]
fn completed_turns_are_stable_rows_across_live_indexed_and_legacy_history() {
    use workbench_protocol::wire::MessageCount;
    let f = current_thread_fixture();
    let mut sub = f.subscribe();
    let boundary = |context_len| {
        save(
            &f,
            LifecycleEvent::TurnCompleted {
                run_id: "run-1".into(),
                context_len,
            },
        )
    };
    append(&f, "first reply");
    boundary(2);
    boundary(2);
    append(&f, "second reply");
    boundary(4);
    boundary(2);
    append(&f, "later reply");
    let indexed = read_all(&f, HistoryDirection::Forward, true);
    assert_eq!(
        indexed
            .iter()
            .map(|m| (m.index, m.role, m.context_len))
            .collect::<Vec<_>>(),
        [
            (Sequence(0), MessageRole::Assistant, None),
            (
                Sequence(1),
                MessageRole::TurnBoundary,
                Some(MessageCount(2))
            ),
            (Sequence(2), MessageRole::Assistant, None),
            (
                Sequence(3),
                MessageRole::TurnBoundary,
                Some(MessageCount(4))
            ),
            (Sequence(4), MessageRole::Assistant, None),
        ]
    );
    for message in indexed
        .iter()
        .filter(|m| m.role == MessageRole::TurnBoundary)
    {
        message.validate().unwrap();
    }
    let live: Vec<_> = (0..indexed.len())
        .map(|_| next_message(&f, &mut sub))
        .collect();
    assert_eq!(live, indexed);
    assert_eq!(read_all(&f, HistoryDirection::Backward, true), indexed);
    dirty(&f);
    assert_eq!(read_all(&f, HistoryDirection::Forward, false), indexed);
    rebuild(&f);
    assert_eq!(read_all(&f, HistoryDirection::Backward, true), indexed);
}

#[test]
fn delivered_follow_up_keeps_its_acceptance_position_before_an_older_turn_boundary() {
    let f = current_thread_fixture();
    append(&f, "first reply");
    save(
        &f,
        LifecycleEvent::TurnCompleted {
            run_id: "run-1".into(),
            context_len: 2,
        },
    );
    let db = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
    db.execute_batch("
        UPDATE events SET wall_clock_ns=id+2 WHERE run_id='run-1';
        INSERT INTO host_input_receipts(prompt_id,run_id,root_run_id,text,status,accepted_at_ns,status_at_ns,acceptance_seq)
        VALUES ('s1','run-1','run-1','initial input','delivered',1,1,1),
               ('s2','run-1','run-1','accepted during generation','accepted',2,2,2);
    ").unwrap();
    rebuild(&f);
    let no_delivery = read_all(&f, HistoryDirection::Backward, true);
    assert_eq!(
        no_delivery.iter().map(|m| m.role).collect::<Vec<_>>(),
        [
            MessageRole::User,
            MessageRole::Assistant,
            MessageRole::TurnBoundary
        ]
    );

    // The checkpoint ends before S2's delivery. Once delivered, the transcript
    // still sorts S2 by its earlier acceptance time, not by the checkpoint cut.
    db.execute("UPDATE host_input_receipts SET status='delivered', status_at_ns=(SELECT MAX(wall_clock_ns)+1 FROM events WHERE run_id='run-1') WHERE prompt_id='s2'", []).unwrap();
    let indexed = read_all(&f, HistoryDirection::Backward, true);
    assert_eq!(
        indexed.iter().map(|m| m.role).collect::<Vec<_>>(),
        [
            MessageRole::User,
            MessageRole::User,
            MessageRole::Assistant,
            MessageRole::TurnBoundary
        ]
    );
    assert_eq!(
        indexed[1].content,
        MessageContent::Inline {
            text: "accepted during generation".into()
        }
    );
    assert_eq!(indexed[3].context_len, no_delivery[2].context_len);
    dirty(&f);
    assert_eq!(read_all(&f, HistoryDirection::Forward, false), indexed);
}

fn thread_history(thread: &str, limit: u32) -> Query {
    let Query::Conversation(ConversationQuery::ReadCommittedHistory(mut q)) =
        history(PageRequest {
            cursor: None,
            limit,
        })
    else {
        panic!()
    };
    q.thread = ThreadId::new(thread).unwrap();
    Query::Conversation(ConversationQuery::ReadCommittedHistory(q))
}

// Given: a saved presentation whose text is held as stored bodies, read page by page
// Then: reading resolves exactly the bodies the card shows (not the large text of other
//       rows) and keeps the same position on the indexed and the legacy route
#[test]
fn reading_a_card_resolves_only_its_own_bodies() {
    let f = current_thread_fixture();
    save(
        &f,
        MessageEvent::MessageCompleted {
            run_id: "run-1".into(),
            text: "x".repeat(20 * 1024),
        },
    );
    save(
        &f,
        presented(
            Some(ESCAPED_TITLE),
            Some("short"),
            vec![artifact(1, "A", Some(&long_japanese('う')), "image/png")],
        ),
    );
    save(
        &f,
        MessageEvent::MessageCompleted {
            run_id: "run-1".into(),
            text: "after".into(),
        },
    );
    let meter = read_meter(&f);
    let indexed = read_all(&f, HistoryDirection::Forward, true);
    assert_eq!(
        meter.counts().calls,
        2,
        "the title and the artifact's caption"
    );
    dirty(&f);
    let before = meter.counts().calls;
    let legacy = read_all(&f, HistoryDirection::Backward, false);
    assert_eq!(meter.counts().calls - before, 2);
    let place = |rows: &[CommittedMessage]| -> Vec<_> {
        rows.iter()
            .map(|m| (m.index, m.role, m.presentation.clone()))
            .collect()
    };
    assert_eq!(place(&legacy), place(&indexed));
    let roles: Vec<_> = indexed.iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        [
            MessageRole::Assistant,
            MessageRole::Artifacts,
            MessageRole::Assistant
        ]
    );
    assert_eq!(artifacts_row(&indexed[1]).caption.as_deref(), Some("short"));
}

// Given: a presentation that cannot be shown whole: too many artifacts, an artifact id of the
//        wrong shape, and a text body that is gone
// Then: reading the history fails with the matching error and never returns the row without
//       an item, on both routes, and the stream asks clients to read again
#[test]
fn an_unrepresentable_presentation_fails_the_read_and_resyncs_the_stream() {
    let many = || {
        (0..9)
            .map(|i| artifact(i, "A", None, "image/png"))
            .collect()
    };
    let misshapen = || {
        let mut bad = artifact(1, "A", None, "image/png");
        bad.artifact_id = "artifact-1".into();
        vec![bad]
    };
    let gone = || vec![artifact(1, "A", Some(&long_japanese('え')), "image/png")];
    let cases: [(Vec<event_bus::PresentedArtifact>, ErrorCode); 3] = [
        (many(), ErrorCode::LimitExceeded),
        (misshapen(), ErrorCode::StorageUnavailable),
        (gone(), ErrorCode::StorageUnavailable),
    ];
    for (index, (artifacts, code)) in cases.into_iter().enumerate() {
        let f = current_thread_fixture();
        let mut sub = f.subscribe();
        save(&f, presented(None, None, artifacts));
        if index == 2 {
            let db = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
            db.pragma_update(None, "foreign_keys", false).unwrap();
            assert_eq!(db.execute("DELETE FROM content_blobs", []).unwrap(), 1);
        }
        for dirty_first in [false, true] {
            if dirty_first {
                dirty(&f);
            }
            assert_eq!(
                query_error(&f, thread_history("thread-1", 10)),
                code,
                "case {index}"
            );
        }
        f.rt.block_on(async {
            loop {
                match sub.recv().await.expect("open subscription").event {
                    UiEvent::Projection(ProjectionEvent::ResyncRequired { .. }) => break,
                    UiEvent::Conversation(ConversationEvent::MessageCommitted { message }) => {
                        panic!("an unrepresentable presentation was published: {message:?}")
                    }
                    _ => {}
                }
            }
        });
    }
}

// Given: a presentation that is not stored yet, then a stored message
// Then: only the stored rows reach a subscriber, and the card, once stored, arrives at the
//       position it was saved at
#[test]
fn a_card_is_published_only_after_it_is_stored() {
    let f = current_thread_fixture();
    let mut sub = f.subscribe();
    f.runtime.event_bus().emit(Event::new(presented(
        Some("unsaved"),
        None,
        vec![artifact(1, "A", None, "image/png")],
    )));
    let says = |text: &str| {
        let event = Event::new(MessageEvent::MessageCompleted {
            run_id: "run-1".into(),
            text: text.into(),
        });
        f.store.handle().append_event(None, &event).unwrap();
        f.runtime.event_bus().emit(event);
    };
    says("before");
    let first = next_message(&f, &mut sub);
    assert_eq!(
        (first.role, first.index),
        (MessageRole::Assistant, Sequence(0))
    );
    let card = Event::new(presented(
        Some("saved"),
        None,
        vec![artifact(1, "A", None, "image/png")],
    ));
    f.store.handle().append_event(None, &card).unwrap();
    f.runtime.event_bus().emit(card);
    says("after");
    let second = next_message(&f, &mut sub);
    assert_eq!(
        (second.role, second.index),
        (MessageRole::Artifacts, Sequence(1))
    );
    assert_eq!(artifacts_row(&second).title.as_deref(), Some("saved"));
    let third = next_message(&f, &mut sub);
    assert_eq!(
        (third.role, third.index),
        (MessageRole::Assistant, Sequence(2))
    );
    let stored = read_all(&f, HistoryDirection::Forward, true);
    assert_eq!(stored, [first, second, third]);
}

// Given: a conversation that belongs to no project
// Then: its card is a row like any other
#[test]
fn a_card_of_a_conversation_without_a_project_is_readable() {
    let f = current_thread_fixture();
    f.store
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "loose".into(),
            project_id: None,
            project_root: None,
            title: Some("Loose".into()),
            root_run_id: Some("run-loose".into()),
            ..Default::default()
        }])
        .unwrap();
    save(
        &f,
        ToolEvent::ArtifactsPresented {
            run_id: "run-loose".into(),
            presentation: event_bus::ArtifactPresentation {
                presentation_id: "presentation-1".into(),
                title: None,
                caption: None,
                artifacts: vec![artifact(1, "A", None, "image/png")],
            },
        },
    );
    let QueryReply::Conversation(ConversationReply::CommittedHistory(page)) =
        f.query(thread_history("loose", 10))
    else {
        panic!()
    };
    assert_eq!(page.items.len(), 1);
    assert_eq!(artifacts_row(&page.items[0]).artifacts.len(), 1);
    assert!(page.items[0].validate().is_ok());
}

// Given: presentations in a history that exists before the host starts
// Then: a host opened on it restores each card at its saved position
#[test]
fn cards_are_restored_when_the_core_is_reopened() {
    let f = Fixture::with_history(|store, _| {
        let save = |kind: ToolEvent| {
            store
                .handle()
                .append_event(None, &Event::new(kind))
                .unwrap();
        };
        let says = |text: &str| {
            store
                .handle()
                .append_event(
                    None,
                    &Event::new(MessageEvent::MessageCompleted {
                        run_id: "run-1".into(),
                        text: text.into(),
                    }),
                )
                .unwrap();
        };
        says("one");
        save(presented(
            None,
            Some(&long_japanese('お')),
            vec![artifact(1, "A", None, "text/html")],
        ));
        says("two");
        save(presented(None, None, vec![]));
    });
    let rows = read_all(&f, HistoryDirection::Forward, true);
    let shape: Vec<_> = rows.iter().map(|m| (m.index.0, m.role)).collect();
    assert_eq!(
        shape,
        [
            (0, MessageRole::Assistant),
            (1, MessageRole::Artifacts),
            (2, MessageRole::Assistant),
            (3, MessageRole::Artifacts),
        ]
    );
    assert_eq!(
        artifacts_row(&rows[1]).caption.as_deref(),
        Some(long_japanese('お').as_str())
    );
    assert!(artifacts_row(&rows[3]).artifacts.is_empty());
    dirty(&f);
    assert_eq!(read_all(&f, HistoryDirection::Forward, false), rows);
}
fn compacted(
    run: &str,
    reason: event_bus::CompactionReason,
    before: u64,
) -> event_bus::CompactionEvent {
    compacted_with(
        run,
        &format!("op-{before}"),
        "ckpt",
        &format!("summary {before}"),
        reason,
        before,
    )
}

fn compacted_with(
    run: &str,
    operation: &str,
    checkpoint: &str,
    summary: &str,
    reason: event_bus::CompactionReason,
    before: u64,
) -> event_bus::CompactionEvent {
    event_bus::CompactionEvent::Compacted {
        operation_id: operation.into(),
        run_id: run.into(),
        reason,
        threshold: 0.4,
        context_window_tokens: 200_000,
        window_source: Default::default(),
        estimated_tokens_before: before,
        estimated_tokens_after: 24_000,
        compacted_range_start: 1,
        compacted_range_end: 4,
        checkpoint_id: checkpoint.into(),
        summary: summary.into(),
    }
}

// Given: a run with replies around a compaction of every reason, a failed attempt (it leaves no
//        Compacted event) and a progress event
// When: the history is read live, from the index, backwards, after the index is dirtied and
//       after it is rebuilt
// Then: every success is one row at its place, with its reason, operation, sizes, window,
//       range, checkpoint and its summary as the content, the failed attempt is no row, and
//       every route agrees
#[test]
fn compaction_rows_are_stable_across_live_indexed_and_legacy_history() {
    use event_bus::{CompactionEvent, CompactionReason};
    use workbench_protocol::views::{CompactionOrigin, CompactionView};
    let f = current_thread_fixture();
    let mut sub = f.subscribe();
    append(&f, "before");
    save(&f, compacted("run-1", CompactionReason::Automatic, 150_000));
    save(&f, compacted("run-1", CompactionReason::Manual, 182_000));
    append(&f, "between");
    save(&f, compacted("run-1", CompactionReason::Agent, 1_000));
    save(&f, compacted("run-1", CompactionReason::ModelSwitch, 2_000));
    save(
        &f,
        CompactionEvent::Aborted {
            run_id: "run-1".into(),
            operation_id: "op".into(),
        },
    );
    save(
        &f,
        compacted(
            "run-1",
            CompactionReason::Idle {
                delay_minutes: 55,
                threshold_percent: 40,
            },
            90_000,
        ),
    );
    append(&f, "after");

    let view = |origin, before: u64| CompactionView {
        origin,
        tokens_before: before,
        tokens_after: 24_000,
        operation: Some(format!("op-{before}")),
        context_window_tokens: 200_000,
        threshold_percent: 40,
        range_start: 1,
        range_end: 4,
        checkpoint_id: "ckpt".into(),
        checkpoint_id_truncated: false,
    };
    let indexed = read_all(&f, HistoryDirection::Forward, true);
    assert_eq!(
        indexed
            .iter()
            .map(|m| (m.index, m.role, m.compaction.clone()))
            .collect::<Vec<_>>(),
        [
            (Sequence(0), MessageRole::Assistant, None),
            (
                Sequence(1),
                MessageRole::Compaction,
                Some(view(CompactionOrigin::Automatic, 150_000))
            ),
            (
                Sequence(2),
                MessageRole::Compaction,
                Some(view(CompactionOrigin::Manual, 182_000))
            ),
            (Sequence(3), MessageRole::Assistant, None),
            (
                Sequence(4),
                MessageRole::Compaction,
                Some(view(CompactionOrigin::Agent, 1_000))
            ),
            (
                Sequence(5),
                MessageRole::Compaction,
                Some(view(CompactionOrigin::ModelSwitch, 2_000))
            ),
            (
                Sequence(6),
                MessageRole::Compaction,
                Some(view(CompactionOrigin::Idle { delay_minutes: 55 }, 90_000))
            ),
            (Sequence(7), MessageRole::Assistant, None),
        ]
    );
    for message in indexed.iter().filter(|m| m.role == MessageRole::Compaction) {
        message.validate().unwrap();
        let before = message.compaction.as_ref().unwrap().tokens_before;
        assert_eq!(message.content, inline(&format!("summary {before}")));
        assert_eq!(message.context_len, None);
    }
    let live: Vec<_> = (0..indexed.len())
        .map(|_| next_message(&f, &mut sub))
        .collect();
    assert_eq!(live, indexed);
    assert_eq!(read_all(&f, HistoryDirection::Backward, true), indexed);
    dirty(&f);
    assert_eq!(read_all(&f, HistoryDirection::Forward, false), indexed);
    rebuild(&f);
    assert_eq!(read_all(&f, HistoryDirection::Backward, true), indexed);
}

// Given: a compaction whose operation id and checkpoint id are longer than a name may be, and
//        a large summary, between ordinary replies
// When: the history is read live and from the index
// Then: the row exists and is valid: the checkpoint id is cut and says so, the operation key is
//       dropped rather than cut, the large summary is a body read in full on demand, and the
//       replies around it are still read
#[test]
fn an_oversized_compaction_row_is_shown_cut_instead_of_failing_the_history() {
    use event_bus::CompactionReason;
    let f = current_thread_fixture();
    let mut sub = f.subscribe();
    append(&f, "before");
    let summary = "あ".repeat(20_000);
    save(
        &f,
        compacted_with(
            "run-1",
            &"o".repeat(300),
            &"c".repeat(300),
            &summary,
            CompactionReason::Manual,
            5,
        ),
    );
    append(&f, "after");
    let indexed = read_all(&f, HistoryDirection::Forward, true);
    assert_eq!(
        indexed.iter().map(|m| m.role).collect::<Vec<_>>(),
        [
            MessageRole::Assistant,
            MessageRole::Compaction,
            MessageRole::Assistant
        ]
    );
    let row = &indexed[1];
    row.validate().unwrap();
    let view = row.compaction.as_ref().unwrap();
    assert_eq!(view.operation, None);
    assert!(view.checkpoint_id_truncated);
    assert_eq!(view.checkpoint_id, "c".repeat(256));
    assert!(matches!(row.content, MessageContent::Body(_)));
    assert_eq!(body_text(&f, &row.content), summary);
    let live: Vec<_> = (0..indexed.len())
        .map(|_| next_message(&f, &mut sub))
        .collect();
    assert_eq!(live[0], indexed[0]);
    assert_eq!(live[2], indexed[2]);
    assert_eq!(live[1].compaction, row.compaction);
    assert_eq!(body_text(&f, &live[1].content), summary);
}

// Given: a reasoning streamed as fragments before it was accepted, written once through the
// recorder (which no longer stores fragments) and once into a database that still holds the
// fragment rows older builds stored
// Then: both databases read back the accepted reasoning and answer only, as the same rows
#[test]
fn reasoning_history_is_the_accepted_row_with_or_without_stored_fragments() {
    let read = |stored_fragments: bool| {
        let f = current_thread_fixture();
        let mut sub = f.subscribe();
        let mut bridge = recorder::storage_bridge::StorageBridge::new(f.store.handle(), "session");
        for n in 0..3 {
            let fragment = Event::new(MessageEvent::ReasoningDelta {
                run_id: Some("run-1".into()),
                delta: format!("look {n} "),
            });
            if stored_fragments {
                f.store.handle().append_event(None, &fragment).unwrap();
            } else {
                bridge.handle_event(&fragment).unwrap();
            }
        }
        for kind in [
            MessageEvent::ReasoningCompleted {
                run_id: "run-1".into(),
                text: "look 0 look 1 look 2 ".into(),
            },
            MessageEvent::MessageCompleted {
                run_id: "run-1".into(),
                text: "answer".into(),
            },
        ] {
            save(&f, kind);
        }
        let sql = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
        let stored: usize = sql
            .query_row(
                "SELECT count(*) FROM events WHERE subkind='ReasoningDelta'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, if stored_fragments { 3 } else { 0 });
        let indexed = read_all(&f, HistoryDirection::Forward, true);
        let live: Vec<_> = (0..indexed.len())
            .map(|_| next_message(&f, &mut sub))
            .collect();
        assert_eq!(live, indexed);
        // Invalidate the index through a committed row: the fragment rows are not part of it.
        sql.execute(
            "UPDATE events SET wall_clock_ns=wall_clock_ns+1 WHERE subkind='ReasoningCompleted'",
            [],
        )
        .unwrap();
        assert_eq!(read_all(&f, HistoryDirection::Forward, false), indexed);
        indexed
    };
    let fresh = read(false);
    assert_eq!(
        fresh
            .iter()
            .map(|m| (m.role, m.content.clone()))
            .collect::<Vec<_>>(),
        [
            (MessageRole::Reasoning, inline("look 0 look 1 look 2 ")),
            (MessageRole::Assistant, inline("answer")),
        ]
    );
    let legacy = read(true);
    assert_eq!(
        legacy
            .iter()
            .map(|m| (m.role, m.content.clone()))
            .collect::<Vec<_>>(),
        fresh
            .iter()
            .map(|m| (m.role, m.content.clone()))
            .collect::<Vec<_>>()
    );
}

fn labels(items: &[CommittedMessage]) -> Vec<&str> {
    items
        .iter()
        .map(|message| {
            message
                .tool
                .as_ref()
                .map_or_else(|| super::super::inline(message), |tool| &tool.call_id)
        })
        .collect()
}

fn paged(f: &Fixture, direction: HistoryDirection, limit: u32) -> Vec<CommittedMessage> {
    let mut items = Vec::new();
    let mut cursor = None;
    loop {
        let Query::Conversation(ConversationQuery::ReadCommittedHistory(mut q)) =
            history(PageRequest { cursor, limit })
        else {
            panic!()
        };
        q.direction = direction;
        let QueryReply::Conversation(ConversationReply::CommittedHistory(page)) = f.query(
            Query::Conversation(ConversationQuery::ReadCommittedHistory(q)),
        ) else {
            panic!()
        };
        assert_eq!(
            f.host.projection().history_route(),
            Some(HistoryRoute::Indexed)
        );
        if direction == HistoryDirection::Backward {
            items.splice(0..0, page.items);
        } else {
            items.extend(page.items);
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            return items;
        }
    }
}

/// The rows a subscription holds now, as `MessageCommitted` published them.
fn streamed(sub: &mut workbench_host::subscriptions::Subscription) -> Vec<CommittedMessage> {
    use std::future::Future;
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    let mut rows = Vec::new();
    while let std::task::Poll::Ready(Some(event)) = std::pin::pin!(sub.recv()).poll(&mut cx) {
        match event.event {
            UiEvent::Conversation(ConversationEvent::MessageCommitted { message }) => {
                rows.push(message);
            }
            UiEvent::Conversation(ConversationEvent::HistoryInvalidated { .. })
            | UiEvent::Projection(ProjectionEvent::ResyncRequired { .. }) => {
                panic!("nothing was published before the rows")
            }
            _ => {}
        }
    }
    rows
}

// P1 to P3 (#2089). Given: inputs accepted around running tool calls in every shape, a
//        reminder, and a child run writing right behind a completion an input follows
// When: the history is read from the index from both ends and one row at a time, live, from
//       the dirtied index's legacy route and after a rebuild
// Then: every route puts each input behind the calls that were running when it was accepted
#[test]
fn inputs_accepted_during_tool_calls_follow_them_on_every_route() {
    let f = current_thread_fixture();
    let sql = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
    sql.execute(
        "INSERT INTO thread_runs(thread_id,run_id,root_run_id,depth) VALUES ('thread-1','run-2','run-1',1)",
        [],
    )
    .unwrap();
    f.store
        .handle()
        .upsert_run_context(&storage::RunContextRecord {
            run_id: "run-2".into(),
            role: "worker".into(),
            name: "child".into(),
            parent_run_id: Some("run-1".into()),
            config_json: "{}".into(),
            messages_json: "[]".into(),
            checkpoints_json: "[]".into(),
            terminal_phase: "done".into(),
            restorable: false,
            updated_at_ns: 1,
            host_inputs_json: "[]".into(),
        })
        .unwrap();
    let mut sub = f.subscribe();
    let clock = std::cell::Cell::new(0_u64);
    let tick = || {
        clock.set(clock.get() + 10);
        clock.get()
    };
    let start = |call: &str| {
        call_started(&f, tick(), call);
    };
    let done = |call: &str| {
        call_completed(&f, tick(), call);
    };
    let input = |id: &str| delivered(&f, id, tick() as i64);
    let say = |text: &str| {
        said(&f, tick(), text);
    };

    start("A1");
    input("i1");
    done("A1");
    for text in ["child-one", "child-two"] {
        saved_event(&f, tick(), answer("run-2", text));
    }
    say("end-1");

    start("A2");
    input("i2a");
    done("A2");
    input("i2b");
    say("x2");
    start("B2");
    done("B2");
    say("end-2");

    start("A3");
    start("C3");
    input("i3");
    done("A3");
    done("C3");
    say("end-3");

    start("A4");
    input("i4");
    start("C4");
    done("A4");
    done("C4");
    say("end-4");

    start("A5");
    input("i5");
    start("B5");
    done("A5");
    say("end-5");

    start("A6");
    input("i6a");
    start("B6");
    input("i6b");
    done("A6");
    done("B6");
    say("end-6");

    start("A7");
    done("A7");
    input("i7");
    start("B7");
    done("B7");
    say("end-7");

    start("compact");
    input("i8");
    saved_event(
        &f,
        tick(),
        ProviderEvent::RequestFailed {
            cursor_transport: None,
            request_id: "r".into(),
            provider: "anthropic".into(),
            profile: None,
            protocol: "p".into(),
            model: "m".into(),
            streaming: true,
            duration_ms: 1,
            failure: ProviderFailureKind::Timeout,
            run_id: Some("run-1".into()),
            purpose: None,
            detail: None,
        },
    );
    saved_event(
        &f,
        tick(),
        LifecycleEvent::AgentRunStateChanged {
            run_id: "run-1".into(),
            from: AgentRunPhase::Running,
            to: AgentRunPhase::Waiting,
            reason: None,
            waiting: None,
        },
    );
    saved_event(
        &f,
        tick(),
        compacted_with(
            "run-1",
            "operation",
            "checkpoint",
            "summary",
            event_bus::CompactionReason::Agent,
            100,
        ),
    );
    done("compact");
    say("end-8");

    input("i9");
    done("X9");
    say("end-9");

    start("A10");
    delivered(&f, "i10", clock.get() as i64 + 10);
    done("A10");
    say("end-10");

    start("A11");
    let due = tick() as i64;
    sql.execute(
        "INSERT INTO reminders (id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creation_key,time_spec,state,delivered_at_ns,receiver_run_id,wake_kind)
         VALUES ('due',?1,'thread-1',0,0,'due','human','due','test','delivered',?2,'run-1','running')",
        rusqlite::params![common::project().as_str(), due],
    )
    .unwrap();
    sql.execute(
        "INSERT INTO host_input_receipts (prompt_id,run_id,root_run_id,text,status,accepted_at_ns,status_at_ns,provenance_json)
         VALUES ('harness-notice:reminder:due','run-1','run-1','','delivered',?1,?1,?2)",
        rusqlite::params![
            due,
            serde_json::json!({"kind":"reminder","notification_id":"reminder:due",
                "destination_thread_id":"thread-1"})
            .to_string()
        ],
    )
    .unwrap();
    input("i11");
    done("A11");
    say("end-11");

    start("orphan");
    start("B12");
    input("i12");
    done("B12");
    saved_event(
        &f,
        tick(),
        MessageEvent::ReasoningCompleted {
            run_id: "run-1".into(),
            text: "end-12".into(),
        },
    );

    // Still running at the end: the second input has no place yet and stays behind.
    start("A13");
    input("i13a");
    start("B13");
    input("i13b");
    done("A13");

    let expected = [
        "A1",
        "i1",
        "child-one",
        "child-two",
        "end-1", //
        "A2",
        "i2a",
        "i2b",
        "x2",
        "B2",
        "end-2", //
        "A3",
        "C3",
        "i3",
        "end-3", //
        "A4",
        "i4",
        "C4",
        "end-4", //
        "A5",
        "i5",
        "end-5", //
        "A6",
        "i6a",
        "B6",
        "i6b",
        "end-6", //
        "A7",
        "i7",
        "B7",
        "end-7", //
        "Request to anthropic (m) failed: timeout",
        "summary",
        "compact",
        "i8",
        "end-8", //
        "i9",
        "X9",
        "end-9", //
        "A10",
        "i10",
        "end-10", //
        "A11",
        "due",
        "i11",
        "end-11", //
        "B12",
        "i12",
        "end-12", //
        "A13",
        "i13a",
        "i13b",
    ];
    f.host.projection().refresh().unwrap();
    let live = streamed(&mut sub);
    let indexed = read_all(&f, HistoryDirection::Forward, true);
    assert_eq!(labels(&indexed), expected);
    assert_eq!(read_all(&f, HistoryDirection::Backward, true), indexed);
    for direction in [HistoryDirection::Forward, HistoryDirection::Backward] {
        assert_eq!(paged(&f, direction, 1), indexed);
    }
    // Reminders are not published as committed messages.
    let published: Vec<_> = indexed
        .iter()
        .filter(|m| m.role != MessageRole::Reminder)
        .cloned()
        .collect();
    assert_eq!(live, published);
    dirty(&f);
    assert_eq!(read_all(&f, HistoryDirection::Forward, false), indexed);
    assert_eq!(read_all(&f, HistoryDirection::Backward, false), indexed);
    rebuild(&f);
    assert_eq!(read_all(&f, HistoryDirection::Forward, true), indexed);
    assert_eq!(read_all(&f, HistoryDirection::Backward, true), indexed);
}

// U4b (#2089). A compressed tool start places an input the same way on every route.
#[test]
fn a_compressed_tool_start_places_the_input_on_every_route() {
    let f = current_thread_fixture();
    let mut sub = f.subscribe();
    let start = serde_json::to_vec(&event_bus::EventKind::from(started(
        "call",
        "shell",
        serde_json::json!({"command": "a".repeat(32 * 1024)}),
    )))
    .unwrap();
    let start = zstd::stream::encode_all(start.as_slice(), 1).unwrap();
    rusqlite::Connection::open(f.dir.path().join("host.db"))
        .unwrap()
        .execute(
            "INSERT INTO events(schema_version,run_id,kind,subkind,wall_clock_ns,monotonic_ns,payload) VALUES (1,'run-1','Tool','ToolStarted',10,0,?1)",
            [start],
        )
        .unwrap();
    delivered(&f, "in", 15);
    call_completed(&f, 20, "call");
    f.host.projection().refresh().unwrap();
    // Each read registers its own id for the deferred input, so rows compare by what they are.
    let order = |items: &[CommittedMessage]| {
        items
            .iter()
            .map(|m| (m.index.get(), m.role))
            .collect::<Vec<_>>()
    };
    let expected = [(0, MessageRole::Tool), (1, MessageRole::User)];
    assert_eq!(order(&streamed(&mut sub)), expected);
    rebuild(&f);
    let indexed = read_all(&f, HistoryDirection::Forward, true);
    assert_eq!(order(&indexed), expected);
    assert!(tool(&indexed[0]).input.is_some());
    dirty(&f);
    assert_eq!(
        order(&read_all(&f, HistoryDirection::Forward, false)),
        expected
    );
}
