//! The public threads of a source and the subscriptions to them (ADR 0049 §3; DC-8), at the
//! level of the storage they are committed to. Nothing here reaches Discord.

use storage::discord_notice::*;
use storage::{Storage, StorageConfig, StorageError, StorageHandle};

const CHANNEL: &str = "200";
const THREAD: &str = "thread-intake";

struct Db {
    _dir: tempfile::TempDir,
    config: StorageConfig,
}

impl Db {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("discord.db"),
            ..Default::default()
        };
        Self { _dir: dir, config }
    }

    fn open(&self) -> Storage {
        Storage::open(self.config.clone()).unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        rusqlite::Connection::open(&self.config.db_path)
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }
}

fn conflict(reason: &'static str) -> Result<(), StorageError> {
    Err(StorageError::LaneDeliveryConflict(reason))
}

/// A source with a baseline, as the scan of its parent channel leaves it.
fn source(h: &StorageHandle, generation: u64, policy: u64) {
    h.commit_discord_page(DiscordPageCommit {
        channel_id: CHANNEL.into(),
        destination_thread_id: THREAD.into(),
        generation,
        policy,
        notices: Vec::new(),
        progress: DiscordPageProgress::Baseline {
            latest: Some("1000".into()),
            recovered_floor: 0,
        },
        undecided: false,
    })
    .unwrap();
}

fn begin(h: &StorageHandle, generation: u64, policy: u64, floor: i64) -> bool {
    h.begin_discord_thread_discovery(CHANNEL.into(), THREAD.into(), generation, policy, floor)
        .unwrap()
}

fn announced(thread: &str, title: &str) -> DiscordThreadFinding {
    DiscordThreadFinding {
        thread_id: thread.into(),
        notice: Some(DiscordThreadNotice {
            title: title.into(),
            creator_role: Some("Moderator".into()),
            source_ref: "dref2.source".into(),
            thread_ref: format!("dref2.thread{thread}"),
        }),
        creator: None,
        starter: None,
        created_ms: None,
    }
}

fn quiet(thread: &str) -> DiscordThreadFinding {
    DiscordThreadFinding {
        thread_id: thread.into(),
        notice: None,
        creator: None,
        starter: None,
        created_ms: None,
    }
}

fn found(
    h: &StorageHandle,
    generation: u64,
    policy: u64,
    findings: Vec<DiscordThreadFinding>,
) -> Result<DiscordThreadsOutcome, StorageError> {
    h.commit_discord_threads(DiscordThreadsCommit {
        channel_id: CHANNEL.into(),
        destination_thread_id: THREAD.into(),
        generation,
        policy,
        findings,
    })
}

fn current(generation: u64, policy: u64) -> Vec<DiscordSourceEpoch> {
    vec![DiscordSourceEpoch {
        channel_id: CHANNEL.into(),
        generation,
        policy,
    }]
}

fn pending(h: &StorageHandle, generation: u64, policy: u64) -> Vec<DiscordNotice> {
    h.pending_discord_notices(THREAD.into(), current(generation, policy), 100)
        .unwrap()
        .notices
}

fn subscribe(
    h: &StorageHandle,
    generation: u64,
    policy: u64,
    thread: &str,
    subscribed: bool,
    start: Option<&str>,
) -> Result<DiscordSubscription, StorageError> {
    h.set_discord_thread_subscription(DiscordSubscriptionChange {
        channel_id: CHANNEL.into(),
        destination_thread_id: THREAD.into(),
        generation,
        policy,
        thread_id: thread.into(),
        subscribed,
        start: start.map(String::from),
    })
}

fn page(
    generation: u64,
    policy: u64,
    thread: &str,
    subscription: u64,
    messages: &[&str],
    cursor: &str,
) -> DiscordThreadPage {
    DiscordThreadPage {
        channel_id: CHANNEL.into(),
        destination_thread_id: THREAD.into(),
        generation,
        policy,
        thread_id: thread.into(),
        subscription,
        thread_ref: format!("dref2.thread{thread}"),
        notices: messages
            .iter()
            .map(|id| DiscordThreadMessageNotice {
                message_id: (*id).into(),
                author: None,
                standing: DiscordNoticeStanding::General,
                direct_mention: false,
            })
            .collect(),
        cursor: cursor.into(),
        undecided: false,
        creator: None,
        starter: None,
    }
}

// Given: a source whose discovery has not begun
// When: threads are committed or a subscription is asked for
// Then: nothing is accepted before the time that separates new threads from old ones is stored,
//       and it is stored once, by the first call, whatever a later call says
#[test]
fn discovery_stores_its_floor_once_and_nothing_is_accepted_before_it() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    assert_eq!(
        h.begin_discord_thread_discovery(CHANNEL.into(), THREAD.into(), 1, 1, 5)
            .map(|_| ()),
        conflict("source_missing")
    );
    source(&h, 1, 1);
    assert_eq!(
        found(&h, 1, 1, vec![announced("2001", "early")]).map(|_| ()),
        conflict("discovery_not_begun")
    );
    assert!(begin(&h, 1, 1, 7_000));
    assert!(!begin(&h, 1, 1, 9_000), "a later call never moves it");
    let state = h.discord_scan_state(CHANNEL.into()).unwrap().unwrap();
    assert_eq!(state.thread_floor_ms, Some(7_000));
    // A new connection starts it over together with the rest of the position.
    source(&h, 2, 2);
    let state = h.discord_scan_state(CHANNEL.into()).unwrap().unwrap();
    assert_eq!(state.generation, 2);
    assert_eq!(state.thread_floor_ms, None);
}

// Given: a discovered thread
// When: it is committed again (a restart, a rescan, an unarchive)
// Then: its notice exists once, with the title, the role and the references it was given and
//       nothing else, and a thread that was started from a message does not collide with the
//       notice of that message
#[test]
fn a_thread_is_announced_once_and_its_notice_carries_only_what_a_discovery_may() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source(&h, 1, 1);
    begin(&h, 1, 1, 7_000);
    // The channel message 2001 has a notice of its own, and the thread started from it has the
    // same ID.
    h.commit_discord_page(DiscordPageCommit {
        channel_id: CHANNEL.into(),
        destination_thread_id: THREAD.into(),
        generation: 1,
        policy: 1,
        notices: vec![DiscordNoticeInput {
            message_id: "2001".into(),
            author: None,
            standing: DiscordNoticeStanding::General,
            direct_mention: false,
        }],
        progress: DiscordPageProgress::Complete {
            upper: "2001".into(),
        },
        undecided: false,
    })
    .unwrap();
    let first = found(&h, 1, 1, vec![announced("2001", "Release plans")]).unwrap();
    assert_eq!(first.announced, 1);
    let again = found(&h, 1, 1, vec![announced("2001", "Release plans")]).unwrap();
    assert_eq!(again, DiscordThreadsOutcome::default());
    let notices = pending(&h, 1, 1);
    assert_eq!(notices.len(), 2, "the message and the thread");
    let thread = notices
        .iter()
        .find(|n| n.kind == DiscordNoticeKind::ThreadDiscovered)
        .expect("a discovery notice");
    assert_eq!(thread.thread_id.as_deref(), Some("2001"));
    assert_eq!(thread.title.as_deref(), Some("Release plans"));
    assert_eq!(thread.creator_role.as_deref(), Some("Moderator"));
    assert_eq!(thread.source_ref.as_deref(), Some("dref2.source"));
    assert_eq!(thread.thread_ref.as_deref(), Some("dref2.thread2001"));
    assert_eq!(thread.standing, DiscordNoticeStanding::General);
    assert!(!thread.direct_mention);
    let message = notices
        .iter()
        .find(|n| n.kind == DiscordNoticeKind::Message)
        .expect("a message notice");
    assert_eq!(message.message_id, "2001");
    assert_eq!(message.thread_id, None);
    assert_eq!(message.title, None);
    assert_ne!(message.notification_id, thread.notification_id);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_threads WHERE state='announced'"),
        1
    );
    assert_eq!(
        discord_thread_notification_id(CHANNEL, 1, "2001"),
        thread.notification_id
    );
    let known = h.discord_known_threads(CHANNEL.into(), 1, 1).unwrap();
    assert_eq!(known, ["2001"]);
}

// Given: threads that were judged and not announced (an ignored, blocked or bot origin)
// When: they are committed again under the same policy and under a newer one
// Then: no notice appears; the same policy leaves them judged, a newer one judges them again
#[test]
fn a_quiet_thread_leaves_no_notice_and_is_judged_again_only_under_a_newer_policy() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source(&h, 1, 1);
    begin(&h, 1, 1, 7_000);
    let outcome = found(&h, 1, 1, vec![quiet("3001"), quiet("3002")]).unwrap();
    assert_eq!(outcome.recorded_quiet, 2);
    assert_eq!(outcome.announced, 0);
    assert!(pending(&h, 1, 1).is_empty());
    assert_eq!(
        h.discord_known_threads(CHANNEL.into(), 1, 1).unwrap().len(),
        2
    );
    // Under the same policy they are known; under a newer one they are to be judged again.
    assert!(
        h.discord_known_threads(CHANNEL.into(), 1, 2)
            .unwrap()
            .is_empty()
    );
    // Judged again under policy 2, one of them may now be announced.
    let again = found(&h, 1, 2, vec![announced("3001", "now fine"), quiet("3002")]).unwrap();
    assert_eq!(again.announced, 1);
    assert_eq!(again.recorded_quiet, 1);
    assert_eq!(pending(&h, 1, 2).len(), 1);
    assert_eq!(
        h.discord_known_threads(CHANNEL.into(), 1, 2).unwrap().len(),
        2
    );
    // An announced thread is never judged again, whatever the policy.
    let none = found(&h, 1, 3, vec![quiet("3001")]).unwrap();
    assert_eq!(none, DiscordThreadsOutcome::default());
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_threads WHERE state='announced'"),
        1
    );
}

// Given: a source that already holds as many pending notices as it may
// When: another thread is announced
// Then: it is left unrecorded (so it is judged again later), not lost and not recorded as known
#[test]
fn an_announcement_over_the_pending_limit_is_deferred_not_lost() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source(&h, 1, 1);
    begin(&h, 1, 1, 7_000);
    let findings: Vec<_> = (0..DISCORD_MAX_PENDING)
        .map(|n| announced(&format!("{}", 5_000 + n), "t"))
        .collect();
    assert_eq!(
        found(&h, 1, 1, findings).unwrap().announced,
        DISCORD_MAX_PENDING
    );
    let over = found(&h, 1, 1, vec![announced("9000", "late")]).unwrap();
    assert_eq!(over.deferred, 1);
    assert_eq!(over.announced, 0);
    assert!(
        !h.discord_known_threads(CHANNEL.into(), 1, 1)
            .unwrap()
            .contains(&"9000".to_owned())
    );
}

// Given: a thread
// When: the same wish is stored repeatedly, and the opposite one after it
// Then: a wish equal to the stored one changes nothing (not even where the subscription started),
//       every change counts in both directions, and the position starts from where it was told to
#[test]
fn a_subscription_is_idempotent_counts_every_change_and_starts_where_it_was_told() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source(&h, 1, 1);
    begin(&h, 1, 1, 7_000);
    assert_eq!(
        subscribe(&h, 1, 1, "4001", false, None).unwrap(),
        DiscordSubscription {
            subscribed: false,
            subscription: 0,
            changed: false
        },
        "ending what never began is a no-op and creates nothing"
    );
    assert_eq!(db.count("SELECT COUNT(*) FROM discord_threads"), 0);
    let first = subscribe(&h, 1, 1, "4001", true, Some("4100")).unwrap();
    assert_eq!(
        first,
        DiscordSubscription {
            subscribed: true,
            subscription: 1,
            changed: true
        }
    );
    let same = subscribe(&h, 1, 1, "4001", true, Some("4999")).unwrap();
    assert_eq!(
        same,
        DiscordSubscription {
            subscribed: true,
            subscription: 1,
            changed: false
        }
    );
    let row = h
        .discord_thread_row(CHANNEL.into(), 1, "4001".into())
        .unwrap()
        .unwrap();
    assert_eq!(
        row.cursor.as_deref(),
        Some("4100"),
        "the start is not moved"
    );
    assert_eq!(row.state, DiscordThreadState::Known);
    let ended = subscribe(&h, 1, 1, "4001", false, None).unwrap();
    assert_eq!(
        ended,
        DiscordSubscription {
            subscribed: false,
            subscription: 2,
            changed: true
        }
    );
    assert_eq!(
        subscribe(&h, 1, 1, "4001", false, None).unwrap(),
        DiscordSubscription {
            subscribed: false,
            subscription: 2,
            changed: false
        }
    );
    let again = subscribe(&h, 1, 1, "4001", true, Some("4200")).unwrap();
    assert_eq!(again.subscription, 3, "a new subscription is a new count");
    let row = h
        .discord_thread_row(CHANNEL.into(), 1, "4001".into())
        .unwrap()
        .unwrap();
    assert_eq!(row.cursor.as_deref(), Some("4200"));
    assert_eq!(
        h.discord_subscribed_threads(CHANNEL.into(), 1)
            .unwrap()
            .len(),
        1
    );
}

// Given: a source with the most subscribed threads it may have
// When: one more is asked for, and one is ended first
// Then: the extra one is refused and a place freed by an ending is usable
#[test]
fn the_number_of_subscribed_threads_of_a_source_is_bounded() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source(&h, 1, 1);
    begin(&h, 1, 1, 7_000);
    for n in 0..DISCORD_MAX_SUBSCRIBED_THREADS {
        subscribe(&h, 1, 1, &format!("{}", 6_000 + n), true, Some("1")).unwrap();
    }
    assert_eq!(
        subscribe(&h, 1, 1, "7000", true, Some("1")).map(|_| ()),
        conflict("subscription_limit")
    );
    subscribe(&h, 1, 1, "6000", false, None).unwrap();
    assert!(
        subscribe(&h, 1, 1, "7000", true, Some("1"))
            .unwrap()
            .changed
    );
}

// Given: a subscribed thread with a page read under its subscription
// When: the page is committed, committed again, and committed after an unsubscription or a new
//       subscription
// Then: the notices and the cursor move together once; nothing is delivered after the
//       subscription that read the page ended; pending notices of the thread are retired with it
#[test]
fn a_thread_page_commits_with_its_cursor_and_never_after_the_subscription_ended() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source(&h, 1, 1);
    begin(&h, 1, 1, 7_000);
    let subscription = subscribe(&h, 1, 1, "4001", true, Some("4100"))
        .unwrap()
        .subscription;
    let outcome = h
        .commit_discord_thread_page(page(1, 1, "4001", subscription, &["4101", "4102"], "4102"))
        .unwrap();
    assert_eq!(outcome.inserted, 2);
    let row = h
        .discord_thread_row(CHANNEL.into(), 1, "4001".into())
        .unwrap()
        .unwrap();
    assert_eq!(row.cursor.as_deref(), Some("4102"));
    let notices = pending(&h, 1, 1);
    assert_eq!(notices.len(), 2);
    assert!(notices.iter().all(|n| {
        n.kind == DiscordNoticeKind::Message
            && n.thread_id.as_deref() == Some("4001")
            && n.thread_ref.as_deref() == Some("dref2.thread4001")
            && n.title.is_none()
    }));
    // The same page again is behind the cursor.
    assert_eq!(
        h.commit_discord_thread_page(page(1, 1, "4001", subscription, &["4101"], "4102"))
            .map(|_| ()),
        conflict("cursor_regressed")
    );
    // A message at or below the cursor cannot ride on a later page.
    assert_eq!(
        h.commit_discord_thread_page(page(1, 1, "4001", subscription, &["4102"], "4110"))
            .map(|_| ()),
        conflict("message_outside_page")
    );
    // The subscription ends: what is pending for the thread is retired with it, and a page read
    // under it is refused.
    subscribe(&h, 1, 1, "4001", false, None).unwrap();
    assert!(pending(&h, 1, 1).is_empty());
    assert_eq!(
        h.commit_discord_thread_page(page(1, 1, "4001", subscription, &["4111"], "4111"))
            .map(|_| ()),
        conflict("subscription_changed")
    );
    // A new subscription is a new count: a page of the old one is still refused.
    let renewed = subscribe(&h, 1, 1, "4001", true, Some("4200"))
        .unwrap()
        .subscription;
    assert_ne!(renewed, subscription);
    assert_eq!(
        h.commit_discord_thread_page(page(1, 1, "4001", subscription, &["4201"], "4201"))
            .map(|_| ()),
        conflict("subscription_changed")
    );
    assert!(
        h.commit_discord_thread_page(page(1, 1, "4001", renewed, &["4201"], "4201"))
            .is_ok()
    );
}

// Given: subscribed threads
// When: one is found hidden or gone
// Then: its subscription ends (and counts), what was pending for it is retired, a gone thread
//       cannot be subscribed again, and the other thread is untouched
#[test]
fn a_hidden_or_gone_thread_stops_being_delivered_and_loses_its_subscription() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source(&h, 1, 1);
    begin(&h, 1, 1, 7_000);
    let a = subscribe(&h, 1, 1, "4001", true, Some("4100"))
        .unwrap()
        .subscription;
    let b = subscribe(&h, 1, 1, "4002", true, Some("4100"))
        .unwrap()
        .subscription;
    h.commit_discord_thread_page(page(1, 1, "4001", a, &["4101"], "4101"))
        .unwrap();
    h.commit_discord_thread_page(page(1, 1, "4002", b, &["4102"], "4102"))
        .unwrap();
    h.settle_discord_thread(
        CHANNEL.into(),
        1,
        1,
        "4001".into(),
        DiscordThreadSettlement::Hidden,
        None,
    )
    .unwrap();
    let hidden = h
        .discord_thread_row(CHANNEL.into(), 1, "4001".into())
        .unwrap()
        .unwrap();
    assert!(!hidden.subscribed);
    assert_eq!(hidden.subscription, a + 1);
    assert_eq!(hidden.state, DiscordThreadState::Quiet);
    let left = pending(&h, 1, 1);
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].thread_id.as_deref(), Some("4002"));
    h.settle_discord_thread(
        CHANNEL.into(),
        1,
        1,
        "4002".into(),
        DiscordThreadSettlement::Gone,
        None,
    )
    .unwrap();
    assert_eq!(
        subscribe(&h, 1, 1, "4002", true, Some("1")).map(|_| ()),
        conflict("thread_gone")
    );
    // Ending a subscription of a gone thread is still allowed and changes nothing.
    assert!(!subscribe(&h, 1, 1, "4002", false, None).unwrap().changed);
    // A thread that was never stored needs no settling.
    h.settle_discord_thread(
        CHANNEL.into(),
        1,
        1,
        "9999".into(),
        DiscordThreadSettlement::Gone,
        None,
    )
    .unwrap();
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_threads WHERE thread_id='9999'"),
        0
    );
}

// Given: a subscribed thread that was unsubscribed and subscribed again while Discord was asked
// When: the verdict of the look that began under the first wish arrives
// Then: it is not applied to the new wish; one for the current wish is
#[test]
fn a_verdict_reached_under_an_earlier_wish_does_not_end_the_current_one() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source(&h, 1, 1);
    begin(&h, 1, 1, 7_000);
    let first = subscribe(&h, 1, 1, "4001", true, Some("4100"))
        .unwrap()
        .subscription;
    subscribe(&h, 1, 1, "4001", false, None).unwrap();
    let renewed = subscribe(&h, 1, 1, "4001", true, Some("4100"))
        .unwrap()
        .subscription;
    assert_ne!(first, renewed);
    let settle = |expected| {
        h.settle_discord_thread(
            CHANNEL.into(),
            1,
            1,
            "4001".into(),
            DiscordThreadSettlement::Hidden,
            Some(expected),
        )
        .unwrap();
    };
    settle(first);
    assert!(
        h.discord_thread_row(CHANNEL.into(), 1, "4001".into())
            .unwrap()
            .unwrap()
            .subscribed
    );
    settle(renewed);
    assert!(
        !h.discord_thread_row(CHANNEL.into(), 1, "4001".into())
            .unwrap()
            .unwrap()
            .subscribed
    );
}

// Given: threads and subscriptions under connection 1
// When: the source is stale, a newer policy arrives, or a new connection begins
// Then: a stale connection or policy is refused; a newer policy retires what was judged under the
//       older one; a new connection does not inherit the earlier threads or subscriptions
#[test]
fn threads_follow_the_connection_and_the_policy_of_their_source() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source(&h, 1, 2);
    begin(&h, 1, 2, 7_000);
    found(&h, 1, 2, vec![announced("2001", "t")]).unwrap();
    assert_eq!(
        found(&h, 1, 1, vec![quiet("2002")]).map(|_| ()),
        conflict("stale_policy")
    );
    assert_eq!(
        found(&h, 3, 2, vec![quiet("2002")]).map(|_| ()),
        conflict("stale_generation")
    );
    // A newer policy: the pending notice of the older one is retired, and the stored policy moves.
    found(&h, 1, 3, vec![quiet("2003")]).unwrap();
    assert!(pending(&h, 1, 2).is_empty());
    assert_eq!(
        h.discord_scan_state(CHANNEL.into())
            .unwrap()
            .unwrap()
            .policy,
        3
    );
    subscribe(&h, 1, 3, "4001", true, Some("1")).unwrap();
    assert_eq!(db.count("SELECT COUNT(*) FROM discord_threads"), 3);
    // A new connection starts over: no thread and no subscription of the earlier one remains.
    source(&h, 2, 4);
    assert_eq!(db.count("SELECT COUNT(*) FROM discord_threads"), 0);
    assert!(
        h.discord_subscribed_threads(CHANNEL.into(), 1)
            .unwrap()
            .is_empty()
    );
    assert!(
        h.discord_subscribed_threads(CHANNEL.into(), 2)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        subscribe(&h, 2, 4, "4001", true, Some("1"))
            .unwrap()
            .subscription,
        1,
        "a subscription of the new connection counts from the start"
    );
}

// Given: thread rows
// When: the high-water of generation and policy is read
// Then: the thread rows count, so a ledger made again stays above what they hold
#[test]
fn the_high_water_counts_thread_rows() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source(&h, 1, 1);
    begin(&h, 1, 1, 7_000);
    subscribe(&h, 1, 1, "4001", true, Some("1")).unwrap();
    rusqlite::Connection::open(&db.config.db_path)
        .unwrap()
        .execute_batch("UPDATE discord_threads SET generation=40, policy=50")
        .unwrap();
    let water = h.discord_high_water().unwrap();
    assert_eq!((water.generation, water.policy), (40, 50));
}

// Given: subscriptions, one of whose rows can no longer be read
// When: the subscribed threads are listed and followed
// Then: the readable ones are still there and still take pages; the unreadable one is left out
#[test]
fn a_row_that_cannot_be_read_does_not_stop_the_other_subscriptions() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source(&h, 1, 1);
    begin(&h, 1, 1, 7_000);
    let good = subscribe(&h, 1, 1, "4001", true, Some("4100"))
        .unwrap()
        .subscription;
    subscribe(&h, 1, 1, "4002", true, Some("4100")).unwrap();
    rusqlite::Connection::open(&db.config.db_path)
        .unwrap()
        .execute_batch(
            "UPDATE discord_threads SET subscription='not a number' WHERE thread_id='4002'",
        )
        .unwrap();
    let listed = h.discord_subscribed_threads(CHANNEL.into(), 1).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].thread_id, "4001");
    assert!(
        h.commit_discord_thread_page(page(1, 1, "4001", good, &["4101"], "4101"))
            .is_ok()
    );
}

// Given: announced threads and subscriptions
// When: the storage is closed and opened again
// Then: nothing is announced again and the wishes and positions are as they were
#[test]
fn announcements_and_subscriptions_survive_a_restart() {
    let db = Db::new();
    {
        let storage = db.open();
        let h = storage.handle();
        source(&h, 1, 1);
        begin(&h, 1, 1, 7_000);
        found(&h, 1, 1, vec![announced("2001", "Release plans")]).unwrap();
        subscribe(&h, 1, 1, "2001", true, Some("2100")).unwrap();
    }
    let storage = db.open();
    let h = storage.handle();
    let again = found(&h, 1, 1, vec![announced("2001", "Release plans")]).unwrap();
    assert_eq!(
        again,
        DiscordThreadsOutcome::default(),
        "no second announcement"
    );
    assert_eq!(
        h.discord_scan_state(CHANNEL.into())
            .unwrap()
            .unwrap()
            .thread_floor_ms,
        Some(7_000)
    );
    let rows = h.discord_subscribed_threads(CHANNEL.into(), 1).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].cursor.as_deref(), Some("2100"));
    assert_eq!(
        subscribe(&h, 1, 1, "2001", true, Some("9999")).unwrap(),
        DiscordSubscription {
            subscribed: true,
            subscription: 1,
            changed: false
        }
    );
    assert_eq!(
        pending(&h, 1, 1).len(),
        1,
        "the one notice of before the restart"
    );
}
