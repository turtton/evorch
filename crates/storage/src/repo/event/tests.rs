use std::time::UNIX_EPOCH;

use event_bus::{
    AgentMessage, AgentMessageEvent, AgentMessageKind, CompactionEvent, CompactionReason,
    DeliveryDisposition, EventMeta, LifecycleEvent, MessageEvent, OrchestratorEvent, UsageEvent,
};

use super::*;

fn fixture() -> Connection {
    let connection = Connection::open_in_memory().unwrap();
    crate::migrations::apply_migrations(&connection).unwrap();
    connection
}

fn event(nanos: u64) -> Event {
    Event {
        meta: EventMeta {
            schema_version: 1,
            monotonic: Duration::from_nanos(nanos),
            wall_clock: UNIX_EPOCH + Duration::from_nanos(nanos),
        },
        kind: LifecycleEvent::Started {
            session_id: "s1".into(),
        }
        .into(),
    }
}

#[test]
fn append_then_list_preserves_full_event() {
    // Given: 移行済み DB と完全な時計情報を持つイベント
    let connection = fixture();
    let expected = event(42);
    let mut accounting = EventAccounting::default();

    // When: イベントを追記して全件取得する
    append_event(
        &connection,
        Some("s1"),
        &expected,
        &HardLimits::default(),
        &mut accounting,
    )
    .unwrap();
    let stored = list_by_session(&connection, "s1").unwrap();

    // Then: イベント全体が一致する
    assert_eq!(stored[0].event, expected);
}

#[test]
fn message_delta_with_run_id_round_trips_through_sqlite() {
    // Given: 移行済み DB と run_id を持つメッセージ差分
    let connection = fixture();
    let expected = Event {
        meta: EventMeta {
            schema_version: event_bus::SCHEMA_VERSION,
            monotonic: Duration::ZERO,
            wall_clock: UNIX_EPOCH,
        },
        kind: MessageEvent::MessageDelta {
            delta: "hi".into(),
            run_id: Some("run-7".into()),
        }
        .into(),
    };
    let mut accounting = EventAccounting::default();

    // When: イベントを SQLite へ追記して一覧を取得する
    append_event(
        &connection,
        Some("s1"),
        &expected,
        &HardLimits::default(),
        &mut accounting,
    )
    .unwrap();
    let stored = list_by_session(&connection, "s1").unwrap();

    // Then: run_id を含むイベント全体が一致する
    assert_eq!(stored[0].event, expected);
}

#[test]
fn reasoning_delta_with_run_id_round_trips_through_sqlite() {
    // Given: 移行済み DB と run_id を持つ推論差分
    let connection = fixture();
    let expected = Event {
        meta: EventMeta {
            schema_version: event_bus::SCHEMA_VERSION,
            monotonic: Duration::ZERO,
            wall_clock: UNIX_EPOCH,
        },
        kind: MessageEvent::ReasoningDelta {
            delta: "thinking".into(),
            run_id: Some("run-7".into()),
        }
        .into(),
    };
    let mut accounting = EventAccounting::default();

    // When: イベントを SQLite へ追記して一覧を取得する
    append_event(
        &connection,
        Some("s1"),
        &expected,
        &HardLimits::default(),
        &mut accounting,
    )
    .unwrap();
    let stored = list_by_session(&connection, "s1").unwrap();

    // Then: run_id を含むイベント全体が一致する
    assert_eq!(stored[0].event, expected);
}

#[test]
fn published_prompt_and_result_with_run_id_round_trip_through_sqlite() {
    let connection = fixture();
    let mut accounting = EventAccounting::default();
    let kinds = [
        LifecycleEvent::TaskPromptPublished {
            run_id: "run-7".into(),
            parent_run_id: Some("run-1".into()),
            agent_name: "worker-alpha".into(),
            role: "worker".into(),
            prompt: "最終指示\nMemory lesson and team task".into(),
            user_text: None,
            skills: Vec::new(),
        }
        .into(),
        MessageEvent::FinalResultPublished {
            run_id: "run-7".into(),
            text: "完了\n\nFull result text\n".into(),
        }
        .into(),
    ];
    for (index, kind) in kinds.into_iter().enumerate() {
        let expected = Event {
            kind,
            ..event(index as u64 + 1)
        };
        append_event(
            &connection,
            Some("s1"),
            &expected,
            &HardLimits::default(),
            &mut accounting,
        )
        .unwrap();
        let stored = list_by_session(&connection, "s1").unwrap();
        assert_eq!(stored[index].session_id.as_deref(), Some("s1"));
        assert_eq!(stored[index].event, expected);
        // Like MessageDelta, per-run attribution is kept in the JSON payload;
        // the events table indexes the caller-supplied session_id, not run_id.
        let value = serde_json::to_value(&stored[index].event.kind).unwrap();
        assert_eq!(value["payload"]["payload"]["run_id"], "run-7");
    }
    assert!(
        list_by_session(&connection, "other-session")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn legacy_delta_row_without_run_id_reads_as_none() {
    // Given: run_id のない旧形式のメッセージ差分行
    let connection = fixture();
    connection
        .execute(
            "INSERT INTO events (session_id, schema_version, monotonic_ns, wall_clock_ns, kind, payload) \
             VALUES ('s1', 1, 0, 0, 'Message', '{\"kind\":\"Message\",\"payload\":{\"kind\":\"MessageDelta\",\"payload\":{\"delta\":\"old\"}}}')",
            [],
        )
        .unwrap();

    // When: セッションのイベントを読み出す
    let stored = list_by_session(&connection, "s1").unwrap();

    // Then: 旧形式の欠落した run_id は None として復元される
    assert_eq!(
        stored[0].event.kind,
        MessageEvent::MessageDelta {
            delta: "old".into(),
            run_id: None,
        }
        .into()
    );
}

#[test]
fn legacy_reasoning_delta_row_without_run_id_reads_as_none() {
    // Given: run_id のない旧形式の推論差分行
    let connection = fixture();
    connection
        .execute(
            "INSERT INTO events (session_id, schema_version, monotonic_ns, wall_clock_ns, kind, payload) \
             VALUES ('s1', 1, 0, 0, 'Message', '{\"kind\":\"Message\",\"payload\":{\"kind\":\"ReasoningDelta\",\"payload\":{\"delta\":\"old reasoning\"}}}')",
            [],
        )
        .unwrap();

    // When: セッションのイベントを読み出す
    let stored = list_by_session(&connection, "s1").unwrap();

    // Then: 旧形式の欠落した run_id は None として復元される
    assert_eq!(
        stored[0].event.kind,
        MessageEvent::ReasoningDelta {
            delta: "old reasoning".into(),
            run_id: None,
        }
        .into()
    );
}

#[test]
fn rejected_event_does_not_advance_accounting() {
    // Given: 一件だけ収まるセッション上限と既存セッション
    let connection = fixture();
    connection
        .execute(
            "INSERT INTO sessions (id, status, created_at_ns, updated_at_ns) \
             VALUES ('s1', 'running', 0, 0)",
            [],
        )
        .unwrap();
    let accepted = event(1);
    let event_len = u64::try_from(serde_json::to_string(&accepted.kind).unwrap().len()).unwrap();
    let limits = HardLimits {
        max_session_bytes: event_len,
        ..HardLimits::default()
    };
    let mut accounting = EventAccounting::default();
    append_event(&connection, Some("s1"), &accepted, &limits, &mut accounting).unwrap();
    let before = accounting.clone();

    // When: 上限を超えるイベントを追記する
    let result = append_event(&connection, Some("s1"), &event(2), &limits, &mut accounting);

    // Then: キャッシュと DB は変更されない
    assert!(matches!(
        result,
        Err(StorageError::LimitExceeded {
            limit: LimitKind::SessionSize,
            ..
        })
    ));
    assert_eq!(accounting, before);
    assert_eq!(list_all_ordered(&connection).unwrap().len(), 1);
    assert_eq!(
        connection
            .query_row(
                "SELECT total_event_bytes FROM sessions WHERE id = 's1'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        i64::try_from(event_len).unwrap()
    );
}

#[test]
fn day_start_floors_to_utc_midnight_and_rejects_overflow() {
    // Given: UTC 二日目の途中と i64 範囲外の壁時計
    let second_day = UNIX_EPOCH + Duration::from_nanos(NANOS_PER_DAY as u64 + 7);
    // Windows の SystemTime は 100ns 刻みなので、範囲外は 100ns 超過で表す。
    let overflow = UNIX_EPOCH + Duration::from_nanos(i64::MAX as u64 + 100);

    // When: 日の開始を算出する
    let start = accounting::day_start_ns(second_day).unwrap();
    let error = accounting::day_start_ns(overflow).unwrap_err();

    // Then: UTC 深夜へ切り捨て、範囲外は拒否する
    assert_eq!(start, NANOS_PER_DAY);
    assert_eq!(error, StorageError::OutOfRange("wall_clock nanoseconds"));
}

#[test]
fn repo_append_event_rejects_raw_usage_without_increasing_row_count() {
    // Given: 移行済みDBとraw usage event
    let connection = fixture();
    let before: i64 = connection
        .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
        .expect("events row count must be readable");
    let usage = Event {
        meta: EventMeta {
            schema_version: event_bus::SCHEMA_VERSION,
            monotonic: Duration::from_nanos(1),
            wall_clock: UNIX_EPOCH + Duration::from_nanos(1),
        },
        kind: UsageEvent::Usage {
            provider: "provider".into(),
            model: "model".into(),
            input_tokens: 10,
            output_tokens: 20,
            cache_read_tokens: 30,
            cache_write_tokens: 40,
        }
        .into(),
    };
    let mut accounting = EventAccounting::default();

    // When: repo関数を直接呼び出す
    let error = append_event(
        &connection,
        None,
        &usage,
        &HardLimits::default(),
        &mut accounting,
    )
    .expect_err("repo must reject raw usage event");

    // Then: actionable errorを返しINSERTは一件も行われない
    assert_eq!(error, StorageError::RawUsageEventNotPersisted);
    let message = error.to_string();
    assert!(message.contains("raw usage events are not persisted"));
    assert!(message.contains("UsageSink"));
    let after: i64 = connection
        .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
        .expect("events row count must be readable");
    assert_eq!(after, before);
}

#[test]
fn kind_name_maps_agent_message_events() {
    // Given: 移行済み DB と AgentMessage イベント
    let connection = fixture();
    let delivered = Event {
        meta: EventMeta {
            schema_version: event_bus::SCHEMA_VERSION,
            monotonic: Duration::from_nanos(1),
            wall_clock: UNIX_EPOCH + Duration::from_nanos(1),
        },
        kind: AgentMessageEvent::Delivered {
            message: AgentMessage {
                message_id: "msg-1".into(),
                sender_run_id: "run-1".into(),
                recipient_run_id: "run-2".into(),
                kind: AgentMessageKind::Send,
                content: "ping".into(),
                reply_to: None,
            },
            disposition: DeliveryDisposition::Wake,
        }
        .into(),
    };
    let mut accounting = EventAccounting::default();

    // When: イベントを追記して kind 列と復元結果を読む
    append_event(
        &connection,
        Some("s1"),
        &delivered,
        &HardLimits::default(),
        &mut accounting,
    )
    .unwrap();
    let kind: String = connection
        .query_row("SELECT kind FROM events ORDER BY id ASC", [], |row| {
            row.get(0)
        })
        .unwrap();
    let stored = list_by_session(&connection, "s1").unwrap();

    // Then: kind 列は "AgentMessage" で、復元されたイベントも同一種別である
    assert_eq!(kind, "AgentMessage");
    assert_eq!(stored[0].event, delivered);
}

#[test]
fn kind_name_for_orchestrator_is_pascal_case() {
    // Given: a migrated database and an orchestrator event
    let connection = fixture();
    let event = Event::new(OrchestratorEvent::TaskCheckpoint {
        task_id: "task-1".into(),
        run_id: "run-1".into(),
        tool_call_count: 1,
        cumulative_input_tokens: 2,
        cumulative_output_tokens: 3,
        elapsed_ms: 4,
    });
    let mut accounting = EventAccounting::default();

    // When: the event is appended through the repository
    append_event(
        &connection,
        Some("session-1"),
        &event,
        &HardLimits::default(),
        &mut accounting,
    )
    .expect("orchestrator event must append");

    // Then: the persisted kind uses the public PascalCase category name
    let kind: String = connection
        .query_row("SELECT kind FROM events", [], |row| row.get(0))
        .expect("event kind must be readable");
    assert_eq!(kind, "Orchestrator");
}

#[test]
fn kind_name_maps_compaction_events() {
    // Given: 移行済み DB と Compaction イベント
    let connection = fixture();
    let compacted = Event {
        meta: EventMeta {
            schema_version: event_bus::SCHEMA_VERSION,
            monotonic: Duration::from_nanos(1),
            wall_clock: UNIX_EPOCH + Duration::from_nanos(1),
        },
        kind: CompactionEvent::Compacted {
            operation_id: "fixture-compaction".into(),
            run_id: "run-1".into(),
            reason: CompactionReason::Manual,
            threshold: 0.8,
            context_window_tokens: 200_000,
            window_source: event_bus::WindowSource::Default,
            estimated_tokens_before: 180_000,
            estimated_tokens_after: 60_000,
            compacted_range_start: 0,
            compacted_range_end: 42,
            checkpoint_id: "checkpoint-1".into(),
            summary: "summary".into(),
        }
        .into(),
    };
    let mut accounting = EventAccounting::default();

    // When: イベントを追記して kind 列と復元結果を読む
    append_event(
        &connection,
        Some("s1"),
        &compacted,
        &HardLimits::default(),
        &mut accounting,
    )
    .unwrap();
    let kind: String = connection
        .query_row("SELECT kind FROM events ORDER BY id ASC", [], |row| {
            row.get(0)
        })
        .unwrap();
    let stored = list_by_session(&connection, "s1").unwrap();

    // Then: kind 列は "compaction" で、復元されたイベントも同一種別である
    assert_eq!(kind, "compaction");
    assert_eq!(stored[0].event, compacted);
}
