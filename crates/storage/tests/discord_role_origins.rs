//! What a quiet period of the role ledger covers beyond a person's own posts (ADR 0049 §4, DC-2):
//! the time a thread was created (not the time inside its ID), the posts of other people in a
//! thread of a quiet creator or starter, what a look at a person is allowed to end, and that a
//! look is written in the transaction of what was judged with it. The clock is a number the test
//! passes in; IDs and timestamps are made from different values on purpose.

use storage::discord_notice::*;
use storage::discord_role::*;
use storage::{Storage, StorageConfig, StorageHandle};

const BOT: &str = "300";
const GUILD: &str = "100";
const PARENT: &str = "200";
const OTHER_PARENT: &str = "210";
const ROLE: &str = "20";
const THREAD: &str = "thread-intake";
const OTHER_THREAD: &str = "thread-other";
const SEC: i64 = 1_000;
const T0: i64 = 1_800_000_000_000;

struct Db {
    _dir: tempfile::TempDir,
    config: StorageConfig,
}

impl Db {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("origins.db"),
            ..Default::default()
        };
        Self { _dir: dir, config }
    }
    fn open(&self) -> Storage {
        Storage::open(self.config.clone()).unwrap()
    }
}

fn id_at(ms: i64) -> String {
    (((ms - 1_420_070_400_000) as u64) << 22).to_string()
}

fn want(member: &str, assigned: bool, call: &str, channels: &[&str]) -> DiscordRoleReservation {
    DiscordRoleReservation {
        bot_user_id: BOT.into(),
        guild_id: GUILD.into(),
        member_id: member.into(),
        role_id: ROLE.into(),
        assigned,
        channel_id: PARENT.into(),
        generation: 1,
        policy: 1,
        call_id: call.into(),
        core_epoch: "core-a".into(),
        quiet_channels: channels.iter().map(|c| (*c).to_owned()).collect(),
    }
}

fn reserved(outcome: DiscordRoleReserve) -> i64 {
    match outcome {
        DiscordRoleReserve::Reserved { attempt_id } => attempt_id,
        other => panic!("expected a reservation, got {other:?}"),
    }
}

fn begin(h: &StorageHandle, channel: &str, destination: &str) {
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

/// A person given the role at `T0` and released, confirmed, at `T0 + 61 s`: the period is
/// `[T0, T0 + 61 s]`.
fn quiet_period(h: &StorageHandle, member: &str, channels: &[&str]) {
    let give = reserved(
        h.reserve_discord_role(want(member, true, "give", channels), T0)
            .unwrap(),
    );
    h.settle_discord_role(give, DiscordRoleResult::Applied, T0 + 200)
        .unwrap();
    let take = reserved(
        h.reserve_discord_role(want(member, false, "take", channels), T0 + 61 * SEC)
            .unwrap(),
    );
    h.settle_discord_role(take, DiscordRoleResult::Applied, T0 + 61 * SEC)
        .unwrap();
}

fn finding(
    thread: &str,
    creator: &str,
    starter: Option<&str>,
    created_ms: Option<i64>,
) -> DiscordThreadFinding {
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
        created_ms,
    }
}

fn found(
    h: &StorageHandle,
    channel: &str,
    destination: &str,
    findings: Vec<DiscordThreadFinding>,
    observation: DiscordRoleObservation,
) -> DiscordThreadsOutcome {
    h.commit_discord_threads_observing(
        DiscordThreadsCommit {
            channel_id: channel.into(),
            destination_thread_id: destination.into(),
            generation: 1,
            policy: 1,
            findings,
        },
        observation,
    )
    .unwrap()
}

fn plain(h: &StorageHandle, findings: Vec<DiscordThreadFinding>) -> DiscordThreadsOutcome {
    found(
        h,
        PARENT,
        THREAD,
        findings,
        DiscordRoleObservation::default(),
    )
}

fn titles(h: &StorageHandle, channel: &str, destination: &str) -> Vec<String> {
    let mut titles: Vec<String> = h
        .pending_discord_notices(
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
        .collect();
    titles.sort();
    titles
}

fn look(members: &[(&str, &[&str])], since_ms: i64, now_ms: i64) -> DiscordRoleObservation {
    DiscordRoleObservation {
        members: members
            .iter()
            .map(|(member, roles)| {
                (
                    (*member).to_owned(),
                    roles.iter().map(|r| (*r).to_owned()).collect(),
                )
            })
            .collect(),
        since_ms,
        now_ms,
    }
}

// Given: a creator and a starter who were each kept quiet in [T0, T0+61 s], and threads whose IDs and
//        creation times are made from different values
// When: the threads are committed after the release
// Then: what counts is the creation time: a thread created inside the period (or at its last
//       millisecond) is never announced, one created a millisecond later is, whatever time its ID
//       carries; a thread whose creation cannot be told is quiet while either person ever had a
//       period and announced when neither did
#[test]
fn a_thread_is_judged_by_its_creation_time_and_not_by_the_time_inside_its_id() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    begin(&h, PARENT, THREAD);
    quiet_period(&h, "5", &[PARENT]);
    let end = T0 + 61 * SEC;
    // A thread started from an older message keeps that message's ID: this one is older than the period
    // and was created in it; a creator or a starter, each alone, is enough.
    let outcome = plain(
        &h,
        vec![
            finding(&id_at(T0 - 30 * SEC), "5", None, Some(T0 + 20 * SEC)),
            finding(&id_at(T0 - 29 * SEC), "7", Some("5"), Some(T0 + 20 * SEC)),
            finding(&id_at(T0 - 28 * SEC), "7", Some("5"), Some(end)),
            // The ID is inside the period, the creation after it: it is a new thread.
            finding(&id_at(T0 + 10 * SEC), "7", Some("5"), Some(end + 1)),
            // Created after the release, from a message of before it.
            finding(&id_at(T0 - 27 * SEC), "5", None, Some(end + 5 * SEC)),
            // Nobody quiet made these: whatever the time, they are announced.
            finding(&id_at(T0 + 12 * SEC), "8", Some("9"), Some(T0 + 12 * SEC)),
            finding(&id_at(T0 + 13 * SEC), "8", Some("9"), None),
            // A creation time that cannot be told, of a person who was quiet once.
            finding(&id_at(T0 + 14 * SEC), "5", None, None),
            finding(&id_at(T0 + 15 * SEC), "7", Some("5"), None),
        ],
    );
    assert_eq!((outcome.announced, outcome.recorded_quiet), (4, 5));
    assert_eq!(titles(&h, PARENT, THREAD), {
        let mut expected = vec![
            format!("Talk {}", id_at(T0 + 10 * SEC)),
            format!("Talk {}", id_at(T0 - 27 * SEC)),
            format!("Talk {}", id_at(T0 + 12 * SEC)),
            format!("Talk {}", id_at(T0 + 13 * SEC)),
        ];
        expected.sort();
        expected
    });
}

// Given: a person given the role and released by hand on Discord (no attempt of the ledger took it
//        away), and the host's look at their roles shown, with the role gone, by a scan of threads
// When: the threads of that scan are committed with the look, and later ones without
// Then: the period ends at the look: the thread the look came with is inside it and stays quiet, one
//       created after is announced; nothing is closed by a look that did not come with a commit
#[test]
fn a_look_committed_with_the_threads_ends_the_period_and_the_next_thread_is_announced() {
    for (creator, starter) in [("5", None), ("7", Some("5"))] {
        let db = Db::new();
        let storage = db.open();
        let h = storage.handle();
        begin(&h, PARENT, THREAD);
        let give = reserved(
            h.reserve_discord_role(want("5", true, "give", &[PARENT]), T0)
                .unwrap(),
        );
        h.settle_discord_role(give, DiscordRoleResult::Applied, T0 + 200)
            .unwrap();
        let now = T0 + 300 * SEC;
        // The first thread is made while the period is open and shown with the look.
        let first = found(
            &h,
            PARENT,
            THREAD,
            vec![finding(
                &id_at(T0 + 100 * SEC),
                creator,
                starter,
                Some(T0 + 100 * SEC),
            )],
            look(&[("5", &[]), ("7", &["30"])], T0 + 250 * SEC, now),
        );
        assert_eq!((first.announced, first.recorded_quiet), (0, 1), "{creator}");
        let second = plain(
            &h,
            vec![finding(
                &id_at(now + 10 * SEC),
                creator,
                starter,
                Some(now + 10 * SEC),
            )],
        );
        assert_eq!(
            (second.announced, second.recorded_quiet),
            (1, 0),
            "{creator}"
        );
    }
}

// Given: a person kept quiet and a look at them that shows no role, in each of the ways that must not
//        be believed or must be
// When: the look is applied
// Then: it ends the period only when it showed the person without the role, with no change for them
//       reserved, of unknown outcome, or reserved or settled since the look began; a person the look
//       did not name, one who still holds the role, and an empty list of members change nothing; an
//       empty list of roles of a member that was looked up does end it
#[test]
fn a_look_ends_a_period_only_when_nothing_could_have_changed_since_it_began() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    begin(&h, PARENT, THREAD);
    let give = reserved(
        h.reserve_discord_role(want("5", true, "give", &[PARENT]), T0)
            .unwrap(),
    );
    h.settle_discord_role(give, DiscordRoleResult::Applied, T0 + 200)
        .unwrap();
    let observe = |observation| {
        h.observe_discord_members(PARENT.into(), observation)
            .unwrap()
    };
    // Not named, still held, nothing looked up.
    assert_eq!(
        observe(look(&[("6", &[])], T0 + 10 * SEC, T0 + 20 * SEC)),
        0
    );
    assert_eq!(
        observe(look(&[("5", &[ROLE])], T0 + 10 * SEC, T0 + 20 * SEC)),
        0
    );
    assert_eq!(observe(look(&[], T0 + 10 * SEC, T0 + 20 * SEC)), 0);
    // The attempt itself was settled at T0 + 200 ms: a look that began before it is older than it.
    assert_eq!(observe(look(&[("5", &[])], T0, T0 + 20 * SEC)), 0);
    // A second give after the first confirmed one (the first period stays open): a look that began
    // before it saw the person before it, and must not end the period it confirmed.
    let again = reserved(
        h.reserve_discord_role(want("5", true, "again", &[PARENT]), T0 + 60 * SEC)
            .unwrap(),
    );
    assert_eq!(
        observe(look(&[("5", &[])], T0 + 59 * SEC, T0 + 61 * SEC)),
        0,
        "reserved"
    );
    h.settle_discord_role(again, DiscordRoleResult::Applied, T0 + 62 * SEC)
        .unwrap();
    assert_eq!(
        observe(look(&[("5", &[])], T0 + 59 * SEC, T0 + 70 * SEC)),
        0,
        "re-given after the look began"
    );
    // An outcome nobody looked at: nothing is believed, however late the look.
    let unknown = reserved(
        h.reserve_discord_role(want("5", false, "unknown", &[PARENT]), T0 + 120 * SEC)
            .unwrap(),
    );
    h.settle_discord_role(unknown, DiscordRoleResult::Unknown, T0 + 121 * SEC)
        .unwrap();
    assert_eq!(
        observe(look(&[("5", &[])], T0 + 300 * SEC, T0 + 301 * SEC)),
        0,
        "unknown outcome"
    );
    // The owner looked at Discord and lifts the stop: nothing is under way any more, and a look that
    // began after it, with the member listed without the role (a lookup that answered with an empty list
    // of roles), ends the period.
    assert!(
        h.reenable_discord_roles(BOT.into(), GUILD.into(), T0 + 400 * SEC)
            .unwrap()
    );
    assert_eq!(
        observe(look(&[("5", &[])], T0 + 500 * SEC, T0 + 501 * SEC)),
        1
    );
    // A person who is given the role again is quiet again, and the empty list ends that one.
    let regive = reserved(
        h.reserve_discord_role(want("5", true, "regive", &[PARENT]), T0 + 600 * SEC)
            .unwrap(),
    );
    h.settle_discord_role(regive, DiscordRoleResult::Applied, T0 + 601 * SEC)
        .unwrap();
    assert_eq!(
        observe(look(&[("5", &[])], T0 + 700 * SEC, T0 + 701 * SEC)),
        1
    );
}

fn subscribe(h: &StorageHandle, channel: &str, destination: &str, thread: &str) {
    h.set_discord_thread_subscription(DiscordSubscriptionChange {
        channel_id: channel.into(),
        destination_thread_id: destination.into(),
        generation: 1,
        policy: 1,
        thread_id: thread.into(),
        subscribed: true,
        start: Some("1000".into()),
    })
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn page(
    channel: &str,
    destination: &str,
    thread: &str,
    writes: &[(i64, &str)],
    cursor_ms: i64,
    creator: &str,
    starter: Option<&str>,
) -> DiscordThreadPage {
    DiscordThreadPage {
        channel_id: channel.into(),
        destination_thread_id: destination.into(),
        generation: 1,
        policy: 1,
        thread_id: thread.into(),
        subscription: 1,
        thread_ref: format!("dref2.thread{thread}"),
        notices: writes
            .iter()
            .map(|(at, author)| DiscordThreadMessageNotice {
                message_id: id_at(*at),
                author: Some((*author).to_owned()),
                standing: DiscordNoticeStanding::General,
                direct_mention: false,
            })
            .collect(),
        cursor: id_at(cursor_ms),
        undecided: false,
        creator: Some(creator.into()),
        starter: starter.map(Into::into),
    }
}

fn pending_posts(h: &StorageHandle, channel: &str, destination: &str) -> Vec<String> {
    let mut ids: Vec<String> = h
        .pending_discord_notices(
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
        .filter(|n| n.kind == DiscordNoticeKind::Message)
        .map(|n| n.message_id)
        .collect();
    ids.sort();
    ids
}

// Given: a followed thread made by A (or started from a message of A), A kept quiet in [T0, T0+61 s],
//        and a third person B who wrote in it during and after the period, unscanned until after the
//        release, in a thread of A, in one of somebody else's, and in a thread of A in a parent that
//        has no rule for the role
// When: the page is committed
// Then: what B wrote while A was quiet is not noticed, whoever B is (the poster is not the creator);
//       what B wrote after is, B's posts in an unrelated thread, and in the parent without a rule,
//       are too
#[test]
fn a_third_persons_post_in_a_quiet_persons_thread_is_quiet_when_it_is_scanned_late() {
    for (creator, starter) in [("5", None), ("7", Some("5"))] {
        let db = Db::new();
        let storage = db.open();
        let h = storage.handle();
        begin(&h, PARENT, THREAD);
        begin(&h, OTHER_PARENT, OTHER_THREAD);
        for (channel, destination) in [(PARENT, THREAD), (OTHER_PARENT, OTHER_THREAD)] {
            subscribe(&h, channel, destination, "7001");
            subscribe(&h, channel, destination, "7002");
        }
        quiet_period(&h, "5", &[PARENT]);
        let (during, after) = (T0 + 20 * SEC, T0 + 100 * SEC);
        let a_thread = page(
            PARENT,
            THREAD,
            "7001",
            &[(during, "8"), (after, "8")],
            after,
            creator,
            starter,
        );
        let outcome = h.commit_discord_thread_page(a_thread).unwrap();
        assert_eq!((outcome.inserted, outcome.held_back), (1, 1), "{creator}");
        let unrelated = page(
            PARENT,
            THREAD,
            "7002",
            &[(during + 1, "8")],
            during + 1,
            "9",
            None,
        );
        assert_eq!(h.commit_discord_thread_page(unrelated).unwrap().inserted, 1);
        let no_rule = page(
            OTHER_PARENT,
            OTHER_THREAD,
            "7001",
            &[(during + 2, "8")],
            during + 2,
            creator,
            starter,
        );
        assert_eq!(h.commit_discord_thread_page(no_rule).unwrap().inserted, 1);
        assert_eq!(
            pending_posts(&h, PARENT, THREAD),
            [id_at(during + 1), id_at(after)]
        );
    }
}

// Given: posts of B pending in a thread of A, committed before a change for A was reserved, and in a
//        thread of somebody else; and a claim that the reservation did not see
// When: the change for A is reserved, or its attempt is joined to the channel afterwards
// Then: the pending posts of A's thread are retired with A (the thread row holds who it comes from),
//       the other thread's stay, and a post that was claimed meanwhile is neither listed, counted
//       nor adopted while the change is under way
#[test]
fn posts_pending_in_a_thread_of_the_person_go_with_them_and_are_not_adopted_meanwhile() {
    for (creator, starter) in [("5", None), ("7", Some("5"))] {
        let db = Db::new();
        let storage = db.open();
        let h = storage.handle();
        begin(&h, PARENT, THREAD);
        subscribe(&h, PARENT, THREAD, "7001");
        subscribe(&h, PARENT, THREAD, "7002");
        let before = T0 - 20 * SEC;
        h.commit_discord_thread_page(page(
            PARENT,
            THREAD,
            "7001",
            &[(before, "8")],
            before,
            creator,
            starter,
        ))
        .unwrap();
        h.commit_discord_thread_page(page(
            PARENT,
            THREAD,
            "7002",
            &[(before + 1, "8")],
            before + 1,
            "9",
            None,
        ))
        .unwrap();
        assert_eq!(pending_posts(&h, PARENT, THREAD).len(), 2);
        // The reservation names no channel: it retires nothing and holds nothing back.
        let give = reserved(
            h.reserve_discord_role(want("5", true, "give", &[]), T0)
                .unwrap(),
        );
        assert_eq!(pending_posts(&h, PARENT, THREAD).len(), 2, "{creator}");
        {
            let conn = rusqlite::Connection::open(&db.config.db_path).unwrap();
            conn.execute(
                "INSERT INTO discord_role_attempt_channels(attempt_id,channel_id) VALUES (?1,?2)",
                rusqlite::params![give, PARENT],
            )
            .unwrap();
        }
        assert_eq!(
            pending_posts(&h, PARENT, THREAD),
            [id_at(before + 1)],
            "{creator}: only the unrelated thread's post is left to deliver"
        );
        assert_eq!(
            h.discord_delivery_state(THREAD.into())
                .unwrap()
                .unwrap()
                .pending,
            1
        );
    }
}

// Given: a person kept quiet and then released by hand, a followed thread of theirs, and a look at them
//        that shows the role gone, carried by the page of that thread
// When: the page, whose posts are from before and after the look, is committed
// Then: the period ends at the look in the same transaction: what was written before it is quiet, what
//       was written after is noticed; a page the transaction refuses ends nothing
#[test]
fn a_look_carried_by_a_thread_page_ends_the_period_only_when_the_page_commits() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    begin(&h, PARENT, THREAD);
    subscribe(&h, PARENT, THREAD, "7001");
    let give = reserved(
        h.reserve_discord_role(want("5", true, "give", &[PARENT]), T0)
            .unwrap(),
    );
    h.settle_discord_role(give, DiscordRoleResult::Applied, T0 + 200)
        .unwrap();
    let now = T0 + 300 * SEC;
    let (during, after) = (T0 + 100 * SEC, now + 10 * SEC);
    let mut refused = page(PARENT, THREAD, "7001", &[(during, "8")], during, "5", None);
    refused.subscription = 99;
    assert!(
        h.commit_discord_thread_page_observing(refused, look(&[("5", &[])], T0 + 250 * SEC, now))
            .is_err()
    );
    // Nothing ended: the same page, later, with the same look, still finds the period open.
    let outcome = h
        .commit_discord_thread_page_observing(
            page(
                PARENT,
                THREAD,
                "7001",
                &[(during, "8"), (after, "8")],
                after,
                "5",
                None,
            ),
            look(&[("5", &[])], T0 + 250 * SEC, now),
        )
        .unwrap();
    assert_eq!((outcome.inserted, outcome.held_back), (1, 1));
    assert_eq!(pending_posts(&h, PARENT, THREAD), [id_at(after)]);
}

// Given: a page of the parent that carries a look
// When: it is committed
// Then: the look ends the period in the same transaction (the post written before is quiet, the one
//       after is noticed)
#[test]
fn a_look_carried_by_a_page_of_the_parent_ends_the_period_in_its_transaction() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    begin(&h, PARENT, THREAD);
    let give = reserved(
        h.reserve_discord_role(want("5", true, "give", &[PARENT]), T0)
            .unwrap(),
    );
    h.settle_discord_role(give, DiscordRoleResult::Applied, T0 + 200)
        .unwrap();
    let now = T0 + 300 * SEC;
    let (during, after) = (T0 + 100 * SEC, now + 10 * SEC);
    let commit = DiscordPageCommit {
        channel_id: PARENT.into(),
        destination_thread_id: THREAD.into(),
        generation: 1,
        policy: 1,
        notices: [during, after]
            .iter()
            .map(|at| DiscordNoticeInput {
                message_id: id_at(*at),
                author: Some("5".into()),
                standing: DiscordNoticeStanding::General,
                direct_mention: false,
            })
            .collect(),
        progress: DiscordPageProgress::Complete {
            upper: id_at(after),
        },
        undecided: false,
    };
    let outcome = h
        .commit_discord_page_observing(commit, look(&[("5", &[])], T0 + 250 * SEC, now))
        .unwrap();
    assert_eq!((outcome.inserted, outcome.held_back), (1, 1));
}

// Given: a person given the role, a parent whose rule for the role is then gone
// When: the periods of roles without a rule end, first with the role still listed, then without it
// Then: while the role is listed nothing ends; once it is not, the period ends at that moment: what was
//       written before stays quiet, what is written after is noticed
#[test]
fn a_period_of_a_role_without_a_rule_ends_when_the_rule_is_gone_and_not_before() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    begin(&h, PARENT, THREAD);
    let give = reserved(
        h.reserve_discord_role(want("5", true, "give", &[PARENT]), T0)
            .unwrap(),
    );
    h.settle_discord_role(give, DiscordRoleResult::Applied, T0 + 200)
        .unwrap();
    let change = T0 + 100 * SEC;
    assert_eq!(
        h.apply_discord_quiet_rules(PARENT.into(), vec![ROLE.into()], change)
            .unwrap(),
        0
    );
    assert_eq!(
        h.apply_discord_quiet_rules(PARENT.into(), vec!["30".into()], change)
            .unwrap(),
        1
    );
    let outcome = h
        .commit_discord_page(DiscordPageCommit {
            channel_id: PARENT.into(),
            destination_thread_id: THREAD.into(),
            generation: 1,
            policy: 1,
            notices: [change - SEC, change + SEC]
                .iter()
                .map(|at| DiscordNoticeInput {
                    message_id: id_at(*at),
                    author: Some("5".into()),
                    standing: DiscordNoticeStanding::General,
                    direct_mention: false,
                })
                .collect(),
            progress: DiscordPageProgress::Complete {
                upper: id_at(change + SEC),
            },
            undecided: false,
        })
        .unwrap();
    assert_eq!((outcome.inserted, outcome.held_back), (1, 1));
}

/// What a page of posts by person 5 at the given times comes to: `(noticed, held back)`.
fn posts_of_five(h: &StorageHandle, at: &[i64]) -> (usize, usize) {
    let newest = *at.iter().max().unwrap();
    let outcome = h
        .commit_discord_page(DiscordPageCommit {
            channel_id: PARENT.into(),
            destination_thread_id: THREAD.into(),
            generation: 1,
            policy: 1,
            notices: at
                .iter()
                .map(|at| DiscordNoticeInput {
                    message_id: id_at(*at),
                    author: Some("5".into()),
                    standing: DiscordNoticeStanding::General,
                    direct_mention: false,
                })
                .collect(),
            progress: DiscordPageProgress::Complete {
                upper: id_at(newest),
            },
            undecided: false,
        })
        .unwrap();
    (outcome.inserted, outcome.held_back)
}

fn given_at_t0(h: &StorageHandle) {
    begin(h, PARENT, THREAD);
    let give = reserved(
        h.reserve_discord_role(want("5", true, "give", &[PARENT]), T0)
            .unwrap(),
    );
    h.settle_discord_role(give, DiscordRoleResult::Applied, T0 + 200)
        .unwrap();
}

// Given: a person given the role, a rule that goes away at T0+60 s and comes back at T0+90 s while
//        they still hold the role, and posts from before, in, and after the gap
// When: the posts are scanned after a confirmed release
// Then: what was written before the rule went and after it came back is quiet, what was written while
//       there was no rule is noticed; the same threads: a thread created in the gap is announced, one
//       created after the rule came back is not
#[test]
fn a_period_taken_up_again_when_the_rule_returns_leaves_the_gap_alone() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    given_at_t0(&h);
    let (gone, back) = (T0 + 60 * SEC, T0 + 90 * SEC);
    assert_eq!(
        h.apply_discord_quiet_rules(PARENT.into(), vec!["30".into()], gone)
            .unwrap(),
        1
    );
    assert_eq!(
        h.apply_discord_quiet_rules(PARENT.into(), vec![ROLE.into()], back)
            .unwrap(),
        0
    );
    // The period that ran again is open, ends with a release and keeps ending what it began.
    let take = reserved(
        h.reserve_discord_role(want("5", false, "take", &[PARENT]), T0 + 121 * SEC)
            .unwrap(),
    );
    h.settle_discord_role(take, DiscordRoleResult::Applied, T0 + 122 * SEC)
        .unwrap();
    let outcome = plain(
        &h,
        vec![
            finding(&id_at(T0 + 10 * SEC), "5", None, Some(T0 + 75 * SEC)),
            finding(&id_at(T0 + 11 * SEC), "5", None, Some(T0 + 100 * SEC)),
            finding(&id_at(T0 + 12 * SEC), "5", None, Some(T0 + 30 * SEC)),
        ],
    );
    assert_eq!((outcome.announced, outcome.recorded_quiet), (1, 2));
    assert_eq!(
        titles(&h, PARENT, THREAD),
        [format!("Talk {}", id_at(T0 + 10 * SEC))]
    );
    assert_eq!(
        posts_of_five(
            &h,
            &[T0 + 30 * SEC, T0 + 75 * SEC, T0 + 100 * SEC, T0 + 130 * SEC]
        ),
        (2, 2)
    );
}

// Given: a period that the rule's absence ended, and then the person shown without the role by a
//        release the ledger confirmed, by a look, or by the owner's lifting of a stop, before the
//        rule comes back
// When: the rule comes back
// Then: nothing is taken up again: what the person writes next is noticed; and a period that a
//       release ended in the ordinary way is not taken up either
#[test]
fn a_period_is_not_taken_up_again_once_the_person_is_shown_without_the_role() {
    for how in ["release", "look", "owner", "ordinary release"] {
        let db = Db::new();
        let storage = db.open();
        let h = storage.handle();
        if how == "owner" {
            // The give itself is of unknown outcome, and the owner looks at it later.
            begin(&h, PARENT, THREAD);
            let give = reserved(
                h.reserve_discord_role(want("5", true, "give", &[PARENT]), T0)
                    .unwrap(),
            );
            h.settle_discord_role(give, DiscordRoleResult::Unknown, T0 + 200)
                .unwrap();
        } else {
            given_at_t0(&h);
        }
        let gone = T0 + 63 * SEC;
        if how == "ordinary release" {
            let take = reserved(
                h.reserve_discord_role(want("5", false, "take", &[PARENT]), T0 + 61 * SEC)
                    .unwrap(),
            );
            h.settle_discord_role(take, DiscordRoleResult::Applied, T0 + 62 * SEC)
                .unwrap();
        }
        h.apply_discord_quiet_rules(PARENT.into(), vec!["30".into()], gone)
            .unwrap();
        match how {
            "release" => {
                let take = reserved(
                    h.reserve_discord_role(want("5", false, "take", &[]), T0 + 70 * SEC)
                        .unwrap(),
                );
                h.settle_discord_role(take, DiscordRoleResult::Applied, T0 + 71 * SEC)
                    .unwrap();
            }
            "look" => {
                h.observe_discord_members(
                    PARENT.into(),
                    look(&[("5", &[])], T0 + 69 * SEC, T0 + 70 * SEC),
                )
                .unwrap();
            }
            "owner" => {
                assert!(
                    h.reenable_discord_roles(BOT.into(), GUILD.into(), T0 + 72 * SEC)
                        .unwrap()
                );
            }
            _ => {}
        }
        h.apply_discord_quiet_rules(PARENT.into(), vec![ROLE.into()], T0 + 90 * SEC)
            .unwrap();
        assert_eq!(
            posts_of_five(&h, &[T0 + 100 * SEC]),
            (1, 0),
            "{how}: nothing is held when the rule is back"
        );
    }
}
