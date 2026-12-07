//! Tests of the idle compaction clocks, fence and settings.
use super::*;

fn settings(adjust: impl FnOnce(&mut config::Config)) -> IdleSettings {
    let mut config = config::Config::default();
    config.compaction.idle.enabled = true;
    config.providers.insert(
        "claude".into(),
        config::ProviderProfileConfig {
            provider_type: config::ProviderTypeConfig::AnthropicSubscription,
            ..Default::default()
        },
    );
    adjust(&mut config);
    IdleSettings::from_config(&config)
}

fn origin(profile: &str, model: &str) -> IdleOrigin {
    IdleOrigin {
        profile: profile.into(),
        model_id: model.into(),
        attributes: config::ModelAttributes::default(),
        connection: None,
        resident_sdk: false,
    }
}

// Given: the feature is on and a subscription profile has no explicit delay
// When: the delay of its route is resolved / Then: it is the provider kind's default
#[test]
fn the_route_resolves_to_the_default_of_its_provider_kind() {
    let settings = settings(|_| {});

    assert_eq!(settings.delay_minutes(&origin("claude", "m")), Some(55));
    assert_eq!(settings.delay_minutes(&origin("unknown", "m")), None);
}

// Given: the master switch or the ordinary compaction is off
// When: a delay is resolved / Then: nothing is reserved
#[test]
fn either_switch_off_means_no_delay() {
    assert_eq!(
        settings(|config| config.compaction.idle.enabled = false)
            .delay_minutes(&origin("claude", "m")),
        None
    );
    assert_eq!(
        settings(|config| config.compaction.enabled = false).delay_minutes(&origin("claude", "m")),
        None
    );
}

// Given: a clock at its origin / When: only the suspend-inclusive reading moves
// Then: the monotonic reading, and so the timers, stay where they were
#[test]
fn a_suspend_moves_the_wall_reading_only() {
    let clock = ManualIdleClock::new();
    let wall = clock.wall();

    clock.advance_wall_only(Duration::from_secs(90));

    assert_eq!(clock.monotonic(), Duration::ZERO);
    assert_eq!(
        clock.wall().duration_since(wall).unwrap(),
        Duration::from_secs(90)
    );
}

// Given: a timer waiting on a manual clock / When: the clock reaches it
// Then: the timer resolves; before that it does not
#[tokio::test]
async fn a_manual_timer_resolves_exactly_when_the_clock_reaches_it() {
    let clock = ManualIdleClock::new();
    let mut timer = clock.sleep_until(Duration::from_secs(10));
    clock.wait_for_sleepers(1).await;

    clock.advance(Duration::from_secs(9));
    assert!(futures_util::poll!(&mut timer).is_pending());
    clock.advance(Duration::from_secs(1));
    timer.await;

    assert_eq!(clock.sleepers(), 0);
}

// Given: a fence / When: an input cancels it first / Then: the commit cannot take it
#[tokio::test]
async fn the_fence_belongs_to_whoever_decides_first() {
    let cancelled = IdleFence::new();
    assert!(cancelled.cancel());
    assert!(!cancelled.begin_commit());
    cancelled.cancelled().await;

    let committing = IdleFence::new();
    assert!(committing.begin_commit());
    assert!(
        committing.begin_commit(),
        "taking it again is the same decision"
    );
    assert!(!committing.cancel());
    assert!(!committing.is_cancelled());
}

// Given: an authority nobody announced a change to / When: its state is read
// Then: a thread it does not know is Unknown, never Active
#[test]
fn an_unlisted_thread_is_unknown() {
    let archive = ManualArchive::new();
    archive.set("known", ThreadArchive::Active);

    assert_eq!(archive.state("known"), ThreadArchive::Active);
    assert_eq!(archive.state("other"), ThreadArchive::Unknown);
}
