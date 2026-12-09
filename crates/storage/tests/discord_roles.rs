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
    // While they hold the role what they write stays quiet; the period ends when it is taken away
    // and confirmed.
    let outcome = h
        .commit_discord_page(page(PARENT, &[("1005", "5")], "1005"))
        .unwrap();
    assert_eq!((outcome.inserted, outcome.held_back), (0, 1));
    let take = reserved(
        h.reserve_discord_role(want("5", false, "core-a"), 1_060_000)
            .unwrap(),
    );
    h.settle_discord_role(take, DiscordRoleResult::Applied, 1_061_000)
        .unwrap();
    let outcome = h
        .commit_discord_page(page(PARENT, &[("1006", "5")], "1006"))
        .unwrap();
    assert_eq!((outcome.inserted, outcome.held_back), (1, 0));
    assert!(
        !pending(&h).contains(&(PARENT.to_owned(), "1003".to_owned())),
        "what was held back does not come back as new"
    );
}

#[test]
fn a_not_applied_reservation_does_not_reopen_a_rule_closed_quiet_period() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    start(&h, PARENT);

    let attempt = reserved(
        h.reserve_discord_role(want("5", true, "core-a"), 1_000_000)
            .unwrap(),
    );
    assert_eq!(
        h.apply_discord_quiet_rules(PARENT.into(), vec![], 1_000_001)
            .unwrap(),
        1
    );
    h.settle_discord_role(attempt, DiscordRoleResult::NotApplied, 1_000_002)
        .unwrap();
    h.apply_discord_quiet_rules(PARENT.into(), vec![ROLE.into()], 1_000_003)
        .unwrap();

    let outcome = h
        .commit_discord_page(page(PARENT, &[("1003", "5")], "1003"))
        .unwrap();
    assert_eq!(
        (outcome.inserted, outcome.held_back),
        (1, 0),
        "the failed role change does not suppress a new notice when the rule returns"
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

const T0: i64 = 1_800_000_000_000;

/// The ID Discord would give a message written at `ms` (milliseconds since the Unix epoch).
/// The time inside an ID made by [`id_at`].
fn ms_of(id: &str) -> i64 {
    i64::try_from(id.parse::<u64>().unwrap() >> 22).unwrap() + 1_420_070_400_000
}

fn id_at(ms: i64) -> String {
    (((ms - 1_420_070_400_000) as u64) << 22).to_string()
}

fn notices_at(channel: &str, writes: &[(i64, &str)]) -> DiscordPageCommit {
    let mut notices: Vec<DiscordNoticeInput> = writes
        .iter()
        .map(|(ms, author)| notice(&id_at(*ms), author))
        .collect();
    notices.sort_by_key(|n| n.message_id.parse::<u64>().unwrap());
    let upper = notices.last().unwrap().message_id.clone();
    DiscordPageCommit {
        channel_id: channel.into(),
        destination_thread_id: THREAD.into(),
        generation: 1,
        policy: 1,
        notices,
        progress: DiscordPageProgress::Complete { upper },
        undecided: false,
    }
}

fn ids(h: &StorageHandle) -> Vec<String> {
    pending(h).into_iter().map(|(_, id)| id).collect()
}

// Given: a person given the role at T0 and released at T0+60.5 s, whose posts were not scanned
//        until after the release
// When: the page that holds their posts from before, during and after is committed
// Then: only what they wrote while they were quiet is held back (no row, no count, no wake);
//       what they wrote before the reservation or after the release is noticed, and so is what
//       anybody else wrote meanwhile
#[test]
fn what_was_written_while_a_person_was_quiet_is_never_noticed_however_late_it_is_scanned() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    start(&h, PARENT);
    let give = reserved(
        h.reserve_discord_role(want("5", true, "core-a"), T0)
            .unwrap(),
    );
    h.settle_discord_role(give, DiscordRoleResult::Applied, T0 + 200)
        .unwrap();
    let take = reserved(
        h.reserve_discord_role(want("5", false, "core-a"), T0 + 60 * SEC)
            .unwrap(),
    );
    h.settle_discord_role(take, DiscordRoleResult::Applied, T0 + 60 * SEC + 500)
        .unwrap();

    let outcome = h
        .commit_discord_page(notices_at(
            PARENT,
            &[
                (T0 - 10 * SEC, "5"),
                (T0 + 30 * SEC, "5"),
                (T0 + 30 * SEC + 1, "6"),
                (T0 + 59 * SEC, "5"),
                (T0 + 70 * SEC, "5"),
            ],
        ))
        .unwrap();
    assert_eq!((outcome.inserted, outcome.held_back), (3, 2));
    let found = ids(&h);
    for (ms, noticed) in [
        (T0 - 10 * SEC, true),
        (T0 + 30 * SEC, false),
        (T0 + 30 * SEC + 1, true),
        (T0 + 59 * SEC, false),
        (T0 + 70 * SEC, true),
    ] {
        assert_eq!(found.contains(&id_at(ms)), noticed, "{ms}");
    }
    assert_eq!(
        h.discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .pending,
        3
    );
}

// Given: a role given and not applied (Discord refused), and one whose outcome the owner looked at
// When: the person's posts from the reservation are scanned later
// Then: a refusal leaves no quiet period (the role never took effect), while an unknown outcome the
//       owner has looked at covers the posts up to the lifting and not after it
#[test]
fn a_refusal_makes_no_quiet_period_and_an_unknown_outcome_ends_when_the_owner_looks() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    start(&h, PARENT);
    let refused = reserved(
        h.reserve_discord_role(want("5", true, "core-a"), T0)
            .unwrap(),
    );
    h.settle_discord_role(refused, DiscordRoleResult::NotApplied, T0 + 100)
        .unwrap();
    let outcome = h
        .commit_discord_page(notices_at(PARENT, &[(T0 + 10 * SEC, "5")]))
        .unwrap();
    assert_eq!((outcome.inserted, outcome.held_back), (1, 0));

    let unknown = reserved(
        h.reserve_discord_role(want("6", true, "core-a"), T0 + 60 * SEC)
            .unwrap(),
    );
    h.settle_discord_role(unknown, DiscordRoleResult::Unknown, T0 + 60 * SEC + 100)
        .unwrap();
    assert!(
        h.reenable_discord_roles(BOT.into(), GUILD.into(), T0 + 200 * SEC)
            .unwrap()
    );
    let outcome = h
        .commit_discord_page(notices_at(
            PARENT,
            &[(T0 + 100 * SEC, "6"), (T0 + 300 * SEC, "6")],
        ))
        .unwrap();
    assert_eq!((outcome.inserted, outcome.held_back), (1, 1));
    assert!(ids(&h).contains(&id_at(T0 + 300 * SEC)));
}

// Given: a person given the role, whose role somebody else then took away
// When: a look at them shows what they hold, first with the role and then without it, and also while
//       a change for them is under way
// Then: only a look without the role, with no change under way, ends the quiet period (at the look),
//       so posts after it are noticed and those before it are not
#[test]
fn a_look_that_shows_the_role_gone_ends_the_period_and_a_change_under_way_blocks_it() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    start(&h, PARENT);
    let give = reserved(
        h.reserve_discord_role(want("5", true, "core-a"), T0)
            .unwrap(),
    );
    h.settle_discord_role(give, DiscordRoleResult::Applied, T0 + 200)
        .unwrap();
    let still = |roles: &[&str]| {
        vec![(
            "5".to_owned(),
            roles.iter().map(|r| (*r).to_owned()).collect::<Vec<_>>(),
        )]
    };
    assert_eq!(
        h.observe_discord_members(PARENT.into(), look(still(&[ROLE, "30"]), T0 + 10 * SEC))
            .unwrap(),
        0,
        "they still hold it"
    );
    // A change for them is under way: what a look saw may be older than it.
    let take = reserved(
        h.reserve_discord_role(want("5", false, "core-a"), T0 + 60 * SEC)
            .unwrap(),
    );
    assert_eq!(
        h.observe_discord_members(PARENT.into(), look(still(&["30"]), T0 + 61 * SEC))
            .unwrap(),
        0
    );
    h.settle_discord_role(take, DiscordRoleResult::NotApplied, T0 + 62 * SEC)
        .unwrap();
    assert_eq!(
        h.observe_discord_members(PARENT.into(), look(still(&["30"]), T0 + 100 * SEC))
            .unwrap(),
        1
    );
    let outcome = h
        .commit_discord_page(notices_at(
            PARENT,
            &[(T0 + 90 * SEC, "5"), (T0 + 110 * SEC, "5")],
        ))
        .unwrap();
    assert_eq!((outcome.inserted, outcome.held_back), (1, 1));
    assert!(ids(&h).contains(&id_at(T0 + 110 * SEC)));
}

fn discovery(thread: &str, creator: &str, starter: Option<&str>) -> DiscordThreadFinding {
    DiscordThreadFinding {
        thread_id: thread.into(),
        notice: Some(DiscordThreadNotice {
            title: format!("Talk {thread}"),
            creator_role: None,
            source_ref: "dref2.source".into(),
            thread_ref: format!("dref2.thread{thread}"),
        }),
        creator: Some(creator.into()),
        starter: starter.map(Into::into),
        created_ms: Some(ms_of(thread)),
    }
}

fn found(
    h: &StorageHandle,
    channel: &str,
    destination: &str,
    findings: Vec<DiscordThreadFinding>,
) -> DiscordThreadsOutcome {
    h.commit_discord_threads(DiscordThreadsCommit {
        channel_id: channel.into(),
        destination_thread_id: destination.into(),
        generation: 1,
        policy: 1,
        findings,
    })
    .unwrap()
}

fn begin_in(h: &StorageHandle, channel: &str, destination: &str) {
    h.commit_discord_page(DiscordPageCommit {
        channel_id: channel.into(),
        destination_thread_id: destination.into(),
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
    h.begin_discord_thread_discovery(channel.into(), destination.into(), 1, 1, 5)
        .unwrap();
}

fn announced_in(h: &StorageHandle, channel: &str, destination: &str) -> Vec<String> {
    h.pending_discord_notices(
        destination.into(),
        vec![DiscordSourceEpoch {
            channel_id: channel.into(),
            generation: 1,
            policy: 1,
        }],
        100,
    )
    .unwrap()
    .notices
    .into_iter()
    .filter_map(|n| n.title)
    .collect()
}

// Given: announcements of threads pending in two intakes of two projects, one made by the person
//        and one started from the person's message (by somebody else), and an unrelated one
// When: a role change for the person is reserved with both channels under it
// Then: both announcements are retired at the reservation, in the intake that asked and in the
//       other, and the unrelated one stays; an announcement committed meanwhile, or after the
//       release, for a thread made or started within the quiet period is recorded as judged and
//       never announced, while one made after it is
#[test]
fn a_thread_the_person_made_or_started_is_held_with_them_in_every_intake() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    begin_in(&h, PARENT, THREAD);
    begin_in(&h, "201", "thread-other");
    let (made, started, other) = (
        id_at(T0 - 20 * SEC),
        id_at(T0 - 19 * SEC),
        id_at(T0 - 18 * SEC),
    );
    found(
        &h,
        PARENT,
        THREAD,
        vec![
            discovery(&made, "5", None),
            discovery(&started, "7", Some("5")),
            discovery(&other, "8", Some("9")),
        ],
    );
    found(
        &h,
        "201",
        "thread-other",
        vec![discovery(&started, "7", Some("5"))],
    );
    assert_eq!(announced_in(&h, PARENT, THREAD).len(), 3);
    assert_eq!(announced_in(&h, "201", "thread-other").len(), 1);

    let mut change = want("5", true, "core-a");
    change.quiet_channels = vec![PARENT.into(), "201".into()];
    let give = reserved(h.reserve_discord_role(change, T0).unwrap());
    assert_eq!(
        announced_in(&h, PARENT, THREAD),
        [format!("Talk {other}")],
        "the one the person made and the one started from their message are retired"
    );
    assert!(announced_in(&h, "201", "thread-other").is_empty());

    // Made while the change is under way, and made during the quiet period after it.
    let (during, later, after) = (
        id_at(T0 + 10 * SEC),
        id_at(T0 + 20 * SEC),
        id_at(T0 + 100 * SEC),
    );
    found(&h, PARENT, THREAD, vec![discovery(&during, "5", None)]);
    h.settle_discord_role(give, DiscordRoleResult::Applied, T0 + 200)
        .unwrap();
    let take = reserved(
        h.reserve_discord_role(
            {
                let mut take = want("5", false, "core-a");
                take.quiet_channels = vec![PARENT.into(), "201".into()];
                take
            },
            T0 + 60 * SEC,
        )
        .unwrap(),
    );
    h.settle_discord_role(take, DiscordRoleResult::Applied, T0 + 61 * SEC)
        .unwrap();
    let outcome = found(
        &h,
        PARENT,
        THREAD,
        vec![
            discovery(&later, "7", Some("5")),
            discovery(&after, "7", Some("5")),
        ],
    );
    assert_eq!((outcome.announced, outcome.recorded_quiet), (1, 1));
    assert_eq!(
        announced_in(&h, PARENT, THREAD),
        [format!("Talk {other}"), format!("Talk {after}")]
    );
}

// Given: an announcement that was claimed before a change for the person who made it was reserved
//        (the reservation retires only what it saw, so the claim is what is left)
// When: the delivery lists, counts and adopts
// Then: it is neither listed, counted nor adopted for the creator, nor for the starter, while the
//       change is under way
#[test]
fn a_claimed_announcement_is_not_listed_counted_or_adopted_for_its_creator_or_starter() {
    for (creator, starter) in [("5", None), ("7", Some("5"))] {
        let db = Db::new();
        let storage = db.open();
        let h = storage.handle();
        begin_in(&h, PARENT, THREAD);
        let thread = id_at(T0 - 5 * SEC);
        found(
            &h,
            PARENT,
            THREAD,
            vec![discovery(&thread, creator, starter)],
        );
        assert_eq!(announced_in(&h, PARENT, THREAD).len(), 1);
        let mut late = want("5", true, "core-a");
        late.quiet_channels = Vec::new();
        let id = reserved(h.reserve_discord_role(late, T0).unwrap());
        {
            let conn = rusqlite::Connection::open(&db.config.db_path).unwrap();
            conn.execute(
                "INSERT INTO discord_role_attempt_channels(attempt_id,channel_id) VALUES (?1,?2)",
                rusqlite::params![id, PARENT],
            )
            .unwrap();
        }
        assert!(announced_in(&h, PARENT, THREAD).is_empty(), "{creator}");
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
}

/// A look at people that began one second before `now`.
fn look(members: Vec<(String, Vec<String>)>, now: i64) -> DiscordRoleObservation {
    DiscordRoleObservation {
        members,
        since_ms: now - SEC,
        now_ms: now,
    }
}
