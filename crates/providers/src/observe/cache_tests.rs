use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use event_bus::{CacheBaselineMissing, CacheComparison, EventKind};
use futures_util::FutureExt;
use serde_json::{Value, json};
use tracing::field::{Field, Visit};
use tracing_subscriber::prelude::*;

use super::*;

fn wire() -> Value {
    json!({"model": "test", "messages": [{"role": "user", "content": "prefix"}]})
}

fn scoped_observer(bus: &Arc<EventBus>, run: &str, request: &Value) -> AttemptObserver {
    AttemptObserver::new(
        Some(bus.clone()),
        "test",
        None,
        "test",
        "test",
        false,
        Some(ObservationContext {
            attempts: None,
            turn: None,
            run_id: run.into(),
            purpose: Default::default(),
            cache_observation: None,
            reasoning_pin: None,
        }),
    )
    .with_cache_observation(request)
}

fn usage(cached: u64) -> Usage {
    Usage {
        input_tokens: 110,
        cache_read_tokens: cached,
        ..Usage::default()
    }
}

fn diagnostics(receiver: &mut event_bus::EventReceiver) -> usize {
    let mut count = 0;
    while let Some(event) = receiver.recv().now_or_never() {
        let event = event.expect("test events must not lag");
        count += usize::from(matches!(event.kind, EventKind::Diagnostic(_)));
    }
    count
}

#[test]
fn cache_write_establishes_a_baseline_only_after_completion() {
    let bus = Arc::new(EventBus::new(16));
    let mut receiver = bus.subscribe();
    let mut first = scoped_observer(&bus, "run", &wire());
    first.emit_completed(
        &Usage {
            input_tokens: 110,
            cache_write_tokens: 100,
            ..Usage::default()
        },
        FinishReason::Stop,
    );
    assert_eq!(diagnostics(&mut receiver), 0);
    scoped_observer(&bus, "run", &wire()).emit_completed(&usage(20), FinishReason::Stop);
    assert_eq!(diagnostics(&mut receiver), 1);
}

#[test]
fn concurrent_cold_attempt_stays_cold_when_peer_completes() {
    let bus = Arc::new(EventBus::new(16));
    let mut receiver = bus.subscribe();
    let mut first = scoped_observer(&bus, "run", &wire());
    let mut concurrent = scoped_observer(&bus, "run", &wire());
    first.emit_completed(&usage(100), FinishReason::Stop);
    concurrent.emit_completed(&usage(0), FinishReason::Stop);
    assert_eq!(diagnostics(&mut receiver), 0);
}

#[test]
fn warm_scope_is_isolated_when_bus_changes() {
    let bus = Arc::new(EventBus::new(16));
    scoped_observer(&bus, "run", &wire()).emit_completed(&usage(100), FinishReason::Stop);
    let other = Arc::new(EventBus::new(16));
    let mut receiver = other.subscribe();
    scoped_observer(&other, "run", &wire()).emit_completed(&usage(0), FinishReason::Stop);
    assert_eq!(diagnostics(&mut receiver), 0);
}

#[test]
fn rewritten_history_and_changed_request_settings_reset_the_baseline() {
    for changed in [
        json!({"model":"test", "messages":[{"role":"user","content":"compacted"}]}),
        json!({"model":"test", "messages":[], "tools":[{"name":"new"}]}),
        json!({"model":"test", "messages":[{"role":"user","content":"prefix"}], "reasoning":{"effort":"high"}}),
        json!({"model":"test", "messages":[]}),
    ] {
        let bus = Arc::new(EventBus::new(16));
        let mut receiver = bus.subscribe();
        scoped_observer(&bus, "run", &wire()).emit_completed(&usage(100), FinishReason::Stop);
        scoped_observer(&bus, "run", &changed).emit_completed(&usage(0), FinishReason::Stop);
        assert_eq!(diagnostics(&mut receiver), 0, "{changed}");
    }
}

#[test]
fn a_large_new_suffix_is_not_a_cache_regression() {
    let bus = Arc::new(EventBus::new(16));
    let mut receiver = bus.subscribe();
    scoped_observer(&bus, "run", &wire()).emit_completed(&usage(100), FinishReason::Stop);
    let mut appended = wire();
    appended["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role":"user","content":"new".repeat(10000)}));
    scoped_observer(&bus, "run", &appended).emit_completed(
        &Usage {
            input_tokens: 10000,
            cache_read_tokens: 100,
            ..Usage::default()
        },
        FinishReason::Stop,
    );
    assert_eq!(diagnostics(&mut receiver), 0);
}

#[tokio::test(start_paused = true)]
async fn stale_baseline_does_not_claim_cache_residency() {
    let bus = Arc::new(EventBus::new(16));
    let mut receiver = bus.subscribe();
    scoped_observer(&bus, "run", &wire()).emit_completed(&usage(100), FinishReason::Stop);
    tokio::time::advance(std::time::Duration::from_secs(301)).await;
    scoped_observer(&bus, "run", &wire()).emit_completed(&usage(0), FinishReason::Stop);
    assert_eq!(diagnostics(&mut receiver), 0);
}

#[tokio::test(start_paused = true)]
async fn late_older_completion_does_not_overwrite_the_newer_baseline() {
    let bus = Arc::new(EventBus::new(16));
    let mut receiver = bus.subscribe();
    let mut older = scoped_observer(&bus, "run", &wire());
    tokio::time::advance(std::time::Duration::from_millis(1)).await;
    let mut newer = scoped_observer(&bus, "run", &wire());
    newer.emit_completed(&usage(100), FinishReason::Stop);
    older.emit_completed(&usage(20), FinishReason::Stop);
    scoped_observer(&bus, "run", &wire()).emit_completed(&usage(20), FinishReason::Stop);
    assert_eq!(diagnostics(&mut receiver), 1);
}

#[test]
fn invalid_or_missing_usage_does_not_warm_a_request() {
    for invalid in [
        Usage::default(),
        Usage {
            input_tokens: 1,
            ..usage(100)
        },
        Usage {
            input_tokens: u64::MAX,
            cache_read_tokens: u64::MAX,
            cache_write_tokens: 1,
            ..Usage::default()
        },
    ] {
        let bus = Arc::new(EventBus::new(16));
        let mut receiver = bus.subscribe();
        scoped_observer(&bus, "run", &wire()).emit_completed(&invalid, FinishReason::Stop);
        scoped_observer(&bus, "run", &wire()).emit_completed(&usage(0), FinishReason::Stop);
        assert_eq!(diagnostics(&mut receiver), 0);
    }
}

#[derive(Clone, Default)]
struct Records(Arc<Mutex<Vec<BTreeMap<String, String>>>>);
struct Fields(BTreeMap<String, String>);
impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name().into(), format!("{value:?}"));
    }
}
impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Records {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let mut fields = Fields(BTreeMap::new());
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields.0);
    }
}

#[test]
fn cache_completion_records_actual_ratio_once_without_a_bus() {
    let records = Records::default();
    let subscriber = tracing_subscriber::registry().with(records.clone());
    // Keep both dispatchers alive for tracing-core's concurrent callsite registration.
    let _unscoped = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    tracing::subscriber::with_default(subscriber, || {
        std::thread::spawn(|| {
            AttemptObserver::new(None, "other", None, "test", "test", false, None)
                .emit_completed(&Usage::default(), FinishReason::Stop);
        })
        .join()
        .unwrap();
        let mut observer = AttemptObserver::new(None, "test", None, "test", "test", false, None)
            .with_cache_observation(&wire());
        observer.emit_completed(
            &Usage {
                input_tokens: 11702,
                cache_read_tokens: 1792,
                ..Usage::default()
            },
            FinishReason::Stop,
        );
        observer.emit_completed(&Usage::default(), FinishReason::Stop);
    });
    let entries = records.0.lock().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["input_tokens"], "11702");
    assert_eq!(entries[0]["cache_read_tokens"], "1792");
    assert_eq!(
        entries[0]["cache_hit_ratio"],
        (1792.0 / 11702.0).to_string()
    );
    assert!(!entries[0].contains_key("expected_cacheable_tokens"));
    assert!(!entries[0].contains_key("cache_estimation"));
    assert!(entries[0].contains_key("request_id"));
}

#[tokio::test(start_paused = true)]
async fn a_long_completion_does_not_refresh_cache_residency() {
    let bus = Arc::new(EventBus::new(16));
    let mut receiver = bus.subscribe();
    let mut slow = scoped_observer(&bus, "run", &wire());
    tokio::time::advance(std::time::Duration::from_secs(301)).await;
    slow.emit_completed(&usage(100), FinishReason::Stop);
    scoped_observer(&bus, "run", &wire()).emit_completed(&usage(0), FinishReason::Stop);
    assert_eq!(diagnostics(&mut receiver), 0);
}

/// Provider events in emission order, keeping only reuse observations and completions.
fn reuse_events(receiver: &mut event_bus::EventReceiver) -> Vec<ProviderEvent> {
    let mut events = Vec::new();
    while let Some(event) = receiver.recv().now_or_never() {
        if let EventKind::Provider(
            event @ (ProviderEvent::CacheReuseObserved { .. }
            | ProviderEvent::RequestCompleted { .. }),
        ) = event.expect("test events must not lag").kind
        {
            events.push(event);
        }
    }
    events
}

fn comparisons(receiver: &mut event_bus::EventReceiver) -> Vec<CacheComparison> {
    reuse_events(receiver)
        .into_iter()
        .filter_map(|event| match event {
            ProviderEvent::CacheReuseObserved { comparison, .. } => Some(comparison),
            _ => None,
        })
        .collect()
}

#[test]
fn reuse_is_reported_before_completion_against_the_measured_baseline() {
    let bus = Arc::new(EventBus::new(16));
    let mut receiver = bus.subscribe();
    let mut first = scoped_observer(&bus, "run", &wire());
    let first_id = first.request_id.clone();
    first.emit_completed(&usage(100), FinishReason::Stop);
    let mut second = scoped_observer(&bus, "run", &wire());
    let second_id = second.request_id.clone();
    second.emit_completed(&usage(80), FinishReason::Stop);

    let events = reuse_events(&mut receiver);
    assert!(matches!(
        &events[..],
        [
            ProviderEvent::CacheReuseObserved {
                comparison: CacheComparison::NoBaseline {
                    reason: CacheBaselineMissing::NoPreviousRequest
                },
                ..
            },
            ProviderEvent::RequestCompleted { .. },
            ProviderEvent::CacheReuseObserved { .. },
            ProviderEvent::RequestCompleted { .. },
        ]
    ));
    assert_eq!(
        events[2],
        ProviderEvent::CacheReuseObserved {
            request_id: second_id,
            cache_read_tokens: 80,
            comparison: CacheComparison::Compared {
                previous_request_id: first_id,
                previous_cache_tokens: 100,
            },
            run_id: Some("run".into()),
            purpose: Some(event_bus::RequestPurpose::Agent),
            diagnosis: None,
        }
    );
}

#[test]
fn missing_baseline_reports_why_reuse_was_not_compared() {
    let bus = Arc::new(EventBus::new(16));
    let mut receiver = bus.subscribe();
    scoped_observer(&bus, "run", &wire()).emit_completed(&usage(0), FinishReason::Stop);
    scoped_observer(&bus, "run", &wire()).emit_completed(&usage(100), FinishReason::Stop);
    let compacted = json!({"model":"test", "messages":[{"role":"user","content":"compacted"}]});
    scoped_observer(&bus, "run", &compacted).emit_completed(&usage(0), FinishReason::Stop);
    scoped_observer(&bus, "run", &compacted).emit_completed(
        &Usage {
            input_tokens: 1,
            ..usage(100)
        },
        FinishReason::Stop,
    );
    let reasons: Vec<_> = comparisons(&mut receiver)
        .into_iter()
        .map(|comparison| match comparison {
            CacheComparison::NoBaseline { reason } => Some(reason),
            CacheComparison::Compared { .. } => None,
        })
        .collect();
    assert_eq!(
        reasons,
        [
            Some(CacheBaselineMissing::NoPreviousRequest),
            Some(CacheBaselineMissing::PreviousUncached),
            Some(CacheBaselineMissing::PrefixChanged),
            Some(CacheBaselineMissing::InvalidUsage),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn an_expired_baseline_is_reported_as_expired() {
    let bus = Arc::new(EventBus::new(16));
    let mut receiver = bus.subscribe();
    scoped_observer(&bus, "run", &wire()).emit_completed(&usage(100), FinishReason::Stop);
    tokio::time::advance(std::time::Duration::from_secs(301)).await;
    scoped_observer(&bus, "run", &wire()).emit_completed(&usage(0), FinishReason::Stop);
    assert_eq!(
        comparisons(&mut receiver).last(),
        Some(&CacheComparison::NoBaseline {
            reason: CacheBaselineMissing::Expired
        })
    );
}

// Given: two conversations on one bus, the first one's window running out while it is idle
// When: the second one sends, then the first one sends again
// Then: the first one still reports an expired window, not a first request, while the
// second one's own completed request is its new baseline
#[tokio::test(start_paused = true)]
async fn another_conversation_sending_does_not_erase_an_expired_window() {
    let bus = Arc::new(EventBus::new(16));
    let mut receiver = bus.subscribe();
    scoped_observer(&bus, "first", &wire()).emit_completed(&usage(100), FinishReason::Stop);
    scoped_observer(&bus, "second", &wire()).emit_completed(&usage(100), FinishReason::Stop);
    tokio::time::advance(std::time::Duration::from_secs(301)).await;
    scoped_observer(&bus, "second", &wire()).emit_completed(&usage(0), FinishReason::Stop);
    scoped_observer(&bus, "first", &wire()).emit_completed(&usage(0), FinishReason::Stop);
    let expired = CacheComparison::NoBaseline {
        reason: CacheBaselineMissing::Expired,
    };
    let seen = comparisons(&mut receiver);
    assert_eq!(&seen[seen.len() - 2..], [expired.clone(), expired]);
    scoped_observer(&bus, "second", &wire()).emit_completed(&usage(0), FinishReason::Stop);
    assert!(
        matches!(
            comparisons(&mut receiver).last(),
            Some(CacheComparison::NoBaseline {
                reason: CacheBaselineMissing::PreviousUncached
            })
        ),
        "the second conversation's own request replaced its expired baseline"
    );
}

fn purposed_observer(
    bus: &Arc<EventBus>,
    purpose: event_bus::RequestPurpose,
    request: &Value,
) -> AttemptObserver {
    AttemptObserver::new(
        Some(bus.clone()),
        "test",
        None,
        "test",
        "test",
        false,
        Some(ObservationContext {
            attempts: None,
            turn: None,
            run_id: "run".into(),
            purpose,
            cache_observation: None,
            reasoning_pin: None,
        }),
    )
    .with_cache_observation(request)
}

// Given: a warm main request and a side request of the same run with a different
// wire / When: the side request completes cold and the main one is repeated / Then: the
// side request neither regresses against the main baseline nor replaces it
#[test]
fn a_purpose_keeps_its_own_cache_baseline_within_one_run() {
    use event_bus::RequestPurpose::{Agent, Btw};
    let bus = Arc::new(EventBus::new(16));
    let mut receiver = bus.subscribe();
    purposed_observer(&bus, Agent, &wire()).emit_completed(&usage(100), FinishReason::Stop);
    let side = json!({"model": "test", "tool_choice": "none",
        "messages": [{"role": "user", "content": "prefix"}, {"role": "user", "content": "side"}]});
    purposed_observer(&bus, Btw, &side).emit_completed(&usage(0), FinishReason::Stop);
    assert_eq!(diagnostics(&mut receiver), 0);
    purposed_observer(&bus, Agent, &wire()).emit_completed(&usage(20), FinishReason::Stop);
    assert_eq!(
        diagnostics(&mut receiver),
        1,
        "main still compares with main"
    );
}
