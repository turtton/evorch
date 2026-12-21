use super::*;
use crate::pricing::UsagePricing;
use event_bus::{LifecycleEvent, ProviderEvent, ProviderFailureKind, RequestPurpose};
use storage::usage::UsageStatus;
use storage::{Database, Storage, StorageConfig};

fn fixture() -> (tempfile::TempDir, Storage, Database) {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("events.db"),
        ..StorageConfig::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let db = Database::open(&config).unwrap();
    (dir, storage, db)
}

/// $1/M uncached input, $10/M output, $0.1/M cache read and $2/M cache write.
fn priced() -> crate::pricing::SharedUsagePricing {
    let mut entry = config::ModelEntryConfig::enabled("model");
    entry.input_price = Some(1.0);
    entry.output_price = Some(10.0);
    entry.cache_read_price = Some(0.1);
    entry.cache_write_price = Some(2.0);
    let profile = config::ProviderProfileConfig {
        models: vec![entry],
        ..config::ProviderProfileConfig::default()
    };
    std::sync::Arc::new(std::sync::RwLock::new(UsagePricing::new(
        [("main".to_owned(), profile)].into(),
        None,
    )))
}

fn completed(request_id: &str, model: &str) -> Event {
    Event::new(ProviderEvent::RequestCompleted {
        generation: None,
        cursor_transport: None,
        usage_reported: true,
        request_id: request_id.into(),
        provider: "openai".into(),
        profile: Some("main".into()),
        protocol: "openai-chat-completions".into(),
        model: model.into(),
        streaming: true,
        duration_ms: 1_200,
        input_tokens: 1_000_000,
        output_tokens: 100_000,
        cache_read_tokens: 500_000,
        cache_write_tokens: 100_000,
        finish_reason: "stop".into(),
        service_tier: None,
        run_id: Some("run-2".into()),
        reasoning_tokens: Some(40_000),
        purpose: Some(RequestPurpose::Compaction),
        access_program: None,
    })
}

#[test]
fn completed_attempt_is_recorded_with_run_context_and_recorded_price() {
    // Given: a subagent run whose request streamed a first token.
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session").with_usage_ledger(priced());
    for event in [
        Event::new(LifecycleEvent::AgentRunStarted {
            run_id: "run-2".into(),
            parent_run_id: Some("run-1".into()),
            agent_name: "explorer".into(),
            role: "explorer".into(),
        }),
        Event::new(ProviderEvent::FirstTokenObserved {
            request_id: "req-1".into(),
            provider: "openai".into(),
            profile: Some("main".into()),
            protocol: "openai-chat-completions".into(),
            model: "model".into(),
            ttft_ms: 320,
            run_id: Some("run-2".into()),
        }),
    ] {
        bridge.handle_event(&event).unwrap();
    }

    // When: the attempt completes.
    bridge.handle_event(&completed("req-1", "model")).unwrap();

    // Then: one ledger row carries the run tree, latency, purpose and cost.
    let rows = db.usage_requests_between(0, i64::MAX).unwrap();
    assert_eq!(rows.len(), 1);
    let record = &rows[0].record;
    assert_eq!(record.request_id, "req-1");
    assert_eq!(record.role.as_deref(), Some("explorer"));
    assert_eq!(record.parent_run_id.as_deref(), Some("run-1"));
    assert_eq!(record.purpose.as_deref(), Some("compaction"));
    assert_eq!(record.ttft_ms, Some(320));
    assert_eq!(record.reasoning_tokens, Some(40_000));
    assert_eq!(record.status, UsageStatus::Ok);
    // 0.4M uncached input + 0.1M output + 0.5M read + 0.1M write.
    let cost = record.cost_usd.unwrap();
    assert!((cost - (0.4 + 1.0 + 0.05 + 0.2)).abs() < 1e-9, "{cost}");
}

#[test]
fn unpriced_and_failed_attempts_are_recorded_without_cost() {
    // Given: a model with no known price and a failing attempt.
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session").with_usage_ledger(priced());

    // When: both attempts reach the bridge.
    bridge.handle_event(&completed("req-1", "unknown")).unwrap();
    bridge
        .handle_event(&Event::new(ProviderEvent::RequestFailed {
            cursor_transport: None,
            detail: None,
            request_id: "req-2".into(),
            provider: "openai".into(),
            profile: Some("main".into()),
            protocol: "openai-chat-completions".into(),
            model: "model".into(),
            streaming: true,
            duration_ms: 50,
            failure: ProviderFailureKind::RateLimited,
            run_id: None,
            purpose: None,
        }))
        .unwrap();

    // Then: neither row invents a price, and the failure keeps its kind.
    let rows = db.usage_requests_between(0, i64::MAX).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].record.cost_usd, None);
    assert_eq!(rows[1].record.status, UsageStatus::Failed);
    assert_eq!(rows[1].record.failure.as_deref(), Some("RateLimited"));
    assert_eq!(rows[1].record.cost_usd, None);
}

#[test]
fn unreported_usage_is_not_booked_as_a_known_zero_cost() {
    // Given: a priced model, one request that reported zero tokens and one whose
    // provider reported no usage at all (placeholder zeros).
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session").with_usage_ledger(priced());
    let zero = |request_id: &str, usage_reported| {
        Event::new(ProviderEvent::RequestCompleted {
            generation: None,
            cursor_transport: None,
            usage_reported,
            request_id: request_id.into(),
            provider: "openai".into(),
            profile: Some("main".into()),
            protocol: "openai-chat-completions".into(),
            model: "model".into(),
            streaming: true,
            duration_ms: 10,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            finish_reason: "stop".into(),
            service_tier: None,
            run_id: None,
            reasoning_tokens: None,
            purpose: None,
            access_program: None,
        })
    };

    // When: both complete.
    bridge.handle_event(&zero("reported", true)).unwrap();
    bridge.handle_event(&zero("unreported", false)).unwrap();

    // Then: the reported zero is a known $0, the unreported one has no cost at all.
    let rows = db.usage_requests_between(0, i64::MAX).unwrap();
    let cost = |id: &str| {
        rows.iter()
            .find(|row| row.record.request_id == id)
            .unwrap()
            .record
            .cost_usd
    };
    assert_eq!(cost("reported"), Some(0.0));
    assert_eq!(cost("unreported"), None);
    let flag = |id: &str| {
        rows.iter()
            .find(|row| row.record.request_id == id)
            .unwrap()
            .record
            .usage_reported
    };
    assert!(flag("reported"));
    assert!(!flag("unreported"), "the ledger must remember the gap");
}

#[test]
fn disabled_metrics_record_no_ledger_rows() {
    // Given: metrics collection turned off.
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session")
        .with_metrics_enabled(false)
        .with_usage_ledger(priced());

    // When: an attempt completes.
    bridge.handle_event(&completed("req-1", "model")).unwrap();

    // Then: the provider event persists, but no ledger row is written.
    assert_eq!(db.events_all_ordered().unwrap().len(), 1);
    assert!(db.usage_requests_between(0, i64::MAX).unwrap().is_empty());
}

#[test]
fn fast_and_large_requests_are_recorded_at_their_configured_rates() {
    // Given: manual prices of $1/M input with a $2/M tier above 500K, and $4/M fast input.
    let (_dir, storage, db) = fixture();
    let mut entry = config::ModelEntryConfig::enabled("model");
    entry.input_price = Some(1.0);
    entry.price_tiers = Some(vec![config::types::provider::PriceTier {
        above_input_tokens: 500_000,
        input: Some(2.0),
        output: None,
        cache_read: None,
        cache_write: None,
    }]);
    entry.fast_price = Some(config::types::provider::ModelPricing {
        input: Some(4.0),
        ..Default::default()
    });
    let profile = config::ProviderProfileConfig {
        models: vec![entry],
        ..config::ProviderProfileConfig::default()
    };
    let pricing = std::sync::Arc::new(std::sync::RwLock::new(UsagePricing::new(
        [("main".to_owned(), profile)].into(),
        None,
    )));
    let mut bridge = StorageBridge::new(storage.handle(), "session").with_usage_ledger(pricing);
    let request = |request_id: &str, input_tokens: u64, service_tier| {
        Event::new(ProviderEvent::RequestCompleted {
            generation: None,
            cursor_transport: None,
            usage_reported: true,
            request_id: request_id.into(),
            provider: "openai".into(),
            profile: Some("main".into()),
            protocol: "openai-chat-completions".into(),
            model: "model".into(),
            streaming: true,
            duration_ms: 10,
            input_tokens,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            finish_reason: "stop".into(),
            service_tier,
            run_id: None,
            reasoning_tokens: None,
            purpose: None,
            access_program: None,
        })
    };

    // When: a small, a large and a fast request complete.
    for event in [
        request("small", 100_000, None),
        request("large", 1_000_000, None),
        request("fast", 100_000, Some(event_bus::ServiceTier::Priority)),
    ] {
        bridge.handle_event(&event).unwrap();
    }

    // Then: each cost uses its own rate and the fast request keeps its tier label.
    let rows = db.usage_requests_between(0, i64::MAX).unwrap();
    let recorded: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row.record.request_id.as_str(),
                row.record.cost_usd.map(|cost| (cost * 1e6).round() / 1e6),
                row.record.service_tier.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        recorded,
        [
            ("small", Some(0.1), None),
            ("large", Some(2.0), None),
            ("fast", Some(0.4), Some("priority")),
        ]
    );
}

fn cursor_observation(context_tokens: Option<u64>) -> event_bus::CursorTransportObservation {
    event_bus::CursorTransportObservation {
        first_body_byte_ms: Some(200),
        first_reasoning_ms: Some(250),
        append_count: 2,
        append_rtt_total_ms: 30,
        append_rtt_max_ms: Some(20),
        receive_blocked_on_append_ms: 10,
        http_version: Some(event_bus::CursorHttpVersion::Http11),
        connection_reused: Some(false),
        context_tokens,
        transport_path: event_bus::CursorTransportPath::RunSse,
        run_sse_reason: None,
    }
}

fn cursor_completed(request_id: &str, context_tokens: Option<u64>) -> Event {
    Event::new(ProviderEvent::RequestCompleted {
        generation: None,
        cursor_transport: Some(cursor_observation(context_tokens)),
        usage_reported: true,
        request_id: request_id.into(),
        provider: "cursor".into(),
        profile: None,
        protocol: "cursor-agent".into(),
        model: "model".into(),
        streaming: true,
        duration_ms: 900,
        // The turn's summed input is not the context the conversation occupies.
        input_tokens: 100,
        output_tokens: 20,
        cache_read_tokens: 75,
        cache_write_tokens: 5,
        finish_reason: "stop".into(),
        service_tier: None,
        run_id: None,
        reasoning_tokens: None,
        purpose: None,
        access_program: None,
    })
}

#[test]
fn cursor_context_occupancy_is_recorded_beside_ttft_and_not_replaced_by_input() {
    // Given: a first token, then a completed Cursor attempt that reported occupancy 31 (input 100),
    // and another that reported no checkpoint.
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session").with_usage_ledger(priced());
    bridge
        .handle_event(&Event::new(ProviderEvent::FirstTokenObserved {
            request_id: "req-1".into(),
            provider: "cursor".into(),
            profile: None,
            protocol: "cursor-agent".into(),
            model: "model".into(),
            ttft_ms: 320,
            run_id: None,
        }))
        .unwrap();

    // When: both complete.
    bridge
        .handle_event(&cursor_completed("req-1", Some(31)))
        .unwrap();
    bridge
        .handle_event(&cursor_completed("req-2", None))
        .unwrap();

    // Then: the row keeps ttft and occupancy apart from the billed input; no checkpoint stays NULL.
    let rows = db.usage_requests_between(0, i64::MAX).unwrap();
    let row = |id: &str| {
        &rows
            .iter()
            .find(|row| row.record.request_id == id)
            .unwrap()
            .record
    };
    assert_eq!(row("req-1").ttft_ms, Some(320));
    assert_eq!(row("req-1").context_tokens, Some(31));
    assert_eq!(row("req-1").input_tokens, 100);
    assert_eq!(row("req-2").context_tokens, None);
}

#[test]
fn out_of_range_cursor_occupancy_does_not_discard_reported_usage() {
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session").with_usage_ledger(priced());
    let max = i64::MAX as u64;

    // The boundary still fits SQLite; larger checkpoints must not prevent a
    // request with ordinary billed token counts from being inserted.
    for (id, occupancy, expected) in [
        ("boundary", max, Some(max)),
        ("overflow", max + 1, None),
        ("u64-max", u64::MAX, None),
    ] {
        bridge
            .handle_event(&cursor_completed(id, Some(occupancy)))
            .unwrap();
        let rows = db.usage_requests_between(0, i64::MAX).unwrap();
        let record = &rows
            .iter()
            .find(|row| row.record.request_id == id)
            .expect("an unrepresentable checkpoint must not discard the usage row")
            .record;
        assert_eq!(record.context_tokens, expected);
        assert_eq!(record.input_tokens, 100);
        assert_eq!(record.output_tokens, 20);
        assert_eq!(record.cache_read_tokens, 75);
        assert_eq!(record.cache_write_tokens, 5);
        assert_eq!(record.status, UsageStatus::Ok);
        assert_eq!(record.finish_reason.as_deref(), Some("stop"));
        assert_eq!(record.duration_ms, 900);
        assert!(record.usage_reported);
    }
    assert_eq!(db.usage_requests_between(0, i64::MAX).unwrap().len(), 3);
}

#[test]
fn failed_cursor_attempt_keeps_the_occupancy_it_had_observed() {
    // Given: a Cursor attempt that failed after a checkpoint, and a non-Cursor one.
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session").with_usage_ledger(priced());
    let failed = |request_id: &str, cursor_transport| {
        Event::new(ProviderEvent::RequestFailed {
            cursor_transport,
            detail: None,
            request_id: request_id.into(),
            provider: "cursor".into(),
            profile: None,
            protocol: "cursor-agent".into(),
            model: "model".into(),
            streaming: true,
            duration_ms: 50,
            failure: ProviderFailureKind::Transport,
            run_id: None,
            purpose: None,
        })
    };

    // When: they fail, including one with occupancy too large for SQLite.
    bridge
        .handle_event(&failed("cursor", Some(cursor_observation(Some(31)))))
        .unwrap();
    bridge.handle_event(&failed("other", None)).unwrap();
    bridge
        .handle_event(&failed(
            "overflow",
            Some(cursor_observation(Some(u64::MAX))),
        ))
        .unwrap();

    // Then: only the Cursor row has an occupancy.
    let rows = db.usage_requests_between(0, i64::MAX).unwrap();
    let row = |id: &str| {
        &rows
            .iter()
            .find(|row| row.record.request_id == id)
            .unwrap()
            .record
    };
    assert_eq!(row("cursor").status, UsageStatus::Failed);
    assert_eq!(row("cursor").context_tokens, Some(31));
    assert_eq!(row("other").context_tokens, None);
    assert_eq!(rows.len(), 3);
    assert_eq!(row("overflow").context_tokens, None);
    assert_eq!(row("overflow").status, UsageStatus::Failed);
    assert_eq!(row("overflow").failure.as_deref(), Some("Transport"));
    assert_eq!(row("overflow").duration_ms, 50);
}

fn started(request_id: &str) -> Event {
    Event::new(ProviderEvent::RequestStarted {
        request_id: request_id.into(),
        provider: "openai".into(),
        profile: Some("main".into()),
        protocol: "openai-chat-completions".into(),
        model: "model".into(),
        streaming: true,
        run_id: None,
        reasoning_effort: None,
        purpose: None,
        cache_input: None,
    })
}

fn first_token(request_id: &str) -> Event {
    Event::new(ProviderEvent::FirstTokenObserved {
        request_id: request_id.into(),
        provider: "openai".into(),
        profile: Some("main".into()),
        protocol: "openai-chat-completions".into(),
        model: "model".into(),
        ttft_ms: 320,
        run_id: None,
    })
}

fn failed(request_id: &str) -> Event {
    Event::new(ProviderEvent::RequestFailed {
        cursor_transport: None,
        detail: None,
        request_id: request_id.into(),
        provider: "openai".into(),
        profile: Some("main".into()),
        protocol: "openai-chat-completions".into(),
        model: "model".into(),
        streaming: true,
        duration_ms: 50,
        failure: ProviderFailureKind::RateLimited,
        run_id: None,
        purpose: None,
    })
}

fn stored_subkinds(db: &Database) -> Vec<&'static str> {
    db.events_all_ordered()
        .unwrap()
        .iter()
        .map(|stored| stored.event.kind.subkind_name())
        .collect()
}

#[test]
fn acknowledged_ledger_row_replaces_first_token_and_completed_rows() {
    // Given: a ledger-enabled bridge and one attempt that streams and completes, and another
    // that streams and fails.
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session").with_usage_ledger(priced());
    let monitor = bridge.monitor();

    // When: both attempts' events reach the bridge.
    for event in [
        started("ok"),
        first_token("ok"),
        completed("ok", "model"),
        started("bad"),
        first_token("bad"),
        failed("bad"),
    ] {
        bridge.handle_event(&event).unwrap();
    }

    // Then: only the start rows and the failure survive as events, each attempt has exactly
    // one ledger row, and the first-token latency lives on it.
    assert_eq!(
        stored_subkinds(&db),
        ["RequestStarted", "RequestStarted", "RequestFailed"]
    );
    let rows = db.usage_requests_between(0, i64::MAX).unwrap();
    assert_eq!(rows.len(), 2);
    let row = |id: &str| {
        &rows
            .iter()
            .find(|row| row.record.request_id == id)
            .unwrap()
            .record
    };
    assert_eq!(row("ok").status, UsageStatus::Ok);
    assert_eq!(row("ok").ttft_ms, Some(320));
    assert_eq!(row("bad").status, UsageStatus::Failed);
    assert_eq!(row("bad").ttft_ms, Some(320));
    let snapshot = monitor.snapshot();
    assert_eq!(snapshot.skipped_ledger_covered, 3);
    assert_eq!(snapshot.persisted_events, 3);
}

#[test]
fn completed_rows_with_data_the_ledger_lacks_are_kept() {
    // Given: a Daybreak attempt and a Cursor attempt, whose access program and transport
    // observation exist only on the event, plus an ordinary attempt.
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session").with_usage_ledger(priced());
    let mut daybreak = completed("daybreak", "model");
    if let EventKind::Provider(ProviderEvent::RequestCompleted { access_program, .. }) =
        &mut daybreak.kind
    {
        *access_program = Some("cyber".into());
    }

    // When: all three complete.
    bridge.handle_event(&daybreak).unwrap();
    bridge
        .handle_event(&cursor_completed("cursor", Some(31)))
        .unwrap();
    bridge.handle_event(&completed("plain", "model")).unwrap();

    // Then: the first two keep their event rows; all three are in the ledger.
    let events = db.events_all_ordered().unwrap();
    let ids: Vec<_> = events
        .iter()
        .map(|stored| match &stored.event.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted { request_id, .. }) => {
                request_id.clone()
            }
            other => panic!("unexpected event {other:?}"),
        })
        .collect();
    assert_eq!(ids, ["daybreak", "cursor"]);
    assert_eq!(db.usage_requests_between(0, i64::MAX).unwrap().len(), 3);
}

#[test]
fn failed_ledger_write_keeps_the_completed_row() {
    // Given: a completion whose token count SQLite cannot hold, so the ledger rejects it.
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session").with_usage_ledger(priced());
    let monitor = bridge.monitor();
    let mut event = completed("unstorable", "model");
    if let EventKind::Provider(ProviderEvent::RequestCompleted { input_tokens, .. }) =
        &mut event.kind
    {
        *input_tokens = u64::MAX;
    }

    // When: it reaches the bridge.
    bridge.handle_event(&event).unwrap();

    // Then: the event row is the only record of the attempt.
    assert!(db.usage_requests_between(0, i64::MAX).unwrap().is_empty());
    assert_eq!(stored_subkinds(&db), ["RequestCompleted"]);
    let warnings = monitor.emitted_warnings();
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].contains("failed to record usage ledger row"),
        "{warnings:?}"
    );
}

#[test]
fn without_a_ledger_provider_attempt_rows_are_all_kept() {
    // Given: a bridge with no usage ledger.
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session");

    // When: an attempt streams and completes.
    for event in [started("a"), first_token("a"), completed("a", "model")] {
        bridge.handle_event(&event).unwrap();
    }

    // Then: nothing is dropped.
    assert_eq!(
        stored_subkinds(&db),
        ["RequestStarted", "FirstTokenObserved", "RequestCompleted"]
    );
}

#[test]
fn a_completion_whose_request_id_the_ledger_already_holds_keeps_its_event_row() {
    // Given: a first completion of request ID "dup" that the ledger stored, and a second
    // completion of the same ID by another run with other accounting values. The ledger
    // keeps the first record and ignores the second without an error.
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session").with_usage_ledger(priced());
    let monitor = bridge.monitor();
    bridge.handle_event(&completed("dup", "model")).unwrap();
    let mut second = completed("dup", "model");
    if let EventKind::Provider(ProviderEvent::RequestCompleted {
        run_id,
        input_tokens,
        output_tokens,
        ..
    }) = &mut second.kind
    {
        *run_id = Some("run-other".into());
        *input_tokens = 7;
        *output_tokens = 3;
    }

    // When: the second completion reaches the bridge.
    bridge.handle_event(&second).unwrap();

    // Then: the ledger still shows only the first record, and the second completion, which
    // the ledger could not store, remains as an event row.
    let rows = db.usage_requests_between(0, i64::MAX).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].record.run_id.as_deref(), Some("run-2"));
    assert_eq!(rows[0].record.input_tokens, 1_000_000);
    let events = db.events_all_ordered().unwrap();
    assert_eq!(events.len(), 1);
    match &events[0].event.kind {
        EventKind::Provider(ProviderEvent::RequestCompleted {
            run_id,
            input_tokens,
            ..
        }) => {
            assert_eq!(run_id.as_deref(), Some("run-other"));
            assert_eq!(*input_tokens, 7);
        }
        other => panic!("unexpected event {other:?}"),
    }
    assert_eq!(monitor.snapshot().skipped_ledger_covered, 1);
    let warnings = monitor.emitted_warnings();
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].contains("already holds another record"),
        "{warnings:?}"
    );
}

// Given: a streaming completion carrying a generation observation that differs from its old
//        TTFT, and one without any observation
// When: both reach the ledger
// Then: each row keeps its own observation, the old TTFT correlation is unchanged, and the
//       price is the same as before the observation existed
#[test]
fn the_generation_observation_is_copied_into_the_same_ledger_row_as_the_old_ttft() {
    use event_bus::GenerationObservation;
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session").with_usage_ledger(priced());
    let observed = |request_id: &str, generation| {
        let mut event = completed(request_id, "model");
        if let EventKind::Provider(ProviderEvent::RequestCompleted {
            generation: slot, ..
        }) = &mut event.kind
        {
            *slot = generation;
        }
        event
    };
    for event in [
        Event::new(ProviderEvent::FirstTokenObserved {
            request_id: "req-1".into(),
            provider: "openai".into(),
            profile: Some("main".into()),
            protocol: "openai-chat-completions".into(),
            model: "model".into(),
            ttft_ms: 640,
            run_id: Some("run-2".into()),
        }),
        Event::new(ProviderEvent::FirstTokenObserved {
            request_id: "req-2".into(),
            provider: "openai".into(),
            profile: Some("main".into()),
            protocol: "openai-chat-completions".into(),
            model: "model".into(),
            ttft_ms: 700,
            run_id: Some("run-2".into()),
        }),
    ] {
        bridge.handle_event(&event).unwrap();
    }

    bridge
        .handle_event(&observed(
            "req-1",
            Some(GenerationObservation {
                first_ms: 250,
                usable_span: true,
            }),
        ))
        .unwrap();
    bridge.handle_event(&observed("req-2", None)).unwrap();

    let rows = db.usage_requests_between(0, i64::MAX).unwrap();
    let row = |id: &str| {
        rows.iter()
            .find(|row| row.record.request_id == id)
            .unwrap()
            .record
            .clone()
    };
    let first = row("req-1");
    assert_eq!(first.ttft_ms, Some(640), "the old TTFT is not replaced");
    assert_eq!(
        first.generation,
        Some(GenerationObservation {
            first_ms: 250,
            usable_span: true,
        })
    );
    let second = row("req-2");
    assert_eq!(second.ttft_ms, Some(700));
    assert_eq!(second.generation, None);
    assert_eq!(first.cost_usd, second.cost_usd);
}
