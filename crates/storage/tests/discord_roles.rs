//! The role ledger (ADR 0049 §4; DC-9, DC-10): one attempt per bot and guild in a window of 60
//! seconds whatever the direction, the parent or the project, one request per member and role, the
//! stop that only the owner lifts, and the hold on a member's notices from the reservation to the
//! result, across a restart. The clock is a number the test passes in.

use storage::discord_notice::*;
use storage::discord_role::*;
use storage::{Storage, StorageConfig, StorageHandle};

const BOT: &str = "300";
const GUILD: &str = "100";
const PARENT: &str = "200";
const OTHER_PARENT: &str = "210";
const ROLE: &str = "20";
const THREAD: &str = "thread-intake";
const SEC: i64 = 1_000;

struct Db {
    _dir: tempfile::TempDir,
    config: StorageConfig,
}

impl Db {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("roles.db"),
            ..Default::default()
        };
        Self { _dir: dir, config }
    }
    fn open(&self) -> Storage {
        Storage::open(self.config.clone()).unwrap()
    }
}

fn want(member: &str, assigned: bool, core: &str) -> DiscordRoleReservation {
    DiscordRoleReservation {
        bot_user_id: BOT.into(),
        guild_id: GUILD.into(),
        member_id: member.into(),
        role_id: ROLE.into(),
        assigned,
        channel_id: PARENT.into(),
        generation: 1,
        policy: 1,
        call_id: format!("call-{member}-{assigned}"),
        core_epoch: core.into(),
        quiet_channels: vec![PARENT.into()],
    }
}

fn reserved(outcome: DiscordRoleReserve) -> i64 {
    match outcome {
        DiscordRoleReserve::Reserved { attempt_id } => attempt_id,
        other => panic!("expected a reservation, got {other:?}"),
    }
}

fn pause_of(h: &StorageHandle) -> Option<DiscordRolePause> {
    h.discord_role_pause(BOT.into(), GUILD.into()).unwrap()
}

// Given: one guild with two parent channels, and a clock the test moves
// When: role changes are attempted in either direction through either parent, whatever became of
//       the first
// Then: the second attempt within 60 seconds is refused and records nothing; it is allowed exactly
//       when the first has aged out, and another bot or another guild has a budget of its own
#[test]
fn one_attempt_per_window_for_the_guild_whatever_the_direction_and_the_parent() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    let t0 = 1_000_000;
    let first = reserved(
        h.reserve_discord_role(want("5", true, "core-a"), t0)
            .unwrap(),
    );
    h.settle_discord_role(first, DiscordRoleResult::NotApplied, t0)
        .unwrap();
    let mut other_parent = want("6", false, "core-a");
    other_parent.channel_id = OTHER_PARENT.into();
    for at in [t0, t0 + 59 * SEC, t0 + 60 * SEC - 1] {
        assert_eq!(
            h.reserve_discord_role(other_parent.clone(), at).unwrap(),
            DiscordRoleReserve::BudgetExhausted,
            "a refused attempt at {at}"
        );
    }
    assert_eq!(h.discord_role_attempts(GUILD.into()).unwrap().len(), 1);
    let second = reserved(
        h.reserve_discord_role(other_parent.clone(), t0 + 60 * SEC)
            .unwrap(),
    );
    h.settle_discord_role(second, DiscordRoleResult::Applied, t0 + 60 * SEC)
        .unwrap();
    // A bot of its own, or a guild of its own, has its own budget.
    let mut other_bot = want("7", true, "core-a");
    other_bot.bot_user_id = "301".into();
    reserved(h.reserve_discord_role(other_bot, t0 + 60 * SEC).unwrap());
    let mut other_guild = want("8", true, "core-a");
    other_guild.guild_id = "101".into();
    reserved(h.reserve_discord_role(other_guild, t0 + 60 * SEC).unwrap());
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
            h.reserve_discord_role(want("5", true, "core-a"), t0)
                .unwrap(),
        );
        h.settle_discord_role(id, DiscordRoleResult::Applied, t0)
            .unwrap();
        storage.close();
    }
    let storage = db.open();
    let h = storage.handle();
    let mut changed = want("6", true, "core-b");
    changed.generation = 9;
    changed.policy = 9;
    assert_eq!(
        h.reserve_discord_role(changed, t0 + SEC).unwrap(),
        DiscordRoleReserve::BudgetExhausted
    );
}

// Given: a request under way for a member and role
// When: another call, through another parent or bot, asks for the same member and role
// Then: it is refused as busy; once the first has a certain result the member is free again
#[test]
fn one_member_and_role_has_one_request_at_a_time() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    let t0 = 1_000_000;
    let first = reserved(
        h.reserve_discord_role(want("5", true, "core-a"), t0)
            .unwrap(),
    );
    let mut other_bot = want("5", false, "core-a");
    other_bot.bot_user_id = "301".into();
    assert_eq!(
        h.reserve_discord_role(other_bot.clone(), t0 + SEC).unwrap(),
        DiscordRoleReserve::Busy
    );
    h.settle_discord_role(first, DiscordRoleResult::NotApplied, t0 + SEC)
        .unwrap();
    reserved(h.reserve_discord_role(other_bot, t0 + SEC).unwrap());
}

// Given: attempts that ended in each way
// When: the owner lifts the stop of a result that could not be confirmed
// Then: a refusal of Discord (403, 401) and an unknown outcome each stop the bot in the guild until the
//       owner lifts it; the lifting closes an unknown attempt as looked at, which frees its member and
//       role; nothing is applied or reversed; another bot's stop is its own
#[test]
fn an_unknown_outcome_and_a_refusal_stop_the_guild_until_the_owner_lifts_it() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    let t0 = 1_000_000;
    let id = reserved(
        h.reserve_discord_role(want("5", true, "core-a"), t0)
            .unwrap(),
    );
    h.settle_discord_role(id, DiscordRoleResult::Unknown, t0)
        .unwrap();
    assert_eq!(pause_of(&h), Some(DiscordRolePause::OutcomeUnknown));
    assert_eq!(
        h.reserve_discord_role(want("6", true, "core-a"), t0 + 3600 * SEC)
            .unwrap(),
        DiscordRoleReserve::Paused(DiscordRolePause::OutcomeUnknown),
        "a stop does not age out"
    );
    // The same member and role stay taken while the outcome is unknown.
    assert!(
        h.discord_role_pause("301".into(), GUILD.into())
            .unwrap()
            .is_none()
    );
    assert!(
        h.reenable_discord_roles(BOT.into(), GUILD.into(), t0 + 7200 * SEC)
            .unwrap()
    );
    assert_eq!(pause_of(&h), None);
    assert_eq!(
        h.discord_role_attempts(GUILD.into()).unwrap()[0].state,
        DiscordRoleAttemptState::Reconciled
    );
    let again = reserved(
        h.reserve_discord_role(want("5", false, "core-a"), t0 + 7200 * SEC)
            .unwrap(),
    );
    h.settle_discord_role(
        again,
        DiscordRoleResult::NotAppliedPaused(DiscordRolePause::Forbidden),
        t0 + 7200 * SEC,
    )
    .unwrap();
    assert_eq!(pause_of(&h), Some(DiscordRolePause::Forbidden));
    assert!(
        !h.reenable_discord_roles("301".into(), GUILD.into(), t0 + 7201 * SEC)
            .unwrap()
    );
    assert_eq!(pause_of(&h), Some(DiscordRolePause::Forbidden));
}

// Given: a reservation of a core that went away
// When: another core reserves, or starts
// Then: the reservation is of unknown outcome and the guild is stopped; the member stays held
#[test]
fn a_reservation_a_dead_core_left_is_unknown_and_stops_the_guild() {
    let db = Db::new();
    let t0 = 1_000_000;
    {
        let storage = db.open();
        let h = storage.handle();
        reserved(
            h.reserve_discord_role(want("5", true, "core-a"), t0)
                .unwrap(),
        );
        storage.close();
    }
    let storage = db.open();
    let h = storage.handle();
    assert_eq!(
        h.settle_orphaned_discord_roles("core-b".into(), t0 + SEC)
            .unwrap(),
        1
    );
    assert_eq!(pause_of(&h), Some(DiscordRolePause::OutcomeUnknown));
    assert_eq!(
        h.discord_role_quiet_members(PARENT.into()).unwrap(),
        vec!["5".to_owned()],
        "what may have been changed is held until the owner looks"
    );
}

fn notice(id: &str, author: &str) -> DiscordNoticeInput {
    DiscordNoticeInput {
        message_id: id.into(),
        author: Some(author.into()),
        standing: DiscordNoticeStanding::General,
        direct_mention: false,
    }
}

fn page(channel: &str, ids: &[(&str, &str)], upper: &str) -> DiscordPageCommit {
    DiscordPageCommit {
        channel_id: channel.into(),
        destination_thread_id: THREAD.into(),
        generation: 1,
        policy: 1,
        notices: ids.iter().map(|(id, author)| notice(id, author)).collect(),
        progress: DiscordPageProgress::Complete {
            upper: upper.into(),
        },
        undecided: false,
    }
}

fn start(h: &StorageHandle, channel: &str) {
    h.commit_discord_page(DiscordPageCommit {
        channel_id: channel.into(),
        destination_thread_id: THREAD.into(),
        generation: 1,
        policy: 1,
        notices: Vec::new(),
        progress: DiscordPageProgress::Baseline {
            latest: Some("1000".into()),
            recovered_floor: 0,
        },
        undecided: false,
    })
    .unwrap();
}

fn current() -> Vec<DiscordSourceEpoch> {
    [PARENT, OTHER_PARENT]
        .iter()
        .map(|channel| DiscordSourceEpoch {
            channel_id: (*channel).into(),
            generation: 1,
            policy: 1,
        })
        .collect()
}

fn pending(h: &StorageHandle) -> Vec<(String, String)> {
    h.pending_discord_notices(THREAD.into(), current(), 100)
        .unwrap()
        .notices
        .into_iter()
        .map(|n| (n.channel_id, n.message_id))
        .collect()
}

// Given: pending notices of two members in two parents, and a role change for one member reserved
//        under a rule that only the first parent has
// When: the reservation is made, pages are committed meanwhile, and the result becomes known
// Then: the member's pending notices of the first parent are retired at the reservation, whatever
//       the same member wrote in the second parent and whatever others wrote stays, their
//       notices committed meanwhile are held back (no row, no count, no wake), and once the result
//       is certain the member is noticed again, though nothing held back comes back
#[test]
fn a_reservation_holds_back_the_members_notices_of_the_connections_with_a_rule_for_the_role() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    start(&h, PARENT);
    start(&h, OTHER_PARENT);
    h.commit_discord_page(page(PARENT, &[("1001", "5"), ("1002", "6")], "1002"))
        .unwrap();
    h.commit_discord_page(page(OTHER_PARENT, &[("1101", "5")], "1101"))
        .unwrap();
    assert_eq!(pending(&h).len(), 3);

    let id = reserved(
        h.reserve_discord_role(want("5", true, "core-a"), 1_000_000)
            .unwrap(),
    );
    assert_eq!(
        pending(&h),
        vec![
            (PARENT.to_owned(), "1002".to_owned()),
            (OTHER_PARENT.to_owned(), "1101".to_owned())
        ],
        "the member's pending notice is gone where the rule is, and only there"
    );
    let outcome = h
        .commit_discord_page(page(PARENT, &[("1003", "5"), ("1004", "6")], "1004"))
        .unwrap();
    assert_eq!((outcome.inserted, outcome.held_back), (1, 1));
    let outcome = h
        .commit_discord_page(page(OTHER_PARENT, &[("1102", "5")], "1102"))
        .unwrap();
    assert_eq!(
        (outcome.inserted, outcome.held_back),
        (1, 0),
        "a connection without a rule for the role is not held"
    );
    let state = h.discord_delivery_state(THREAD.into()).unwrap().unwrap();
    assert_eq!(state.pending, 4, "the held member is not counted");

    h.settle_discord_role(id, DiscordRoleResult::Applied, 1_000_000)
        .unwrap();
    let outcome = h
        .commit_discord_page(page(PARENT, &[("1005", "5")], "1005"))
        .unwrap();
    assert_eq!((outcome.inserted, outcome.held_back), (1, 0));
    assert!(
        !pending(&h).contains(&(PARENT.to_owned(), "1003".to_owned())),
        "what was held back does not come back as new"
    );
}

// Given: a notice that was claimed before a role change for its author was reserved by another
//        path (the rows were written without the author's retirement, as a page that raced it would)
// When: the delivery looks at the pending notices, counts them and asks for wakes
// Then: it is neither listed, counted nor woken for while the change is under way
#[test]
fn a_pending_notice_is_not_listed_counted_or_woken_for_while_a_change_for_its_author_is_under_way()
{
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    start(&h, PARENT);
    h.commit_discord_page(page(PARENT, &[("1001", "5")], "1001"))
        .unwrap();
    let claimed = h
        .pending_discord_notices(THREAD.into(), current(), 100)
        .unwrap()
        .notices;
    assert_eq!(claimed.len(), 1);
    // A reservation arrives after the notice was claimed. The retirement is skipped here on
    // purpose: the adoption has to say no by itself.
    let mut late = want("5", true, "core-a");
    late.quiet_channels = Vec::new();
    let id = reserved(h.reserve_discord_role(late, 1_000_000).unwrap());
    {
        let conn = rusqlite::Connection::open(&db.config.db_path).unwrap();
        conn.execute(
            "INSERT INTO discord_role_attempt_channels(attempt_id,channel_id) VALUES (?1,?2)",
            rusqlite::params![id, PARENT],
        )
        .unwrap();
    }
    assert!(pending(&h).is_empty());
    assert_eq!(
        h.discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .pending,
        0
    );
    assert!(
        h.pending_discord_destinations(String::new())
            .unwrap()
            .is_empty()
    );
}
