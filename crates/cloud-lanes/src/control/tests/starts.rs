//! What an open and a wake send, and what they refuse (S17 to S19, S21, S22 and S31).

use cloud::{Capability, CloudError, EnvironmentName, Op};
use config::CloudAtCap;
use storage::cloud_ledger::{EndCause, ProviderTag};

use super::support::*;
use crate::cap::{ObligationId, OpId, OpRef, StartKind, StartState, ThreadKey};
use crate::control::actor::{
    CloudControl, ControlRefusal, HaltCause, NameSource as _, RandomNames, WakeStep,
};
use crate::control::ownership::{EndedBy, Ownership};
use crate::control::{NoOpCause, OpResult};
use crate::ledger::{HumanSurface, HumanWaiver};

fn human() -> HumanWaiver {
    HumanWaiver::new(HumanSurface::Cli, "client".into()).unwrap()
}

async fn restarted(fixture: &Fixture, control: CloudControl) -> CloudControl {
    control.stop().await;
    assert!(control.ended_cleanly());
    fixture.open().await
}

fn sent_starts(fixture: &Fixture) -> usize {
    fixture.provider.count(Op::Create) + fixture.provider.count(Op::Wake)
}

// S17
// Given: an actor whose first list fails, and one halted by its restore
// When: they are asked to open and to wake
// Then: they are not ready or halted, and nothing is sent
#[tokio::test(flavor = "multi_thread")]
async fn open_and_wake_wait_for_the_gate_and_halt() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    fixture.bind(2, ProviderTag::Local);
    fixture.provider.fail(Op::List);
    let control = fixture.spawn(8);
    control.reconcile().await.unwrap();

    assert_eq!(control.open(thread(2)).await, Err(ControlRefusal::NotReady));
    assert_eq!(control.wake(thread(1)).await, Err(ControlRefusal::NotReady));
    assert_eq!(sent_starts(&fixture), 0);
    control.stop().await;

    let halted = ControlRefusal::Halted(HaltCause::LedgerCorrupt);
    fixture.plant(
        "cloud_start_ops",
        "INSERT INTO cloud_start_ops VALUES (0,'thread-1',1,'create','local','env-1','p',1,1)",
    );
    let next = fixture.spawn(8);
    assert_eq!(next.open(thread(2)).await, Err(halted));
    assert_eq!(next.wake(thread(1)).await, Err(halted));
    assert_eq!(sent_starts(&fixture), 0);
    assert_eq!(fixture.names.taken(), 0);
}

// S18
// Given: a create held before it reaches the provider
// When: a list without the environment arrives before the create
// Then: no end is recorded and the lane owns the environment once the create is answered
#[tokio::test(flavor = "multi_thread")]
async fn a_list_does_not_end_an_environment_being_created() {
    let fixture = Fixture::new();
    fixture.bind(1, ProviderTag::Local);
    fixture.names.push(name(1));
    let control = fixture.open().await;
    let held = fixture.provider.hold(Op::Create, At::BeforeInner);
    let open = opening(&control, 1);
    held.entered.await.unwrap();

    control.reconcile().await.unwrap();
    assert_eq!(fixture.rows("cloud_env_ends"), 0);
    held.release.send(()).unwrap();

    assert_eq!(
        open.await.unwrap(),
        opened(Some(AWAKE), WakeStep::NotNeeded)
    );
    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(state(&snapshot, 1), Ownership::Owned);
    assert!(counted(&snapshot, 1));
    assert!(idle(&snapshot));
}

// S19 (i), M1
// Given: an environment that already has the name the open picks
// When: the lane is opened, then woken and put to sleep
// Then: the create did nothing and the lane owns nothing
#[tokio::test(flavor = "multi_thread")]
async fn a_create_that_did_nothing_makes_no_owner() {
    let fixture = Fixture::new();
    fixture.bind(1, ProviderTag::Local);
    fixture.create_environment(1).await;
    fixture.names.push(name(1));
    let control = fixture.open().await;

    let refused = OpResult::NoOp(NoOpCause::NoEffect);
    assert_eq!(
        control.open(thread(1)).await,
        opened(Some(refused), WakeStep::Skipped)
    );
    assert_eq!(
        control.wake(thread(1)).await,
        Err(ControlRefusal::NotOpened)
    );
    assert_eq!(
        control.sleep(thread(1)).await,
        Err(ControlRefusal::NotOpened)
    );
    control.reconcile().await.unwrap();

    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(state(&snapshot, 1), Ownership::Unestablished);
    assert!(
        counted(&snapshot, 1),
        "it is listed under a name of the ledger"
    );
    assert!(idle(&snapshot));
    assert_eq!(fixture.provider.count(Op::Wake), 0);
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
    assert_eq!(fixture.rows("cloud_env_ends"), 0);
}

// S19 (ii), M1
// Given: an open whose create could not be recorded, and an environment of its name made
// outside before the next start
// When: the lane is woken and then opened
// Then: the incarnation and the listing own nothing; only the open sends a create
#[tokio::test(flavor = "multi_thread")]
async fn an_incarnation_without_a_create_makes_no_owner() {
    let fixture = Fixture::new();
    fixture.bind(1, ProviderTag::Local);
    fixture.names.push(name(1));
    let control = fixture.open().await;
    let failing = fixture.fail_inserts("cloud_start_ops");

    assert_eq!(control.open(thread(1)).await, Err(ControlRefusal::Storage));
    assert!(idle(&control.snapshot().await.unwrap()));
    assert_eq!(fixture.rows("cloud_incarnations"), 1);
    assert_eq!(fixture.rows("cloud_start_ops"), 0);
    drop(failing);
    control.stop().await;
    fixture.create_environment(1).await;
    let next = fixture.open().await;

    assert_eq!(next.wake(thread(1)).await, Err(ControlRefusal::NotOpened));
    assert_eq!(sent_starts(&fixture), 0);
    assert_eq!(
        next.open(thread(1)).await,
        opened(Some(OpResult::NoOp(NoOpCause::NoEffect)), WakeStep::Skipped)
    );
    assert_eq!(fixture.provider.count(Op::Create), 1);
    assert_eq!(fixture.provider.count(Op::Wake), 0);
    assert_eq!(fixture.names.taken(), 1);
}

// S19 (iii), M1, R8
// Given: a create that took effect and whose answer was lost
// When: the lane is opened, woken and put to sleep after a restart, before and after the
// create is waived
// Then: the ownership stays unproven, nothing is sent and only the waiver stops the count
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_create_is_never_owned() {
    let fixture = Fixture::new();
    fixture.bind(1, ProviderTag::Local);
    fixture.names.push(name(1));
    let control = fixture.open().await;
    fixture.provider.inject(
        Op::Create,
        When::After,
        CloudError::OutcomeUnknown { op: Op::Create },
    );
    assert_eq!(
        control.open(thread(1)).await,
        opened(Some(OpResult::Unknown), WakeStep::Skipped)
    );
    let next = restarted(&fixture, control).await;
    let unproven = ControlRefusal::OwnershipUnproven;

    for waived in [false, true] {
        assert_eq!(next.open(thread(1)).await, Err(unproven));
        assert_eq!(next.wake(thread(1)).await, Err(unproven));
        assert_eq!(next.sleep(thread(1)).await, Err(unproven));
        let snapshot = next.snapshot().await.unwrap();
        let held = fixture.start_state(&snapshot, 1, StartKind::Create);
        if waived {
            assert!(matches!(held, Some(StartState::Waived(_))));
        } else {
            assert_eq!(held, Some(StartState::Unknown));
            let id = ObligationId::Start(OpRef {
                thread: ThreadKey(thread(1)),
                incarnation: 1,
                op: OpId(fixture.start_op(1, "create")),
                kind: StartKind::Create,
            });
            next.waive(human(), id).await.unwrap();
        }
    }
    assert_eq!(sent_starts(&fixture), 1);
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
}

// S21, R8, Q1
// Given: lanes that own a sleeping environment
// When: each is woken and the provider answers in its own way
// Then: the answer, the recorded outcome, the count and the ownership match what it proves
#[tokio::test(flavor = "multi_thread")]
async fn single_operations_map_as_specified() {
    let op = Op::Wake;
    let cases = [
        (None, AWAKE, "effect"),
        (
            Some(CloudError::Unsupported {
                capability: Capability::Fork,
            }),
            OpResult::NoOp(NoOpCause::Unsent),
            "noop",
        ),
        (
            Some(CloudError::RateLimited {
                op,
                retry_after: None,
            }),
            OpResult::NoOp(NoOpCause::NoEffect),
            "noop",
        ),
        (
            Some(CloudError::NotFound { op }),
            OpResult::NoOp(NoOpCause::Absent),
            "noop",
        ),
        (
            Some(CloudError::OutcomeUnknown { op }),
            OpResult::Unknown,
            "unknown",
        ),
        (
            Some(CloudError::NotConfirmed { op }),
            OpResult::Unknown,
            "unknown",
        ),
    ];
    let fixture = Fixture::new();
    let lanes: Vec<u32> = (1..).take(cases.len()).collect();
    for lane in &lanes {
        fixture.own_asleep(*lane).await;
    }
    let control = fixture.open().await;

    for (lane, (error, expected, recorded)) in lanes.into_iter().zip(cases) {
        let absent = matches!(error, Some(CloudError::NotFound { .. }));
        if let Some(error) = error {
            fixture.provider.inject(op, When::Before, error);
        }
        assert_eq!(
            control.wake(thread(lane)).await,
            Ok(expected),
            "lane {lane}"
        );
        assert_eq!(fixture.outcomes(lane, "wake"), [recorded], "lane {lane}");
        let snapshot = control.snapshot().await.unwrap();
        let held = fixture.start_state(&snapshot, lane, StartKind::Wake);
        let unknown = expected == OpResult::Unknown;
        assert_eq!(held, unknown.then_some(StartState::Unknown), "lane {lane}");
        assert_eq!(counted(&snapshot, lane), expected == AWAKE, "lane {lane}");
        let ended = Ownership::Ended(EndedBy::EndRecorded(EndCause::NotFound));
        let owned = if absent { ended } else { Ownership::Owned };
        assert_eq!(state(&snapshot, lane), owned, "lane {lane}");
        assert!(idle(&snapshot), "lane {lane}");
    }
    assert_eq!(fixture.rows("cloud_env_ends WHERE cause='not_found'"), 1);
    assert_eq!(fixture.retired.calls(), [(name(4), 1)]);
    assert_eq!(fixture.provider.count(op), 6);
}

// S22, R8
// Given: a name source that gives a name the ledger already has
// When: another lane is opened
// Then: it fails as taken, holds no slot, picks no second name and sends nothing
#[tokio::test(flavor = "multi_thread")]
async fn a_taken_name_ends_the_open() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    fixture.bind(2, ProviderTag::Local);
    fixture.names.push(name(1));
    let control = fixture.open().await;

    assert_eq!(
        control.open(thread(2)).await,
        Err(ControlRefusal::NameTaken)
    );
    assert!(idle(&control.snapshot().await.unwrap()));
    assert_eq!(fixture.names.taken(), 1);
    assert_eq!(sent_starts(&fixture), 0);
    assert_eq!(fixture.rows("cloud_incarnations"), 1);
}

// S31, M5
// Given: a lane bound to a provider the actor does not control
// When: it is opened and woken, also after it was closed
// Then: nothing is recorded, sent or closed for it
#[tokio::test(flavor = "multi_thread")]
async fn another_providers_lane_is_not_opened() {
    let fixture = Fixture::new();
    fixture.bind(1, ProviderTag::Fly);
    let control = fixture.open().await;
    // One list or two, by whether the first one had ended when the reconcile arrived.
    let listed = fixture.provider.calls();
    let other = ControlRefusal::OtherProvider;

    assert_eq!(control.open(thread(1)).await, Err(other));
    fixture.close_lane(1);
    assert_eq!(control.open(thread(1)).await, Err(other));
    assert_eq!(control.wake(thread(1)).await, Err(other));

    assert_eq!(fixture.rows("cloud_incarnations"), 0);
    assert_eq!(fixture.provider.calls(), listed);
    assert_eq!(fixture.retired.calls(), []);
    assert_eq!(fixture.names.taken(), 0);
}

// Given: a lane whose incarnation was recorded after the restore of the actor, and a later
// restore of the same database
// When: the lane is opened, then another one
// Then: the ledger refuses both new records and nothing is sent; the second refusal halts
#[tokio::test(flavor = "multi_thread")]
async fn a_record_the_ledger_refuses_sends_nothing() {
    let fixture = Fixture::new();
    fixture.bind(1, ProviderTag::Local);
    fixture.bind(2, ProviderTag::Local);
    let control = fixture.open().await;
    fixture.plant(
        "cloud_incarnations",
        "INSERT INTO cloud_incarnations VALUES ('thread-1',1,'local','env-1',1,1)",
    );

    assert_eq!(
        control.open(thread(1)).await,
        Err(ControlRefusal::Quarantined)
    );
    assert!(idle(&control.snapshot().await.unwrap()));
    fixture.store.begin_cloud_restore(9).unwrap().unwrap();
    let halted = ControlRefusal::Halted(HaltCause::StaleEpoch);
    assert_eq!(control.open(thread(2)).await, Err(halted));

    assert!(idle(&control.snapshot().await.unwrap()));
    assert_eq!(fixture.rows("cloud_incarnations"), 1);
    assert_eq!(fixture.rows("cloud_start_ops"), 0);
    assert_eq!(sent_starts(&fixture), 0);
}

// Given: ceilings that refuse, unusable settings and a lane that waits
// When: a lane asks to be woken
// Then: it learns which of them stopped it, and nothing is sent
#[tokio::test(flavor = "multi_thread")]
async fn a_request_the_cap_refuses_says_why() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    let control = fixture.open().await;
    fixture.limits.set_user(0);
    fixture.limits.set_at_cap(CloudAtCap::Refuse);
    assert_eq!(control.wake(thread(1)).await, Err(ControlRefusal::AtCap));
    fixture.limits.set_unavailable(true);
    assert_eq!(
        control.wake(thread(1)).await,
        Err(ControlRefusal::SettingsUnavailable)
    );
    fixture.limits.set_unavailable(false);
    fixture.limits.set_at_cap(CloudAtCap::Queue);
    let mut queued = std::pin::pin!(control.wake(thread(1)));
    sent(queued.as_mut()).await;

    assert_eq!(
        control.wake(thread(1)).await,
        Err(ControlRefusal::Duplicate)
    );
    assert_eq!(control.snapshot().await.unwrap().cap.tickets.len(), 1);
    control.stop().await;
    assert_eq!(queued.await, Err(ControlRefusal::Stopped));
    assert_eq!(sent_starts(&fixture), 0);
    assert_eq!(fixture.rows("cloud_start_ops WHERE kind='wake'"), 0);
    assert!(control.ended_cleanly());
}

// Given: a waiting wake whose caller gave up, either before the next request or while the
// call that frees the slot is in flight
// When: a slot frees up
// Then: nothing is sent for it and nothing stays reserved
#[tokio::test(flavor = "multi_thread")]
async fn a_request_nobody_waits_for_takes_no_slot() {
    for in_flight in [false, true] {
        let fixture = Fixture::new();
        fixture.own_asleep(1).await;
        fixture.own(2).await;
        let control = fixture.open().await;
        fixture.limits.set_user(1);
        let mut queued = Box::pin(control.wake(thread(1)));
        sent(queued.as_mut()).await;
        assert_eq!(control.snapshot().await.unwrap().cap.tickets.len(), 1);

        if in_flight {
            let held = fixture.provider.hold(Op::Sleep, At::BeforeInner);
            let mut sleeping = std::pin::pin!(control.sleep(thread(2)));
            sent(sleeping.as_mut()).await;
            held.entered.await.unwrap();
            drop(queued);
            held.release.send(()).unwrap();
            assert_eq!(sleeping.await, Ok(ASLEEP));
        } else {
            drop(queued);
            assert_eq!(control.sleep(thread(2)).await, Ok(ASLEEP));
        }

        assert!(idle(&control.snapshot().await.unwrap()));
        assert_eq!(sent_starts(&fixture), 0);
        assert_eq!(fixture.rows("cloud_start_ops WHERE kind='wake'"), 0);
    }
}

// R2
// Given: a ceiling of one, a waiting wake whose caller gave up, and the lane that holds the
// slot, which needs no further one
// When: that lane is opened next, or is already queued behind the wake and a reconcile runs
// Then: with no slot freed the open is done and the lane can be put to sleep
#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_request_holds_up_nothing_behind_it() {
    for queued_behind in [false, true] {
        let fixture = Fixture::new();
        fixture.own(1).await;
        fixture.own_asleep(2).await;
        let control = fixture.open().await;
        fixture.limits.set_user(1);
        let mut abandoned = Box::pin(control.wake(thread(2)));
        sent(abandoned.as_mut()).await;

        let answer = if queued_behind {
            let mut behind = std::pin::pin!(control.open(thread(1)));
            sent(behind.as_mut()).await;
            assert_eq!(control.snapshot().await.unwrap().cap.tickets.len(), 2);
            drop(abandoned);
            control.reconcile().await.unwrap();
            behind.await
        } else {
            drop(abandoned);
            control.open(thread(1)).await
        };

        assert_eq!(answer, opened(None, WakeStep::Sent(AWAKE)));
        assert_eq!(control.sleep(thread(1)).await, Ok(ASLEEP));
        assert!(idle(&control.snapshot().await.unwrap()));
        assert_eq!(fixture.provider.count(Op::Wake), 1);
        assert_eq!(fixture.rows("cloud_start_ops WHERE kind='wake'"), 1);
    }
}

// D-13
// Given: a prefix for the names of an install
// When: names are drawn from it
// Then: each is an environment name with that prefix and no two are alike
#[test]
fn random_names_keep_their_prefix() {
    let mut names = RandomNames::new("ev-install-").unwrap();
    let (first, second) = (names.next(), names.next());

    for drawn in [&first, &second] {
        assert!(drawn.as_str().starts_with("ev-install-"));
        assert_eq!(drawn.as_str().len(), "ev-install-".len() + 16);
    }
    assert_ne!(first, second);
    assert!(names.is_ours(&first));
    let other = EnvironmentName::new("ev-other-env").unwrap();
    assert!(!names.is_ours(&other));
    assert!(RandomNames::new("Ev-").is_err());
    assert!(RandomNames::new("").is_err());
    assert!(RandomNames::new("a".repeat(48)).is_err());
    assert!(RandomNames::new("a".repeat(47)).is_ok());
}
