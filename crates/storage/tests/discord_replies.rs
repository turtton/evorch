//! The reply ledger (ADR 0047 §3): budget, one send per target, and the stop that only the
//! owner lifts, across a restart. The clock is a number the test passes in.

use storage::discord_reply::*;
use storage::{Storage, StorageConfig, StorageHandle};

const BOT: &str = "300";
const CHANNEL: &str = "200";
const MIN: i64 = 60_000;

struct Db {
    _dir: tempfile::TempDir,
    config: StorageConfig,
}

impl Db {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("replies.db"),
            ..Default::default()
        };
        Self { _dir: dir, config }
    }
    fn open(&self) -> Storage {
        Storage::open(self.config.clone()).unwrap()
    }
    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.config.db_path).unwrap()
    }
}

fn want(mode: DiscordReplyMode, target: &str, core: &str) -> DiscordReplyReservation {
    DiscordReplyReservation {
        bot_user_id: BOT.into(),
        channel_id: CHANNEL.into(),
        generation: 1,
        policy: 1,
        target_message_id: target.into(),
        digest: format!("digest-{target}"),
        mode,
        core_epoch: core.into(),
    }
}

fn auto(target: &str) -> DiscordReplyReservation {
    want(DiscordReplyMode::Auto, target, "core-a")
}

fn reserved(outcome: DiscordReplyReserve) -> i64 {
    match outcome {
        DiscordReplyReserve::Reserved { attempt_id } => attempt_id,
        other => panic!("expected a reservation, got {other:?}"),
    }
}

fn pause_of(h: &StorageHandle) -> Option<DiscordReplyPause> {
    h.discord_reply_pause(BOT.into(), CHANNEL.into()).unwrap()
}

#[test]
fn three_automatic_attempts_per_window_whatever_became_of_them() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    let t0 = 1_000_000;
    // Sent, refused by Discord and still under way all count: the budget is of attempts.
    let a = reserved(h.reserve_discord_reply(auto("1"), t0).unwrap());
    h.settle_discord_reply(a, DiscordReplyResult::Sent, t0)
        .unwrap();
    let b = reserved(h.reserve_discord_reply(auto("2"), t0 + MIN).unwrap());
    h.settle_discord_reply(b, DiscordReplyResult::NotDelivered, t0 + MIN)
        .unwrap();
    reserved(h.reserve_discord_reply(auto("3"), t0 + 2 * MIN).unwrap());
    assert_eq!(
        h.reserve_discord_reply(auto("4"), t0 + 3 * MIN).unwrap(),
        DiscordReplyReserve::BudgetExhausted
    );
    // A refusal is not an attempt: nothing was recorded for the fourth.
    assert_eq!(h.discord_reply_attempts(CHANNEL.into()).unwrap().len(), 3);
    // Half-open window: still spent one millisecond before the first attempt ages out,
    // free again when it has.
    assert_eq!(
        h.reserve_discord_reply(auto("4"), t0 + 10 * MIN - 1)
            .unwrap(),
        DiscordReplyReserve::BudgetExhausted
    );
    reserved(h.reserve_discord_reply(auto("4"), t0 + 10 * MIN).unwrap());
    assert_eq!(
        h.reserve_discord_reply(auto("5"), t0 + 10 * MIN).unwrap(),
        DiscordReplyReserve::BudgetExhausted,
        "the second attempt is still inside the window"
    );
}

#[test]
fn a_spent_budget_survives_a_restart_and_a_changed_connection_or_policy() {
    let db = Db::new();
    let t0 = 5_000_000;
    {
        let storage = db.open();
        let h = storage.handle();
        for (target, generation, policy) in [("1", 1, 1), ("2", 2, 1), ("3", 1, 2)] {
            let mut r = auto(target);
            r.generation = generation;
            r.policy = policy;
            let id = reserved(h.reserve_discord_reply(r, t0).unwrap());
            h.settle_discord_reply(id, DiscordReplyResult::NotDelivered, t0)
                .unwrap();
        }
        storage.close();
    }
    let storage = db.open();
    let h = storage.handle();
    // A -> B -> A: the budget belongs to the bot and the channel, not to a generation, so
    // re-registering the binding or editing its policy does not buy new attempts.
    for (generation, policy) in [(1, 1), (2, 1), (3, 9), (1, 2)] {
        let mut r = auto("9");
        r.generation = generation;
        r.policy = policy;
        assert_eq!(
            h.reserve_discord_reply(r, t0 + MIN).unwrap(),
            DiscordReplyReserve::BudgetExhausted,
            "generation {generation} policy {policy}"
        );
    }
    // Another channel or another bot has its own budget.
    let mut other_channel = auto("9");
    other_channel.channel_id = "201".into();
    reserved(h.reserve_discord_reply(other_channel, t0).unwrap());
    let mut other_bot = auto("10");
    other_bot.bot_user_id = "301".into();
    reserved(h.reserve_discord_reply(other_bot, t0).unwrap());
}

#[test]
fn a_confirmed_reply_neither_spends_nor_waits_for_the_automatic_budget() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    let t0 = 9_000_000;
    for target in ["1", "2", "3"] {
        reserved(h.reserve_discord_reply(auto(target), t0).unwrap());
    }
    assert_eq!(
        h.reserve_discord_reply(auto("4"), t0).unwrap(),
        DiscordReplyReserve::BudgetExhausted
    );
    // The owner approved this one; four of them do not make the automatic budget fuller.
    for target in ["11", "12", "13", "14"] {
        reserved(
            h.reserve_discord_reply(want(DiscordReplyMode::Confirmed, target, "core-a"), t0)
                .unwrap(),
        );
    }
    let spent = h
        .discord_reply_attempts(CHANNEL.into())
        .unwrap()
        .iter()
        .filter(|a| a.mode == DiscordReplyMode::Auto)
        .count();
    assert_eq!(spent, 3);
}

#[test]
fn one_message_is_answered_once_whoever_asks_and_an_uncertain_attempt_never_frees_it() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    let t0 = 1;
    let first = reserved(h.reserve_discord_reply(auto("7"), t0).unwrap());
    // Under way: a second caller, automatic or confirmed, is refused.
    for mode in [DiscordReplyMode::Auto, DiscordReplyMode::Confirmed] {
        assert_eq!(
            h.reserve_discord_reply(want(mode, "7", "core-a"), t0)
                .unwrap(),
            DiscordReplyReserve::TargetTaken
        );
    }
    // Certainly not delivered: the target is free again.
    h.settle_discord_reply(first, DiscordReplyResult::NotDelivered, t0)
        .unwrap();
    let second = reserved(
        h.reserve_discord_reply(want(DiscordReplyMode::Confirmed, "7", "core-a"), t0)
            .unwrap(),
    );
    h.settle_discord_reply(second, DiscordReplyResult::Sent, t0)
        .unwrap();
    assert_eq!(
        h.reserve_discord_reply(auto("7"), t0).unwrap(),
        DiscordReplyReserve::TargetTaken,
        "a sent reply is not repeated"
    );
    // A result is recorded once.
    assert!(
        h.settle_discord_reply(second, DiscordReplyResult::NotDelivered, t0)
            .is_err()
    );
    // Unknown outcome: stops the replies and keeps the target taken after re-enabling.
    let third = reserved(h.reserve_discord_reply(auto("8"), t0).unwrap());
    h.settle_discord_reply(third, DiscordReplyResult::Unknown, t0)
        .unwrap();
    assert_eq!(pause_of(&h), Some(DiscordReplyPause::OutcomeUnknown));
    assert!(
        h.reenable_discord_replies(BOT.into(), CHANNEL.into())
            .unwrap()
    );
    assert_eq!(
        h.reserve_discord_reply(auto("8"), t0 + 20 * MIN).unwrap(),
        DiscordReplyReserve::TargetTaken
    );
    assert_eq!(
        h.reserve_discord_reply(want(DiscordReplyMode::Confirmed, "8", "core-a"), t0)
            .unwrap(),
        DiscordReplyReserve::TargetTaken
    );
}

#[test]
fn concurrent_callers_for_one_target_make_exactly_one_reservation() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    let outcomes: Vec<_> = (0..8)
        .map(|n| {
            let h = h.clone();
            std::thread::spawn(move || {
                let mode = if n % 2 == 0 {
                    DiscordReplyMode::Auto
                } else {
                    DiscordReplyMode::Confirmed
                };
                h.reserve_discord_reply(want(mode, "42", "core-a"), 1)
                    .unwrap()
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|t| t.join().unwrap())
        .collect();
    let won = outcomes
        .iter()
        .filter(|o| matches!(o, DiscordReplyReserve::Reserved { .. }))
        .count();
    assert_eq!(won, 1, "{outcomes:?}");
    assert!(outcomes.iter().all(|o| matches!(
        o,
        DiscordReplyReserve::Reserved { .. } | DiscordReplyReserve::TargetTaken
    )));
}

#[test]
fn concurrent_callers_cannot_exceed_the_budget() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    let outcomes: Vec<_> = (0..10)
        .map(|n| {
            let h = h.clone();
            std::thread::spawn(move || {
                h.reserve_discord_reply(auto(&format!("{}", 100 + n)), 7)
                    .unwrap()
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|t| t.join().unwrap())
        .collect();
    let won = outcomes
        .iter()
        .filter(|o| matches!(o, DiscordReplyReserve::Reserved { .. }))
        .count();
    assert_eq!(won, DISCORD_AUTO_REPLY_LIMIT as usize, "{outcomes:?}");
}

#[test]
fn a_crash_between_reservation_and_result_stops_replies_until_the_owner_re_enables() {
    let db = Db::new();
    let t0 = 2_000_000;
    {
        let storage = db.open();
        let h = storage.handle();
        // The POST may have started: the core never recorded what came of it.
        reserved(h.reserve_discord_reply(auto("50"), t0).unwrap());
        storage.close();
    }
    let storage = db.open();
    let h = storage.handle();
    // The next core's first decision finds the orphan, whichever target it is for.
    assert_eq!(
        h.reserve_discord_reply(want(DiscordReplyMode::Confirmed, "51", "core-b"), t0 + 1)
            .unwrap(),
        DiscordReplyReserve::Paused(DiscordReplyPause::OutcomeUnknown)
    );
    let attempts = h.discord_reply_attempts(CHANNEL.into()).unwrap();
    assert_eq!(attempts.len(), 1, "the refused one left nothing");
    assert_eq!(attempts[0].state, DiscordReplyAttemptState::Unknown);
    // It survives yet another restart, and nothing but the owner lifts it.
    storage.close();
    let storage = db.open();
    let h = storage.handle();
    assert_eq!(pause_of(&h), Some(DiscordReplyPause::OutcomeUnknown));
    assert_eq!(
        h.settle_orphaned_discord_replies("core-c".into(), t0 + 2)
            .unwrap(),
        0
    );
    assert!(
        h.reenable_discord_replies(BOT.into(), CHANNEL.into())
            .unwrap()
    );
    assert!(
        !h.reenable_discord_replies(BOT.into(), CHANNEL.into())
            .unwrap()
    );
    reserved(
        h.reserve_discord_reply(want(DiscordReplyMode::Auto, "51", "core-c"), t0 + 3)
            .unwrap(),
    );
    // The orphan's target is not posted to again.
    assert_eq!(
        h.reserve_discord_reply(want(DiscordReplyMode::Auto, "50", "core-c"), t0 + 4)
            .unwrap(),
        DiscordReplyReserve::TargetTaken
    );
}

#[test]
fn a_reservation_of_the_running_core_is_not_an_orphan() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    reserved(h.reserve_discord_reply(auto("60"), 1).unwrap());
    // Same core, another request: the running attempt is left to finish.
    reserved(h.reserve_discord_reply(auto("61"), 2).unwrap());
    assert_eq!(pause_of(&h), None);
    assert_eq!(
        h.settle_orphaned_discord_replies("core-a".into(), 3)
            .unwrap(),
        0
    );
    assert_eq!(
        h.settle_orphaned_discord_replies("core-b".into(), 3)
            .unwrap(),
        2
    );
    assert_eq!(pause_of(&h), Some(DiscordReplyPause::OutcomeUnknown));
}

#[test]
fn a_stop_belongs_to_the_bot_and_the_channel_and_blocks_both_ways_of_sending() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    let id = reserved(h.reserve_discord_reply(auto("70"), 1).unwrap());
    h.settle_discord_reply(
        id,
        DiscordReplyResult::NotDeliveredPaused(DiscordReplyPause::Unauthorized),
        1,
    )
    .unwrap();
    assert_eq!(pause_of(&h), Some(DiscordReplyPause::Unauthorized));
    for mode in [DiscordReplyMode::Auto, DiscordReplyMode::Confirmed] {
        let mut r = want(mode, "71", "core-a");
        // A new connection or policy of the same bot and channel is still stopped.
        r.generation = 4;
        r.policy = 4;
        assert_eq!(
            h.reserve_discord_reply(r, 1).unwrap(),
            DiscordReplyReserve::Paused(DiscordReplyPause::Unauthorized)
        );
    }
    let mut other_channel = auto("72");
    other_channel.channel_id = "201".into();
    reserved(h.reserve_discord_reply(other_channel, 1).unwrap());
    // The first cause stays when another follows.
    h.pause_discord_replies(BOT.into(), CHANNEL.into(), DiscordReplyPause::Identity, 2)
        .unwrap();
    assert_eq!(pause_of(&h), Some(DiscordReplyPause::Unauthorized));
    // The refused target was never recorded, so it is free after the owner acts.
    assert!(
        h.reenable_discord_replies(BOT.into(), CHANNEL.into())
            .unwrap()
    );
    reserved(h.reserve_discord_reply(auto("71"), 3).unwrap());
}

#[test]
fn the_ledger_keeps_ids_and_a_digest_never_text() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    reserved(h.reserve_discord_reply(auto("80"), 1).unwrap());
    let columns: Vec<String> = db
        .sql()
        .prepare("SELECT name FROM pragma_table_info('discord_reply_attempts')")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        !columns
            .iter()
            .any(|c| c.contains("text") || c.contains("content") || c.contains("body")),
        "{columns:?}"
    );
    // Malformed IDs are not stored.
    let mut bad = auto("81");
    bad.target_message_id = "not-a-snowflake".into();
    assert!(h.reserve_discord_reply(bad, 1).is_err());
}

#[test]
fn an_attempt_is_read_with_the_generation_and_policy_it_was_made_under() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    let mut under_later = auto("1");
    under_later.generation = 4;
    under_later.policy = 7;
    reserved(h.reserve_discord_reply(under_later, 1_000).unwrap());
    let attempts = h.discord_reply_attempts(CHANNEL.into()).unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!((attempts[0].generation, attempts[0].policy), (4, 7));
}
