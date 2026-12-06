//! Which `CacheReuseObserved` events are an ordinary, uneventful comparison.

use event_bus::{
    CacheComparison, CacheInputOutcome, CacheMissDiagnosis, Event, EventKind, ProviderEvent,
};

/// Whether the event is a cache comparison that says nothing worth a durable row.
///
/// Such an event is a request compared with its predecessor whose input only grew, whose
/// measured reuse held, and for which no boundary, change, expiry or retention drop was
/// recorded. The provider already reports the request's cache-read tokens through the usage
/// ledger and the comparison through the live display, so the row would add only the
/// previous request's ID and a diagnosis that holds no information. The event still reaches
/// every live subscriber; only the durable copy is dropped.
///
/// The decision reads the one event and nothing else, so a late response from an earlier
/// request is judged by its own comparison, whatever has been observed since. Every row that
/// is not provably ordinary is kept: a missing or unusable baseline, an input diagnosis of any
/// other outcome, a changed component, a boundary, a retention drop, an expired window, a
/// comparison that read no cached tokens, a request without a diagnosis (anything but an
/// Agent request), and a diagnosis that names another predecessor than the retention
/// comparison did.
pub(crate) fn is_ordinary_comparison(event: &Event) -> bool {
    let EventKind::Provider(ProviderEvent::CacheReuseObserved {
        cache_read_tokens,
        comparison:
            CacheComparison::Compared {
                previous_request_id,
                ..
            },
        diagnosis: Some(diagnosis),
        ..
    }) = &event.kind
    else {
        return false;
    };
    // A comparison against a warm baseline that read nothing is a total loss of reuse, or a
    // usage the provider could not measure (all counts zero leaves no ratio, so no retention
    // drop is flagged). Neither is ordinary.
    *cache_read_tokens > 0 && stable_without_incident(diagnosis, previous_request_id)
}

fn stable_without_incident(diagnosis: &CacheMissDiagnosis, previous_request_id: &str) -> bool {
    let input = &diagnosis.input;
    input.outcome == CacheInputOutcome::Stable
        && input.previous_request_id.as_deref() == Some(previous_request_id)
        && input.changed.is_empty()
        && input.boundaries.is_empty()
        && input.incomparable.is_empty()
        && input.unexplained.is_empty()
        && !diagnosis.retention_drop
        && !diagnosis.window_expired
}
