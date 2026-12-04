use super::*;
use workbench_protocol::namespaces::diagnostics::{ByteUsage, DiagnosticsEvent, SystemStats};

fn stats_scope(after: Option<EventCursor>) -> Subscribe {
    Subscribe {
        scope: SubscriptionScope::AllWithSystemStats,
        after,
    }
}

fn reading(cpu: u16) -> SystemStats {
    SystemStats {
        cpu_basis_points: Some(cpu),
        memory: Some(ByteUsage {
            used_bytes: 1,
            total_bytes: 2,
        }),
        disk: None,
    }
}

fn stats_event(cpu: u16) -> UiEvent {
    UiEvent::Diagnostics(DiagnosticsEvent::SystemStatsChanged {
        stats: reading(cpu),
    })
}

fn sources(p: &Arc<Projection>) -> (ProjectionSource, ProjectionSource) {
    (
        p.source("diagnostics").unwrap(),
        p.source("lifecycle").unwrap(),
    )
}

/// What the subscription holds right now, without waiting for more.
fn pending(sub: &mut Subscription) -> Vec<UiEvent> {
    let mut events = Vec::new();
    while let Some(Some(envelope)) = sub.recv().now_or_never() {
        events.push(envelope.event);
    }
    events
}

use futures_util::FutureExt as _;

#[tokio::test]
async fn only_the_stats_scope_is_wanted_and_receives_the_reading_live() {
    let (p, _) = make(&tokio::runtime::Handle::current(), 64, Default::default());
    let (diagnostics, lifecycle) = sources(&p);
    let mut plain = p.subscribe_with_snapshot(&all(None)).unwrap();
    let mut management = p
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::Management,
            after: None,
        })
        .unwrap();
    assert!(
        !diagnostics.system_stats_wanted(),
        "`all` and management are no demand"
    );
    assert!(!diagnostics.publish_system_stats(reading(1)));
    assert!(
        pending(&mut plain).is_empty(),
        "an undelivered reading is not an event"
    );

    let mut watching = p.subscribe_with_snapshot(&stats_scope(None)).unwrap();
    assert!(diagnostics.system_stats_wanted());
    assert!(diagnostics.publish_system_stats(reading(3750)));
    lifecycle.publish(event(1)).unwrap();

    assert_eq!(
        pending(&mut watching),
        [stats_event(3750), event(1)],
        "the new scope sees the reading and everything `all` sees"
    );
    assert_eq!(
        pending(&mut plain),
        [event(1)],
        "`all` never sees the reading"
    );
    assert_eq!(
        pending(&mut management),
        [event(1)],
        "management never sees the reading"
    );
}

#[tokio::test]
async fn a_reading_nobody_can_receive_neither_takes_a_cursor_nor_enters_the_replay() {
    let (p, _) = make(&tokio::runtime::Handle::current(), 64, Default::default());
    let (diagnostics, _) = sources(&p);
    let plain = p.subscribe_with_snapshot(&all(None)).unwrap();
    let cursor = plain.started.high_water;
    assert!(!diagnostics.publish_system_stats(reading(1)));
    let after = p.subscribe_with_snapshot(&all(None)).unwrap();
    assert_eq!(after.started.high_water, cursor);
}

#[tokio::test]
async fn replay_gives_the_reading_to_the_stats_scope_only() {
    let (p, _) = make(&tokio::runtime::Handle::current(), 64, Default::default());
    let (diagnostics, lifecycle) = sources(&p);
    let mut watching = p.subscribe_with_snapshot(&stats_scope(None)).unwrap();
    let start = watching.started.high_water;
    assert!(diagnostics.publish_system_stats(reading(10)));
    lifecycle.publish(event(1)).unwrap();
    assert_eq!(pending(&mut watching).len(), 2);

    let mut resumed = p
        .subscribe_with_snapshot(&stats_scope(Some(start)))
        .unwrap();
    assert!(
        resumed.started.snapshot_id.is_none(),
        "replayed, not a snapshot"
    );
    assert_eq!(pending(&mut resumed), [stats_event(10), event(1)]);

    let mut plain = p.subscribe_with_snapshot(&all(Some(start))).unwrap();
    assert!(plain.started.snapshot_id.is_none());
    assert_eq!(
        pending(&mut plain),
        [event(1)],
        "replay uses the live rule: `all` skips the reading"
    );
}

#[tokio::test]
async fn the_stats_scope_keeps_the_snapshot_of_all() {
    let (p, _) = make(&tokio::runtime::Handle::current(), 64, Default::default());
    let plain = p.subscribe_with_snapshot(&all(None)).unwrap();
    let watching = p.subscribe_with_snapshot(&stats_scope(None)).unwrap();
    let page = |sub: &Subscription| sub.started.initial_page.clone().unwrap().items;
    assert_eq!(page(&plain), page(&watching));
}

#[tokio::test]
async fn demand_ends_with_the_subscription_however_it_ends() {
    let handle = tokio::runtime::Handle::current();
    let (p, _) = make(&handle, 64, Default::default());
    let (diagnostics, _) = sources(&p);

    let dropped = p.subscribe_with_snapshot(&stats_scope(None)).unwrap();
    assert!(diagnostics.system_stats_wanted());
    drop(dropped);
    assert!(!diagnostics.system_stats_wanted(), "a dropped queue");

    let explicit = p.subscribe_with_snapshot(&stats_scope(None)).unwrap();
    assert!(diagnostics.system_stats_wanted());
    p.unsubscribe(&explicit.started.subscription_id);
    assert!(
        !diagnostics.system_stats_wanted(),
        "an explicit unsubscribe"
    );
    drop(explicit);

    let epoch = p.subscribe_with_snapshot(&stats_scope(None)).unwrap();
    assert!(diagnostics.system_stats_wanted());
    p.invalidate();
    assert!(
        !diagnostics.system_stats_wanted(),
        "an epoch change ends it"
    );
    drop(epoch);

    let one_event = SubscriptionLimits {
        queue_events: 1,
        ..Default::default()
    };
    let (p, _) = make(&handle, 64, one_event);
    let (diagnostics, _) = sources(&p);
    let slow = p.subscribe_with_snapshot(&stats_scope(None)).unwrap();
    assert!(diagnostics.publish_system_stats(reading(1)));
    assert!(diagnostics.system_stats_wanted(), "one event still fits");
    assert!(diagnostics.publish_system_stats(reading(2)));
    assert!(
        !diagnostics.system_stats_wanted(),
        "a subscriber that did not keep up has ended, though it is still held"
    );
    assert!(!diagnostics.publish_system_stats(reading(3)));
    drop(slow);
}

#[tokio::test]
async fn shutting_down_the_projection_ends_the_demand() {
    let (p, _) = make(&tokio::runtime::Handle::current(), 64, Default::default());
    let (diagnostics, _) = sources(&p);
    let watching = p.subscribe_with_snapshot(&stats_scope(None)).unwrap();
    assert!(diagnostics.system_stats_wanted());
    drop(p);
    assert!(!diagnostics.system_stats_wanted());
    assert!(diagnostics.system_stats_wake().is_none());
    drop(watching);
}

#[tokio::test]
async fn a_new_stats_subscription_wakes_the_sampler_once_and_a_plain_one_never() {
    let (p, _) = make(&tokio::runtime::Handle::current(), 64, Default::default());
    let (diagnostics, _) = sources(&p);
    let wake = diagnostics.system_stats_wake().unwrap();
    let _plain = p.subscribe_with_snapshot(&all(None)).unwrap();
    assert!(
        wake.notified().now_or_never().is_none(),
        "no wake for `all`"
    );
    let _watching = p.subscribe_with_snapshot(&stats_scope(None)).unwrap();
    assert!(
        wake.notified().now_or_never().is_some(),
        "a wake for the new scope"
    );
}
