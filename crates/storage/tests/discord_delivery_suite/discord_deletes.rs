//! The deletion ledger (ADR 0049 §4; DC-9, DC-10): one attempt per bot and parent channel in a
//! window of 60 seconds, threads counted with their parent, one deletion per message, and the stop
//! that only the owner lifts, across a restart. The clock is a number the test passes in. The last
//! test is DC-4(c): the reply ledger of an earlier build keeps working as a reservation, a single
//! send and a stop after the migration that adds this one.

use storage::discord_delete::*;
use storage::discord_reply::*;
use storage::{Storage, StorageConfig, StorageHandle};

const BOT: &str = "300";
const PARENT: &str = "200";
const THREAD: &str = "700";
const SEC: i64 = 1_000;

struct Db {
    _dir: tempfile::TempDir,
    config: StorageConfig,
}

impl Db {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("deletes.db"),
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

fn want(channel: &str, target: &str, core: &str) -> DiscordDeleteReservation {
    DiscordDeleteReservation {
        bot_user_id: BOT.into(),
        channel_id: PARENT.into(),
        target_channel_id: channel.into(),
        generation: 1,
        policy: 1,
        target_message_id: target.into(),
        call_id: format!("call-{target}"),
        core_epoch: core.into(),
    }
}

fn reserved(outcome: DiscordDeleteReserve) -> i64 {
    match outcome {
        DiscordDeleteReserve::Reserved { attempt_id } => attempt_id,
        other => panic!("expected a reservation, got {other:?}"),
    }
}

fn pause_of(h: &StorageHandle) -> Option<DiscordDeletePause> {
    h.discord_delete_pause(BOT.into(), PARENT.into()).unwrap()
}

// Given: one parent channel with a thread, and a clock the test moves
// When: deletions are attempted in the parent and in the thread, whatever became of the first
// Then: the second attempt within 60 seconds is refused and records nothing, whichever channel it
//       is in; it is allowed exactly when the first has aged out, and not before
#[test]
fn one_attempt_per_window_for_the_parent_and_its_threads_whatever_became_of_it() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    let t0 = 1_000_000;
    let first = reserved(
        h.reserve_discord_delete(want(PARENT, "1", "core-a"), t0)
            .unwrap(),
    );
    h.settle_discord_delete(first, DiscordDeleteResult::NotDeleted, t0)
        .unwrap();
    for at in [t0, t0 + 59 * SEC, t0 + 60 * SEC - 1] {
        assert_eq!(
            h.reserve_discord_delete(want(THREAD, "2", "core-a"), at)
                .unwrap(),
            DiscordDeleteReserve::BudgetExhausted,
            "a refused attempt in the thread at {at}"
        );
    }
    assert_eq!(
        h.discord_delete_attempts(PARENT.into()).unwrap().len(),
        1,
        "a refusal is not an attempt"
    );
    let second = reserved(
        h.reserve_discord_delete(want(THREAD, "2", "core-a"), t0 + 60 * SEC)
            .unwrap(),
    );
    assert_eq!(
        h.reserve_discord_delete(want(PARENT, "3", "core-a"), t0 + 60 * SEC)
            .unwrap(),
        DiscordDeleteReserve::BudgetExhausted
    );
    h.settle_discord_delete(second, DiscordDeleteResult::Deleted, t0 + 60 * SEC)
        .unwrap();
    // Another parent of the same bot has a budget of its own.
    let mut other = want(PARENT, "9", "core-a");
    other.channel_id = "210".into();
    other.target_channel_id = "210".into();
    reserved(h.reserve_discord_delete(other, t0 + 60 * SEC).unwrap());
}

// Given: a spent budget, then a restart, a changed connection and a changed policy
// When: another attempt is made
// Then: it is refused each time: neither a restart nor a new generation or policy resets it
#[test]
fn a_spent_budget_survives_a_restart_and_a_changed_connection_or_policy() {
    let db = Db::new();
    let t0 = 5_000_000;
    {
        let storage = db.open();
        let h = storage.handle();
        let id = reserved(
            h.reserve_discord_delete(want(PARENT, "1", "core-a"), t0)
                .unwrap(),
        );
        h.settle_discord_delete(id, DiscordDeleteResult::Deleted, t0)
            .unwrap();
        storage.close();
    }
    let storage = db.open();
    let h = storage.handle();
    for (generation, policy) in [(1, 1), (2, 1), (1, 2), (9, 9)] {
        let mut next = want(PARENT, "2", "core-b");
        next.generation = generation;
        next.policy = policy;
        assert_eq!(
            h.reserve_discord_delete(next, t0 + 10 * SEC).unwrap(),
            DiscordDeleteReserve::BudgetExhausted,
            "generation {generation}, policy {policy}"
        );
    }
}

// Given: a clock that went back below the stamp of an earlier attempt
// When: another attempt is made
// Then: it is refused: an attempt stamped in the future is not shown to be old
#[test]
fn an_attempt_stamped_in_the_future_still_counts() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    reserved(
        h.reserve_discord_delete(want(PARENT, "1", "core-a"), 9_000_000)
            .unwrap(),
    );
    assert_eq!(
        h.reserve_discord_delete(want(PARENT, "2", "core-a"), 1_000_000)
            .unwrap(),
        DiscordDeleteReserve::BudgetExhausted
    );
}

// Given: a message whose deletion is under way, done, or of unknown outcome, and one that
//        certainly did not reach Discord
// When: the same message is reserved again after the budget has aged out
// Then: only the one that certainly did not reach Discord is free again
#[test]
fn a_message_is_deleted_once_and_only_a_certain_miss_frees_it() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    let t0 = 1_000_000;
    let at = std::cell::Cell::new(t0);
    let later = || {
        at.set(at.get() + 61 * SEC);
        at.get()
    };
    let a = reserved(
        h.reserve_discord_delete(want(PARENT, "1", "core-a"), later())
            .unwrap(),
    );
    assert_eq!(
        h.reserve_discord_delete(want(PARENT, "1", "core-a"), later())
            .unwrap(),
        DiscordDeleteReserve::TargetTaken,
        "under way"
    );
    h.settle_discord_delete(a, DiscordDeleteResult::Deleted, at.get())
        .unwrap();
    assert_eq!(
        h.reserve_discord_delete(want(PARENT, "1", "core-a"), later())
            .unwrap(),
        DiscordDeleteReserve::TargetTaken,
        "done"
    );
    let miss = reserved(
        h.reserve_discord_delete(want(PARENT, "2", "core-a"), later())
            .unwrap(),
    );
    h.settle_discord_delete(miss, DiscordDeleteResult::NotDeleted, at.get())
        .unwrap();
    let again = reserved(
        h.reserve_discord_delete(want(PARENT, "2", "core-a"), later())
            .unwrap(),
    );
    h.settle_discord_delete(again, DiscordDeleteResult::NotDeleted, at.get())
        .unwrap();
    // The same message ID in another channel is another message.
    reserved(
        h.reserve_discord_delete(want(THREAD, "1", "core-a"), later())
            .unwrap(),
    );
}

// Given: a deletion whose result is unknown, a core that died after a reservation, and a refusal
//        of the credential
// When: the owner has not lifted the stop and then does
// Then: nothing is reserved while the stop stands, whichever message; the first cause stays; a
//       lifted stop does not free the message whose outcome is unknown; and the reply ledger of
//       the same bot and channel is not stopped by any of it
#[test]
fn an_unknown_outcome_stops_deletions_until_the_owner_lifts_it_and_replies_are_not_touched() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    let t0 = 1_000_000;
    let id = reserved(
        h.reserve_discord_delete(want(PARENT, "1", "core-a"), t0)
            .unwrap(),
    );
    h.settle_discord_delete(id, DiscordDeleteResult::Unknown, t0)
        .unwrap();
    assert_eq!(pause_of(&h), Some(DiscordDeletePause::OutcomeUnknown));
    h.pause_discord_deletes(
        BOT.into(),
        PARENT.into(),
        DiscordDeletePause::Unauthorized,
        t0 + 1,
    )
    .unwrap();
    assert_eq!(
        pause_of(&h),
        Some(DiscordDeletePause::OutcomeUnknown),
        "the first cause stays"
    );
    for target in ["1", "2"] {
        assert_eq!(
            h.reserve_discord_delete(want(PARENT, target, "core-a"), t0 + 120 * SEC)
                .unwrap(),
            DiscordDeleteReserve::Paused(DiscordDeletePause::OutcomeUnknown)
        );
    }
    assert!(
        h.reenable_discord_deletes(BOT.into(), PARENT.into(), t0 + 121 * SEC)
            .unwrap()
    );
    assert_eq!(pause_of(&h), None);
    assert_eq!(
        h.reserve_discord_delete(want(PARENT, "1", "core-a"), t0 + 120 * SEC)
            .unwrap(),
        DiscordDeleteReserve::TargetTaken,
        "a lifted stop does not free what may have been deleted"
    );
    reserved(
        h.reserve_discord_delete(want(PARENT, "2", "core-a"), t0 + 120 * SEC)
            .unwrap(),
    );

    // The reply ledger has its own stop and is untouched by the deletions'.
    assert_eq!(
        h.discord_reply_pause(BOT.into(), PARENT.into()).unwrap(),
        None
    );
    h.pause_discord_replies(BOT.into(), PARENT.into(), DiscordReplyPause::Forbidden, t0)
        .unwrap();
    assert_eq!(
        h.discord_delete_pause(BOT.into(), PARENT.into()).unwrap(),
        None,
        "a stop of replies does not stop deletions"
    );
}

// Given: a reservation that a core wrote and never settled
// When: another core reserves anything, and a reserved attempt that no core settled meets the
//       owner's lifting of a stop
// Then: the first becomes unknown and stops the bot's deletions in its parent; the second is
//       closed as unknown first, and the stop that follows is the one the owner then lifts
#[test]
fn a_reservation_left_by_a_dead_core_is_unknown_and_stops_deletions() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    let t0 = 1_000_000;
    reserved(
        h.reserve_discord_delete(want(PARENT, "1", "core-dead"), t0)
            .unwrap(),
    );
    assert_eq!(
        h.reserve_discord_delete(want(PARENT, "2", "core-new"), t0 + 120 * SEC)
            .unwrap(),
        DiscordDeleteReserve::Paused(DiscordDeletePause::OutcomeUnknown)
    );
    let attempts = h.discord_delete_attempts(PARENT.into()).unwrap();
    assert_eq!(attempts[0].state, DiscordDeleteAttemptState::Unknown);
    assert_eq!(
        h.settle_orphaned_discord_deletes("core-newer".into(), t0 + 200 * SEC)
            .unwrap(),
        0,
        "settled once"
    );

    // An open reservation of the current core, found when the stop is lifted after the ledger
    // could not record a result.
    assert!(
        h.reenable_discord_deletes(BOT.into(), PARENT.into(), t0 + 250 * SEC)
            .unwrap()
    );
    reserved(
        h.reserve_discord_delete(want(PARENT, "3", "core-new"), t0 + 300 * SEC)
            .unwrap(),
    );
    assert_eq!(
        h.settle_open_discord_deletes(BOT.into(), PARENT.into(), t0 + 301 * SEC)
            .unwrap(),
        1
    );
    assert_eq!(pause_of(&h), Some(DiscordDeletePause::OutcomeUnknown));
}

// Given: a ledger that is read through another bot, another parent and malformed IDs
// When: the stop is read, written or lifted
// Then: only the named bot and parent are affected, and an ID that is not a snowflake is an error,
//       never an empty answer
#[test]
fn a_stop_names_one_bot_and_one_parent_and_a_malformed_id_is_an_error() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    h.pause_discord_deletes(BOT.into(), PARENT.into(), DiscordDeletePause::Forbidden, 1)
        .unwrap();
    assert_eq!(pause_of(&h), Some(DiscordDeletePause::Forbidden));
    assert_eq!(
        h.discord_delete_pause("301".into(), PARENT.into()).unwrap(),
        None
    );
    assert_eq!(
        h.discord_delete_pause(BOT.into(), "210".into()).unwrap(),
        None
    );
    assert!(
        h.pause_discord_deletes(
            "bot".into(),
            PARENT.into(),
            DiscordDeletePause::Forbidden,
            1
        )
        .is_err()
    );
    let mut bad = want(PARENT, "1", "core-a");
    bad.target_message_id = "not-a-snowflake".into();
    assert!(h.reserve_discord_delete(bad, 1).is_err());
    assert!(
        db.sql()
            .query_row("SELECT COUNT(*) FROM discord_delete_attempts", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
            == 0
    );
}

// Given: the reply ledger of an earlier build (schema 108): a reservation that a dead core left, a
//        message that was answered once, a message of unknown outcome, three automatic attempts of
//        the window and a stop of another channel
// When: this build opens that database (the deletion ledger is added) and the replies are decided
// Then: DC-4(c): the reservation is settled as unknown and stops its channel, the answered message
//       is not answered again, the unknown one stays taken, the budget counts the old attempts and a
//       stop still stops; the deletion ledger starts empty and is not affected
#[test]
fn the_reply_ledger_of_an_earlier_build_keeps_its_reservation_its_single_send_and_its_stop() {
    let db = Db::new();
    let t0 = 40_000_000;
    {
        let storage = db.open();
        storage.close();
    }
    {
        let conn = db.sql();
        conn.execute_batch(concat!(
            include_str!("../../undo/undo_v138.sql"),
            include_str!("../../undo/undo_v137.sql"),
            include_str!("../../undo/undo_v135.sql"),
            include_str!("../../undo/undo_v134.sql"),
            include_str!("../../undo/undo_v133.sql"),
            include_str!("../../undo/undo_v132.sql"),
            include_str!("../../undo/undo_v131.sql"),
            include_str!("../../undo/undo_v130.sql"),
            include_str!("../../undo/undo_v129.sql"),
            include_str!("../../undo/undo_v128.sql"),
            include_str!("../../undo/undo_v127.sql"),
            include_str!("../../undo/undo_v126.sql"),
            include_str!("../../undo/undo_v125.sql"),
            include_str!("../../undo/undo_v124.sql"),
            include_str!("../../undo/undo_v123.sql"),
            include_str!("../../undo/undo_v122.sql"),
            include_str!("../../undo/undo_v121.sql"),
            include_str!("../../undo/undo_v120.sql"),
            include_str!("../../undo/undo_v119.sql"),
            include_str!("../../undo/undo_v118.sql"),
            include_str!("../../undo/undo_v117.sql"),
            include_str!("../../undo/undo_v116.sql"),
            include_str!("../../undo/undo_v115.sql"),
            include_str!("../../undo/undo_v114.sql"),
            include_str!("../../undo/undo_v113.sql"),
            include_str!("../../undo/undo_v112.sql"),
            include_str!("../../undo/undo_v111.sql"),
            include_str!("../../undo/undo_v110.sql"),
            include_str!("../../undo/undo_v109.sql")
        ))
        .unwrap();
        conn.execute_batch("PRAGMA user_version=108").unwrap();
        conn.execute_batch(&format!(
            "INSERT INTO discord_reply_attempts(bot_user_id,channel_id,generation,policy,target_message_id,digest,mode,state,core_epoch,reserved_at,settled_at)
               VALUES ('300','200',4,5,'901','d1','auto','sent','core-old',{t0},{t0});
             INSERT INTO discord_reply_attempts(bot_user_id,channel_id,generation,policy,target_message_id,digest,mode,state,core_epoch,reserved_at,settled_at)
               VALUES ('300','200',4,5,'902','d2','confirmed','unknown','core-old',{t0},{t0});
             INSERT INTO discord_reply_attempts(bot_user_id,channel_id,generation,policy,target_message_id,digest,mode,state,core_epoch,reserved_at,settled_at)
               VALUES ('300','200',4,5,'903','d3','auto','not_delivered','core-old',{t0},{t0});
             INSERT INTO discord_reply_attempts(bot_user_id,channel_id,generation,policy,target_message_id,digest,mode,core_epoch,reserved_at)
               VALUES ('300','200',4,5,'904','d4','auto','core-dead',{t0});
             INSERT INTO discord_reply_attempts(bot_user_id,channel_id,generation,policy,target_message_id,digest,mode,core_epoch,reserved_at)
               VALUES ('300','210',4,5,'905','d5','auto','core-dead',{t0});
             INSERT INTO discord_reply_pause(bot_user_id,channel_id,reason,paused_at) VALUES ('300','220','forbidden',{t0});"
        ))
        .unwrap();
    }

    let storage = db.open();
    let h = storage.handle();
    assert_eq!(
        h.settle_orphaned_discord_replies("core-new".into(), t0 + SEC)
            .unwrap(),
        2,
        "what a dead core left reserved ended in the dark"
    );
    let attempts = h.discord_reply_attempts("200".into()).unwrap();
    let state_of = |target: &str| {
        attempts
            .iter()
            .find(|a| a.target_message_id == target)
            .unwrap()
            .state
    };
    assert_eq!(state_of("901"), DiscordReplyAttemptState::Sent);
    assert_eq!(state_of("902"), DiscordReplyAttemptState::Unknown);
    assert_eq!(state_of("904"), DiscordReplyAttemptState::Unknown);
    for channel in ["200", "210", "220"] {
        assert!(
            h.discord_reply_pause("300".into(), channel.into())
                .unwrap()
                .is_some(),
            "{channel} is stopped"
        );
    }
    let reply = |channel: &str, target: &str, mode| DiscordReplyReservation {
        bot_user_id: "300".into(),
        channel_id: channel.into(),
        generation: 6,
        policy: 6,
        target_message_id: target.into(),
        digest: "digest".into(),
        mode,
        core_epoch: "core-new".into(),
    };
    for (channel, target) in [("200", "950"), ("210", "950"), ("220", "950")] {
        assert!(
            matches!(
                h.reserve_discord_reply(
                    reply(channel, target, DiscordReplyMode::Auto),
                    t0 + 2 * SEC
                )
                .unwrap(),
                DiscordReplyReserve::Paused(_)
            ),
            "a stop of the earlier build still stops {channel}"
        );
    }

    // The owner lifts the stop of 200: the answered message and the unknown one stay taken, and the
    // old attempts of the window still count against the automatic budget.
    assert!(
        h.reenable_discord_replies("300".into(), "200".into())
            .unwrap()
    );
    for target in ["901", "902", "904"] {
        assert_eq!(
            h.reserve_discord_reply(
                reply("200", target, DiscordReplyMode::Confirmed),
                t0 + 3 * SEC
            )
            .unwrap(),
            DiscordReplyReserve::TargetTaken,
            "{target} is answered, or may be"
        );
    }
    assert_eq!(
        h.reserve_discord_reply(reply("200", "950", DiscordReplyMode::Auto), t0 + 3 * SEC)
            .unwrap(),
        DiscordReplyReserve::BudgetExhausted,
        "the three automatic attempts of the window are spent"
    );
    assert!(matches!(
        h.reserve_discord_reply(
            reply("200", "903", DiscordReplyMode::Confirmed),
            t0 + 3 * SEC
        )
        .unwrap(),
        DiscordReplyReserve::Reserved { .. }
    ));
    assert_eq!(
        h.discord_delete_attempts("200".into()).unwrap().len(),
        0,
        "the deletion ledger starts empty"
    );
    assert_eq!(pause_of(&h), None);
}

// Given: a reservation of the running core that was never settled (the result and the stop could
//        not be written), the window of it long past
// When: the same core, or another connection of it, reserves another deletion, and then the owner
//       lifts the stop
// Then: the reservation is of unknown outcome and the scope is stopped (nothing is reserved), the
//       stop survives until the owner lifts it, and its target stays taken afterwards while another
//       target may be reserved
#[test]
fn a_reservation_of_the_running_core_that_nobody_settled_stops_the_scope_until_the_owner_lifts_it()
{
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    let t0 = 1_000_000;
    reserved(
        h.reserve_discord_delete(want(PARENT, "1", "core-a"), t0)
            .unwrap(),
    );
    assert_eq!(
        h.reserve_discord_delete(want(PARENT, "2", "core-a"), t0 + 30 * SEC)
            .unwrap(),
        DiscordDeleteReserve::BudgetExhausted,
        "inside the window it is the budget that refuses, and the attempt is left as it is"
    );
    assert_eq!(pause_of(&h), None);
    for at in [t0 + 61 * SEC, t0 + 3_600 * SEC] {
        assert_eq!(
            h.reserve_discord_delete(want(PARENT, "2", "core-a"), at)
                .unwrap(),
            DiscordDeleteReserve::Paused(DiscordDeletePause::OutcomeUnknown)
        );
    }
    assert_eq!(pause_of(&h), Some(DiscordDeletePause::OutcomeUnknown));
    assert_eq!(
        h.discord_delete_attempts(PARENT.into()).unwrap().len(),
        1,
        "nothing was reserved for the refused ones"
    );
    assert!(
        h.reenable_discord_deletes(BOT.into(), PARENT.into(), t0 + 3_700 * SEC)
            .unwrap()
    );
    assert_eq!(
        h.reserve_discord_delete(want(PARENT, "1", "core-a"), t0 + 3_800 * SEC)
            .unwrap(),
        DiscordDeleteReserve::TargetTaken
    );
    reserved(
        h.reserve_discord_delete(want(PARENT, "2", "core-a"), t0 + 3_800 * SEC)
            .unwrap(),
    );
}

// Given: a reservation of the running core and no stop
// When: the owner asks to lift a stop of that scope
// Then: nothing is lifted and the reservation is still the reserved one, so that its outcome can
//       still be recorded
#[test]
fn lifting_a_stop_that_is_not_there_leaves_a_reservation_in_flight_alone() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    let t0 = 1_000_000;
    let id = reserved(
        h.reserve_discord_delete(want(PARENT, "1", "core-a"), t0)
            .unwrap(),
    );
    assert!(
        !h.reenable_discord_deletes(BOT.into(), PARENT.into(), t0 + SEC)
            .unwrap()
    );
    assert_eq!(
        h.discord_delete_attempts(PARENT.into()).unwrap()[0].state,
        DiscordDeleteAttemptState::Reserved
    );
    h.settle_discord_delete(id, DiscordDeleteResult::Unknown, t0 + 2 * SEC)
        .unwrap();
    assert_eq!(pause_of(&h), Some(DiscordDeletePause::OutcomeUnknown));
}
