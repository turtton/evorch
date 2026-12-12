//! Naming a message as work for the lead (ADR 0049 §7.2; DC-1, DC-14, DC-16), against a mock Discord
//! on the loopback interface. The owner's choice of a lead has no setting in this build (DC-13), so
//! the test gives it to the ledger the way a later build's configuration will; the proposal is the
//! production code, called directly because no tool of the catalog reaches it. Nothing here sleeps:
//! every step is an explicit tick of the host and the fake clock, and nothing writes to Discord.

use std::sync::atomic::Ordering;

use config::{CandidateStatus, DiscordVisibility};
use runtime::discord_tools::DiscordToolSink;
use serde_json::{Value, json};
use storage::discord_candidate::{
    DiscordCandidateClaim, DiscordCandidateIntake, DiscordCandidatePost, DiscordCandidateProposal,
    DiscordCandidateReserve, DiscordCandidateSource, DiscordCandidateState,
};
use storage::discord_role::{DiscordRoleReservation, DiscordRoleReserve};
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

use super::threads::{NEW, Rules, World, json_of, thread_object};
use super::{BODY, THREAD, ref_of};
use crate::discord::candidate::{CandidateRecheck, Proposed};

const LEAD: &str = "thread-lead";

fn shown() -> DiscordCandidateSource {
    DiscordCandidateSource {
        call_id: "call-1".into(),
        result_ordinal: 2,
        result_block: 0,
        element: 0,
        match_ref: "ref".into(),
    }
}

struct Lab {
    w: World,
}

impl Lab {
    async fn new(rules: Rules) -> Self {
        let w = World::new().await;
        w.role("100", "10", 5, "Moderator");
        w.role("100", "12", 4, "Barred");
        for member in ["5", "6", "7", "8", "9", "11"] {
            w.member("100", member, &[], false);
        }
        w.configure(&[("200", "100", rules)]);
        w.baseline().await;
        Self { w }
    }

    fn project(&self) -> String {
        self.w.rig.root().to_string_lossy().into_owned()
    }

    fn intake(&self) -> DiscordCandidateIntake {
        DiscordCandidateIntake {
            project_key: self.project(),
            intake_thread: THREAD.into(),
        }
    }

    fn choose(&self, lead: Option<&str>) {
        self.w.rig.host.override_lead(lead);
        self.w
            .rig
            .storage
            .handle()
            .set_discord_candidate_route(self.intake(), lead.map(String::from))
            .unwrap();
    }

    fn push(&self, authors: &[(u64, &str)]) {
        let mut channel = self.w.rig.channel.0.lock().unwrap();
        for (id, author) in authors {
            channel.push((*id, (*author).to_owned()));
        }
    }

    async fn read(&self) -> Value {
        json_of(self.w.rig.host.read(&self.w.rig.caller(), None, None).await)
    }

    async fn reference(&self, message: u64) -> String {
        ref_of(&self.read().await, &message.to_string())
    }

    async fn propose(&self, message_ref: &str) -> Proposed {
        self.w
            .rig
            .host
            .propose_work(&self.w.rig.caller(), message_ref.to_owned(), shown())
            .await
    }

    async fn status(&self, message_ref: &str) -> CandidateStatus {
        self.propose(message_ref).await.status
    }

    async fn queued(&self, message_ref: &str) -> String {
        let named = self.propose(message_ref).await;
        assert_eq!(named.status, CandidateStatus::Queued);
        named
            .candidate
            .expect("a queued candidate has an ID")
            .as_str()
            .to_owned()
    }

    fn candidates(&self) -> i64 {
        self.w.rig.count("SELECT COUNT(*) FROM discord_candidates")
    }

    fn state_of(&self, id: &str) -> DiscordCandidateState {
        self.w
            .rig
            .storage
            .handle()
            .discord_candidate(id.into())
            .unwrap()
            .unwrap()
            .state
    }

    fn dump(&self, table: &str) -> String {
        let db = rusqlite::Connection::open(self.w.rig.dir.path().join("host.db")).unwrap();
        let mut statement = db.prepare(&format!("SELECT * FROM {table}")).unwrap();
        let columns = statement.column_count();
        let rows = statement
            .query_map([], |row| {
                (0..columns)
                    .map(|i| row.get::<_, rusqlite::types::Value>(i))
                    .collect::<Result<Vec<_>, _>>()
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        format!("{rows:?}")
    }

    /// A followed public thread of the parent made by `creator`, with one message by `author` in it:
    /// the thread's reference and the reference of that message.
    async fn followed_thread(
        &self,
        id: &str,
        title: &str,
        creator: &str,
        author: &str,
    ) -> (String, String) {
        self.w.add_thread(thread_object(
            id, "100", "200", 11, creator, title, NEW, false,
        ));
        self.w.tick().await;
        let caller = self.w.rig.caller();
        let thread_ref = self.w.thread_ref(title);
        json_of(self.w.rig.host.subscribe(&caller, &thread_ref, true).await);
        let message: u64 = id.parse::<u64>().unwrap() + 1;
        self.w.say(id, message, author, "THREAD-MSG", json!({}));
        self.w.tick().await;
        (
            thread_ref.clone(),
            self.thread_message_ref(&thread_ref).await,
        )
    }

    async fn thread_message_ref(&self, thread_ref: &str) -> String {
        let read = json_of(
            self.w
                .rig
                .host
                .read_thread_messages(&self.w.rig.caller(), thread_ref, None, None)
                .await,
        );
        read["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["text"].as_str().is_some_and(|t| t.contains("THREAD-MSG")))
            .expect("the thread message is shown")["message_ref"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// A role change for `member` is reserved and not settled. One change per bot and guild is under
    /// way at a time, so each hold names a guild of its own.
    fn hold_member(&self, guild: &str, member: &str) {
        let reserved = self
            .w
            .rig
            .storage
            .handle()
            .reserve_discord_role(
                DiscordRoleReservation {
                    bot_user_id: "300".into(),
                    guild_id: guild.into(),
                    member_id: member.into(),
                    role_id: "20".into(),
                    assigned: true,
                    channel_id: "200".into(),
                    generation: 1,
                    policy: 1,
                    call_id: format!("call-hold-{member}"),
                    core_epoch: "core".into(),
                    quiet_channels: vec!["200".into()],
                },
                self.w.rig.time.0.load(Ordering::SeqCst),
            )
            .unwrap();
        assert!(
            matches!(reserved, DiscordRoleReserve::Reserved { .. }),
            "{reserved:?}"
        );
    }

    fn claim(&self) -> DiscordCandidateClaim {
        DiscordCandidateClaim {
            project_key: self.project(),
            lead_thread: LEAD.into(),
            core_epoch: "core".into(),
        }
    }
}

fn rules_for_roles() -> Rules {
    Rules {
        users: vec![],
        roles: vec![
            ("10", DiscordVisibility::Ignore, None),
            ("12", DiscordVisibility::Blocked, None),
        ],
    }
}

// Given: a lead chosen, and a human message the agent read
// When: it is proposed, proposed again, and proposed by a reference of a second read
// Then: one candidate exists whose ID every proposal gets back; the ledger holds the opaque IDs of the
//       message apart from the candidate, none of the message's text, and nothing was written to
//       Discord, noticed, asked of the owner or started
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_the_agent_read_becomes_one_queued_candidate_and_starts_nothing() {
    let lab = Lab::new(Rules::default()).await;
    lab.choose(Some(LEAD));
    lab.push(&[(1001, "5")]);
    let first = lab.reference(1001).await;

    let id = lab.queued(&first).await;
    assert_eq!(lab.queued(&first).await, id);
    let second = lab.reference(1001).await;
    assert_ne!(second, first, "a second read hands out a handle of its own");
    assert_eq!(lab.queued(&second).await, id);

    assert_eq!(lab.candidates(), 1);
    let handle = lab.w.rig.storage.handle();
    let row = handle.discord_candidate(id.clone()).unwrap().unwrap();
    assert_eq!(row.state, DiscordCandidateState::Queued);
    assert_eq!(row.intake_run_id, lab.w.rig.caller().run.to_string());
    assert_eq!(row.lead_thread, LEAD);
    let post = handle.discord_candidate_post(id).unwrap().unwrap();
    assert_eq!(
        (
            post.channel_id.as_str(),
            post.thread_id.as_deref(),
            post.message_id.as_str(),
            post.author_id.as_str()
        ),
        ("200", None, "1001", "5")
    );

    let everything: String = [
        "discord_candidates",
        "discord_candidate_posts",
        "discord_candidate_routes",
    ]
    .iter()
    .map(|table| lab.dump(table))
    .collect();
    assert!(!everything.contains(BODY), "no text of the message is kept");
    assert_eq!(lab.w.writes().await, 0);
    assert!(lab.w.notices().is_empty());
    for table in [
        "discord_reply_attempts",
        "discord_candidate_receipts",
        "discord_candidate_outcomes",
    ] {
        assert_eq!(lab.w.rig.count(&format!("SELECT COUNT(*) FROM {table}")), 0);
    }
}

// Given: a message the agent read, and no lead chosen, then the lead taken away again, then chosen
// When: it is proposed each time, and once more by a run that is no longer the live one
// Then: only the proposal under a chosen lead by the live run names it
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_named_without_a_chosen_lead_or_by_a_run_that_is_not_live() {
    let lab = Lab::new(Rules::default()).await;
    lab.push(&[(1001, "5")]);
    let reference = lab.reference(1001).await;
    assert_eq!(lab.status(&reference).await, CandidateStatus::Unavailable);
    lab.choose(None);
    assert_eq!(lab.status(&reference).await, CandidateStatus::Unavailable);
    lab.choose(Some(LEAD));
    lab.w.rig.alive.store(false, Ordering::SeqCst);
    assert_eq!(lab.status(&reference).await, CandidateStatus::Unavailable);
    assert_eq!(lab.candidates(), 0);
    lab.w.rig.alive.store(true, Ordering::SeqCst);
    assert_eq!(lab.status(&reference).await, CandidateStatus::Queued);
    assert_eq!(lab.candidates(), 1);
}

// Given: references that are not the live reference of a message of this intake: made up, of the wrong
//        shape, a cursor, a source and a thread; and a live one before and after a restart of the core
// When: each is proposed
// Then: the others are `unavailable` alike and store and use nothing; the live one names its message,
//       and a restart (which kills every handle) leaves the candidate and names nothing new
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_live_reference_of_a_message_of_this_intake_names_a_candidate() {
    let lab = Lab::new(Rules::default()).await;
    lab.choose(Some(LEAD));
    lab.push(&[(1001, "5"), (1002, "5"), (1003, "5")]);
    let page = json_of(
        lab.w
            .rig
            .host
            .read(&lab.w.rig.caller(), None, Some(1))
            .await,
    );
    let cursor = page["next_cursor"]
        .as_str()
        .expect("more to read")
        .to_owned();
    let sources = lab.w.sources().await;
    let source_ref = sources["sources"][0]["source_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    lab.w.add_thread(thread_object(
        "700301",
        "100",
        "200",
        11,
        "5",
        "Open talk",
        NEW,
        false,
    ));
    lab.w.tick().await;
    let thread_ref = lab.w.thread_ref("Open talk");
    for bad in [
        "dref2.00000000000000000000000000000000".to_owned(),
        "not-a-ref".to_owned(),
        String::new(),
        cursor,
        source_ref,
        thread_ref,
    ] {
        assert_eq!(
            lab.status(&bad).await,
            CandidateStatus::Unavailable,
            "{bad}"
        );
    }
    assert_eq!(lab.candidates(), 0);

    let live = lab.reference(1003).await;
    let id = lab.queued(&live).await;
    lab.w.rig.host.refs().forget_all();
    assert_eq!(lab.status(&live).await, CandidateStatus::Unavailable);
    assert_eq!(lab.candidates(), 1);
    assert_eq!(lab.state_of(&id), DiscordCandidateState::Queued);
}

// Given: authors the owner's rules ignore or block, by user and by role, and two who are ordinary when
//        the agent reads their messages and are ignored or blocked by a role they get afterwards
// When: every message the agent holds a reference of is proposed
// Then: only the ordinary author's message names a candidate; an ignored author's message is readable
//       but is none, a blocked author's message is not even shown to be proposed, and a role changed
//       on Discord after the read decides at the proposal
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ignored_and_blocked_authors_never_become_candidates() {
    let mut rules = rules_for_roles();
    rules.users = vec![
        ("6", DiscordVisibility::Ignore, None),
        ("7", DiscordVisibility::Blocked, None),
    ];
    let lab = Lab::new(rules).await;
    lab.choose(Some(LEAD));
    lab.push(&[
        (1001, "5"),
        (1002, "6"),
        (1003, "7"),
        (1004, "8"),
        (1005, "9"),
    ]);
    let read = lab.read().await;
    assert!(
        read["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| !m["text"].as_str().unwrap().contains("#1003 ")),
        "a blocked author's message is not shown, so it has no reference to propose"
    );
    let reference = |message: u64| ref_of(&read, &message.to_string());
    lab.w.set_member_roles("100", "8", &["10"]);
    lab.w.set_member_roles("100", "9", &["12"]);

    assert_eq!(
        lab.status(&reference(1002)).await,
        CandidateStatus::Unavailable
    );
    assert_eq!(
        lab.status(&reference(1004)).await,
        CandidateStatus::Unavailable
    );
    assert_eq!(
        lab.status(&reference(1005)).await,
        CandidateStatus::Unavailable
    );
    assert_eq!(lab.candidates(), 0);
    assert_eq!(lab.status(&reference(1001)).await, CandidateStatus::Queued);
    assert_eq!(lab.candidates(), 1);
}

// Given: a followed thread of an ordinary member, with a message by another member, and a second
//        followed thread whose creator is ordinary when the agent reads it
// When: the thread's message is proposed; the thread is unfollowed and followed again; the second
//       thread's creator gets a role the owner ignores
// Then: the first names a candidate that carries its thread and subscription; the reference of an
//       earlier subscription names nothing; a quiet creator makes every message of the thread none
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_of_a_followed_thread_is_named_under_its_subscription_and_by_a_normal_creator() {
    let lab = Lab::new(rules_for_roles()).await;
    lab.choose(Some(LEAD));
    let (thread_ref, message_ref) = lab.followed_thread("700901", "Roadmap", "11", "6").await;
    let id = lab.queued(&message_ref).await;
    let post = lab
        .w
        .rig
        .storage
        .handle()
        .discord_candidate_post(id.clone())
        .unwrap()
        .unwrap();
    assert_eq!(post.thread_id.as_deref(), Some("700901"));
    assert!(post.subscription >= 1);
    assert_eq!(post.message_id, "700902");

    let caller = lab.w.rig.caller();
    json_of(lab.w.rig.host.subscribe(&caller, &thread_ref, false).await);
    assert_eq!(lab.status(&message_ref).await, CandidateStatus::Unavailable);
    json_of(lab.w.rig.host.subscribe(&caller, &thread_ref, true).await);
    assert_eq!(
        lab.status(&message_ref).await,
        CandidateStatus::Unavailable,
        "the subscription it was named under ended and began again"
    );
    let fresh = lab.thread_message_ref(&thread_ref).await;
    let again = lab.queued(&fresh).await;
    assert_ne!(
        again, id,
        "the candidate of the earlier subscription is not the message's: it would never reach the lead"
    );
    assert_eq!(lab.state_of(&id), DiscordCandidateState::Retired);
    assert_eq!(lab.state_of(&again), DiscordCandidateState::Queued);
    assert_eq!(lab.queued(&fresh).await, again, "asked again, the same one");
    assert_eq!(
        lab.w.rig.host.recheck_candidate(&again).await,
        CandidateRecheck::Eligible,
        "the one stored under the subscription that holds now is looked at again and shown"
    );
    assert_eq!(lab.candidates(), 2);

    let (_, other_ref) = lab.followed_thread("700911", "Backlog", "8", "6").await;
    lab.w.set_member_roles("100", "8", &["10"]);
    assert_eq!(lab.status(&other_ref).await, CandidateStatus::Unavailable);
    assert_eq!(lab.candidates(), 2);
}

// Given: a role change for a person the agent is making, under way
// When: their message, and a message of somebody else in a thread they made, are proposed, and a
//       candidate stored before the change is asked for by its lead
// Then: neither is named; the stored one is retired and never offered, even when the change ends
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_whose_role_is_being_changed_is_no_candidate_and_gets_none_late() {
    let lab = Lab::new(Rules::default()).await;
    lab.choose(Some(LEAD));
    lab.push(&[(1001, "5"), (1002, "6")]);
    let read = lab.read().await;
    let stored = lab.queued(&ref_of(&read, "1002")).await;
    let (_, thread_message) = lab.followed_thread("700901", "Roadmap", "11", "7").await;
    let thread_stored = lab.queued(&thread_message).await;

    lab.hold_member("100", "5");
    lab.hold_member("101", "11");
    assert_eq!(
        lab.status(&ref_of(&read, "1001")).await,
        CandidateStatus::Unavailable
    );
    assert_eq!(
        lab.status(&thread_message).await,
        CandidateStatus::Unavailable,
        "a held creator makes the message of anybody in the thread none, though it was queued before"
    );
    assert_eq!(lab.candidates(), 2);

    let reservation = lab
        .w
        .rig
        .storage
        .handle()
        .reserve_discord_candidate(lab.claim())
        .unwrap();
    assert_eq!(
        reservation.retired, 0,
        "both were retired when the change was reserved, not left to the claim"
    );
    assert!(matches!(
        reservation.result,
        DiscordCandidateReserve::Reserved(ref got) if got.candidate_id == stored
    ));
    assert_eq!(lab.state_of(&thread_stored), DiscordCandidateState::Retired);
}

// Given: queued candidates, and a Discord whose answers the test changes
// When: each is looked at again: unchanged, its author ignored by a role, its message deleted, its
//       message unreadable for the moment, the connection moved to another policy, and a candidate
//       of a connection this core does not hold
// Then: unchanged is eligible; the ignored, the deleted and the moved are gone and retired with their
//       message; the unreadable one is undecided and keeps everything; one without a connection is
//       undecided
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_candidate_is_looked_at_again_before_it_is_shown_and_retired_when_it_must_not_be() {
    let lab = Lab::new(rules_for_roles()).await;
    lab.choose(Some(LEAD));
    lab.push(&[
        (1001, "5"),
        (1002, "6"),
        (1003, "7"),
        (1004, "8"),
        (1005, "9"),
    ]);
    let read = lab.read().await;
    let mut ids = Vec::new();
    for message in 1001..=1005 {
        ids.push(lab.queued(&ref_of(&read, &message.to_string())).await);
    }
    let host = &lab.w.rig.host;
    assert_eq!(
        host.recheck_candidate(&ids[0]).await,
        CandidateRecheck::Eligible
    );

    lab.w.set_member_roles("100", "6", &["10"]);
    assert_eq!(
        host.recheck_candidate(&ids[1]).await,
        CandidateRecheck::Gone
    );
    assert_eq!(lab.state_of(&ids[1]), DiscordCandidateState::Retired);

    lab.w
        .rig
        .channel
        .0
        .lock()
        .unwrap()
        .retain(|(id, _)| *id != 1003);
    assert_eq!(
        host.recheck_candidate(&ids[2]).await,
        CandidateRecheck::Gone
    );
    assert_eq!(lab.state_of(&ids[2]), DiscordCandidateState::Retired);

    Mock::given(method("GET"))
        .and(path("/api/v10/channels/200/messages/1004"))
        .respond_with(ResponseTemplate::new(500))
        .with_priority(1)
        .mount(&lab.w.rig.server)
        .await;
    assert_eq!(
        host.recheck_candidate(&ids[3]).await,
        CandidateRecheck::Undecided
    );
    assert_eq!(lab.state_of(&ids[3]), DiscordCandidateState::Queued);
    assert!(
        lab.w
            .rig
            .storage
            .handle()
            .discord_candidate_post(ids[3].clone())
            .unwrap()
            .is_some()
    );

    lab.w.configure(&[(
        "200",
        "100",
        Rules {
            users: vec![("42", DiscordVisibility::Ignore, None)],
            ..rules_for_roles()
        },
    )]);
    assert_eq!(
        host.recheck_candidate(&ids[4]).await,
        CandidateRecheck::Gone
    );
    assert_eq!(lab.state_of(&ids[4]), DiscordCandidateState::Retired);

    let stranger = DiscordCandidateProposal {
        intake: lab.intake(),
        candidate_id: config::CandidateId::from_entropy([9; 16])
            .as_str()
            .to_owned(),
        intake_run_id: "run-1".into(),
        post: DiscordCandidatePost {
            guild_id: "100".into(),
            channel_id: "999".into(),
            thread_id: None,
            message_id: "1".into(),
            author_id: "5".into(),
            generation: 1,
            policy: 1,
            subscription: 0,
        },
        source: shown(),
    };
    let stranger_id = stranger.candidate_id.clone();
    lab.w
        .rig
        .storage
        .handle()
        .enqueue_discord_candidate(stranger, 1)
        .unwrap();
    assert_eq!(
        host.recheck_candidate(&stranger_id).await,
        CandidateRecheck::Undecided
    );
    assert_eq!(
        host.recheck_candidate(config::CandidateId::from_entropy([1; 16]).as_str())
            .await,
        CandidateRecheck::Gone,
        "a candidate nobody stored"
    );
}

// Given: a followed thread whose messages together are longer than one answer may be
// When: the agent reads it, and reads the parent too
// Then: the host issues a reference for exactly the messages and the cursor it showed and none for a
//       message that was cut to fit
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn references_are_issued_for_what_a_read_shows_and_for_nothing_it_cut() {
    let lab = Lab::new(Rules::default()).await;
    let (thread_ref, _) = lab.followed_thread("700901", "Roadmap", "11", "6").await;
    for n in 0..14 {
        lab.w
            .say("700901", 700_910 + n, "6", &"x".repeat(1_100), json!({}));
    }
    lab.w.tick().await;
    let before = lab.w.rig.host.refs().held();
    let read = json_of(
        lab.w
            .rig
            .host
            .read_thread_messages(&lab.w.rig.caller(), &thread_ref, None, Some(20))
            .await,
    );
    let shown = read["messages"].as_array().unwrap().len();
    assert!(
        (1..15).contains(&shown),
        "the answer was cut to fit: {shown}"
    );
    assert!(read["next_cursor"].is_string());
    assert_eq!(
        lab.w.rig.host.refs().held() - before,
        shown + 1,
        "one handle per message shown and one for the cursor"
    );
    for message in read["messages"].as_array().unwrap() {
        let handle = message["message_ref"].as_str().unwrap();
        assert_eq!(handle.len(), "dref2.".len() + 32);
    }
}

// ---------------------------------------------------------------------------------------------
// What the lead answered, and the one post the intake may read again for it (ADR 0049 §7.3, §7.6;
// DC-21): only the run that took a terminal word, one post, and a reference that opens for a reply
// to it and for nothing else, which the reply gates still judge.
// ---------------------------------------------------------------------------------------------

use storage::discord_candidate::{DiscordCandidateOutcome, DiscordOutcomeRecord};

use super::writes::{calls, card_input, decide, mount_writes, pending, set_flags};

impl Lab {
    /// A candidate the lead took, ready to be answered.
    fn taken(&self, id: &str) {
        let handle = self.w.rig.storage.handle();
        let reserved = handle.reserve_discord_candidate(self.claim()).unwrap();
        assert!(
            matches!(reserved.result, DiscordCandidateReserve::Reserved(ref got) if got.candidate_id == id),
            "{:?}",
            reserved.result
        );
        handle
            .commit_discord_candidate_delivery(id.into(), "run-77".into(), "core".into(), 20)
            .unwrap();
    }

    fn intake_run(&self) -> String {
        self.w.rig.caller().run.to_string()
    }

    /// The lead records `word`, and the intake run takes it.
    fn answered(&self, id: &str, word: DiscordCandidateOutcome, taken: bool) {
        let handle = self.w.rig.storage.handle();
        handle
            .record_discord_candidate_outcome(
                DiscordOutcomeRecord {
                    candidate_id: id.into(),
                    project_key: self.project(),
                    lead_run_id: "run-77".into(),
                    lead_thread: LEAD.into(),
                    intake_run_id: self.intake_run(),
                    outcome: word,
                },
                30,
            )
            .unwrap();
        if taken {
            handle
                .commit_discord_candidate_outcome_delivery(id.into(), word, self.intake_run(), 40)
                .unwrap();
        }
    }

    async fn again(&self, id: &str) -> Option<String> {
        use runtime::discord_tools::DiscordToolAnswer;
        match self
            .w
            .rig
            .host
            .reread_candidate(&self.w.rig.caller(), id)
            .await
        {
            DiscordToolAnswer::Json(line) => {
                let value: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(value["messages"].as_array().unwrap().len(), 1, "{line}");
                assert!(value["next_cursor"].is_null());
                Some(
                    value["messages"][0]["message_ref"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                )
            }
            DiscordToolAnswer::Unavailable => None,
        }
    }

    /// A lab whose owner has automatic replies on and whose Discord accepts writes.
    async fn writing() -> Self {
        let lab = Self::new(Rules::default()).await;
        set_flags(&lab.w, true, true);
        mount_writes(&lab.w).await;
        lab.choose(Some(LEAD));
        lab
    }
}

fn status_text(answer: runtime::discord_tools::DiscordToolAnswer) -> String {
    match answer {
        runtime::discord_tools::DiscordToolAnswer::Json(line) => {
            serde_json::from_str::<Value>(&line).unwrap()["status"]
                .as_str()
                .unwrap()
                .to_owned()
        }
        runtime::discord_tools::DiscordToolAnswer::Unavailable => "unavailable".into(),
    }
}

// Given: a candidate the lead took
// When: the intake asks for its post again before any word, after `accepted`, after `completed` is
//       recorded but not yet taken, and once it has taken `completed`
// Then: nothing is shown until the intake took a terminal word; then exactly that one post comes
//       back, with a reference that is not the one the first read gave
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_intake_that_took_a_terminal_word_reads_the_one_post_again() {
    let lab = Lab::new(Rules::default()).await;
    lab.choose(Some(LEAD));
    lab.push(&[(1001, "5"), (1002, "5")]);
    let first = lab.reference(1001).await;
    let id = lab.queued(&first).await;
    lab.taken(&id);
    assert!(lab.again(&id).await.is_none(), "nothing was answered");
    lab.answered(&id, DiscordCandidateOutcome::Accepted, true);
    assert!(
        lab.again(&id).await.is_none(),
        "`accepted` alone opens nothing"
    );
    lab.answered(&id, DiscordCandidateOutcome::Completed, false);
    assert!(lab.again(&id).await.is_none(), "recorded is not taken");
    lab.w
        .rig
        .storage
        .handle()
        .commit_discord_candidate_outcome_delivery(
            id.clone(),
            DiscordCandidateOutcome::Completed,
            lab.intake_run(),
            41,
        )
        .unwrap();
    let again = lab.again(&id).await.expect("the post is shown");
    assert_ne!(again, first);
    assert!(
        lab.again("dcand-00000000000000000000000000000099")
            .await
            .is_none(),
        "no other candidate is opened by it"
    );
}

// Given: a candidate whose terminal word the intake took, and the post read again
// When: the reference of that read is used to delete the message, to change the author's role, and
//       to reply
// Then: only the reply works, as one POST to the very message, and the same message then takes no
//       second reply by the ordinary reference; the deletion and the role change touch nothing
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_reference_of_a_second_look_answers_the_post_and_does_nothing_else() {
    let lab = Lab::writing().await;
    lab.push(&[(1001, "5")]);
    let first = lab.reference(1001).await;
    let id = lab.queued(&first).await;
    lab.taken(&id);
    lab.answered(&id, DiscordCandidateOutcome::Declined, true);
    let again = lab.again(&id).await.expect("the post is shown");
    let caller = lab.w.rig.caller();
    let host = &lab.w.rig.host;
    assert_eq!(
        status_text(host.delete_message(&caller, again.clone()).await),
        "unavailable"
    );
    assert_eq!(
        status_text(host.set_member_role(&caller, again.clone(), true).await),
        "unavailable"
    );
    assert!(calls(&lab.w, "DELETE").await.is_empty());
    assert!(calls(&lab.w, "PUT").await.is_empty());
    assert!(calls(&lab.w, "POST").await.is_empty());

    assert_eq!(
        status_text(
            host.reply(
                &caller,
                again.clone(),
                "super::REPLY-IN-ITS-OWN-WORDS".into()
            )
            .await
        ),
        "sent"
    );
    let posts = calls(&lab.w, "POST").await;
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].1["content"], "super::REPLY-IN-ITS-OWN-WORDS");
    assert_eq!(posts[0].1["message_reference"]["message_id"], "1001");
    assert_eq!(
        status_text(host.reply(&caller, first, "A SECOND ONE".into()).await),
        "unavailable",
        "one success for a message, whichever reference asks"
    );
    assert_eq!(calls(&lab.w, "POST").await.len(), 1);
}

// Given: a message the intake has already answered by the ordinary reference
// When: the lead's terminal word is taken and the intake reads the post again and replies with it
// Then: nothing more is sent
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_answered_before_its_terminal_word_takes_no_second_reply() {
    let lab = Lab::writing().await;
    lab.push(&[(1001, "5")]);
    let first = lab.reference(1001).await;
    let id = lab.queued(&first).await;
    lab.taken(&id);
    let caller = lab.w.rig.caller();
    let host = &lab.w.rig.host;
    assert_eq!(
        status_text(host.reply(&caller, first, "THANKS EARLY".into()).await),
        "sent",
        "an ordinary reference replies as it always did"
    );
    lab.answered(&id, DiscordCandidateOutcome::Completed, true);
    let again = lab.again(&id).await.expect("the post is shown");
    assert_eq!(
        status_text(host.reply(&caller, again, "DONE".into()).await),
        "unavailable"
    );
    assert_eq!(calls(&lab.w, "POST").await.len(), 1);
}

// Given: a terminal word taken, and then the author is ignored by the owner's rules
// When: the post is asked for again
// Then: nothing is shown, and the candidate is retired
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_whose_author_is_no_longer_normal_is_not_shown_again() {
    let lab = Lab::new(rules_for_roles()).await;
    lab.choose(Some(LEAD));
    lab.push(&[(1001, "6")]);
    lab.w.member("100", "6", &[], false);
    let first = lab.reference(1001).await;
    let id = lab.queued(&first).await;
    lab.taken(&id);
    lab.answered(&id, DiscordCandidateOutcome::Completed, true);
    assert!(lab.again(&id).await.is_some());
    lab.w.member("100", "6", &["10"], false);
    assert!(lab.again(&id).await.is_none());
    assert_eq!(lab.state_of(&id), DiscordCandidateState::Retired);
}

// Given: a terminal word taken, the post read again, and a reply to it waiting for the owner's approval
//        (the place has no automatic replies)
// When: the owner changes the lead the candidates go to, and then approves the reply
// Then: nothing is posted: the reference rested on a candidate the new route no longer has, and the
//       look right before the POST says so; the same message can still be answered by a later,
//       current candidate's reference (the target is not spent)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approved_reply_of_a_second_look_is_not_posted_once_the_lead_was_changed() {
    let lab = Lab::new(Rules::default()).await;
    set_flags(&lab.w, false, false);
    mount_writes(&lab.w).await;
    lab.choose(Some(LEAD));
    lab.push(&[(1001, "5")]);
    let first = lab.reference(1001).await;
    let id = lab.queued(&first).await;
    lab.taken(&id);
    lab.answered(&id, DiscordCandidateOutcome::Completed, true);
    let again = lab.again(&id).await.expect("the post is shown");
    let caller = lab.w.rig.caller();
    assert_eq!(
        status_text(
            lab.w
                .rig
                .host
                .reply(&caller, again, "FOR-THE-OLD-LEAD".into())
                .await
        ),
        "awaiting_confirmation"
    );
    assert_eq!(pending(&lab.w).len(), 1);
    lab.choose(Some("thread-another-lead"));
    assert_eq!(
        decide(&lab.w, sandbox::approval::ApprovalDecision::Approve).await,
        Some(crate::discord::reply::ReplyStatus::Unavailable)
    );
    assert!(calls(&lab.w, "POST").await.is_empty());
}

// Given: a terminal word taken and the post read again
// When: the lead is changed, and the reply is made afterwards, then the lead is cleared
// Then: it is refused before anything is asked of the owner or sent, and an ordinary reference to the
//       very same message replies as it always did
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reference_of_a_second_look_is_dead_once_the_route_moved_and_an_ordinary_one_is_not() {
    let lab = Lab::writing().await;
    lab.push(&[(1001, "5")]);
    let first = lab.reference(1001).await;
    let id = lab.queued(&first).await;
    lab.taken(&id);
    lab.answered(&id, DiscordCandidateOutcome::Completed, true);
    let again = lab.again(&id).await.expect("the post is shown");
    lab.choose(None);
    let caller = lab.w.rig.caller();
    let host = &lab.w.rig.host;
    assert_eq!(
        status_text(host.reply(&caller, again, "STALE".into()).await),
        "unavailable"
    );
    assert!(pending(&lab.w).is_empty());
    assert!(calls(&lab.w, "POST").await.is_empty());
    assert_eq!(
        status_text(host.reply(&caller, first, "AN ORDINARY ONE".into()).await),
        "sent"
    );
    assert_eq!(calls(&lab.w, "POST").await.len(), 1);
}

// Given: a configuration whose binding names no lead, then one that names it, the same again, another,
//        and none (the owner's choice is the configuration alone: DC-11)
// When: the host ticks after each
// Then: the stored route follows it: a new lead is a new revision, the same lead changes nothing, and
//       clearing it stores none
#[tokio::test]
async fn the_owners_lead_in_the_configuration_is_the_stored_route_and_follows_every_change() {
    let rig = super::Rig::new(true, false).await;
    let intake = DiscordCandidateIntake {
        project_key: rig.root().to_string_lossy().into_owned(),
        intake_thread: THREAD.into(),
    };
    let route = || {
        rig.storage
            .handle()
            .discord_candidate_route(intake.clone())
            .unwrap()
            .map(|route| (route.lead_thread, route.revision))
    };
    let with_lead = |lead: Option<&str>| {
        let path = rig.config_dir().join("config.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        let text = text
            .lines()
            .filter(|line| !line.starts_with("lead_thread"))
            .map(|line| {
                if line.starts_with("intake_thread") {
                    match lead {
                        Some(lead) => format!("{line}\nlead_thread = \"{lead}\""),
                        None => line.to_owned(),
                    }
                } else {
                    line.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(path, text).unwrap();
    };
    rig.host.tick().await;
    assert_eq!(route(), Some((None, 1)));
    with_lead(Some(LEAD));
    rig.host.tick().await;
    assert_eq!(route(), Some((Some(LEAD.into()), 2)));
    rig.host.tick().await;
    assert_eq!(route(), Some((Some(LEAD.into()), 2)), "the same lead again");
    with_lead(Some("thread-another"));
    rig.host.tick().await;
    assert_eq!(route(), Some((Some("thread-another".into()), 3)));
    with_lead(None);
    rig.host.tick().await;
    assert_eq!(route(), Some((None, 4)));
}

// Given: a binding that names a lead, then the owner turns the binding off and clears the lead in
//        one save (and later changes it in a binding that stays off)
// When: the save is observed, with no tick and with a tick, and the file is then unreadable
// Then: the stored route follows the configuration whatever the connection does (a new revision, no
//       lead), what the lead is asked is the configuration's answer now, and a configuration that
//       cannot be read names nobody
#[tokio::test]
async fn a_lead_the_owner_cleared_or_changed_with_the_binding_off_is_gone_from_the_route() {
    let rig = super::Rig::new(true, false).await;
    let intake = DiscordCandidateIntake {
        project_key: rig.root().to_string_lossy().into_owned(),
        intake_thread: THREAD.into(),
    };
    let route = || {
        rig.storage
            .handle()
            .discord_candidate_route(intake.clone())
            .unwrap()
            .map(|route| (route.lead_thread, route.revision))
    };
    let path = rig.config_dir().join("config.toml");
    let original = std::fs::read_to_string(&path).unwrap();
    let write = |enabled: bool, lead: Option<&str>| {
        let text = original
            .lines()
            .map(|line| {
                if line.starts_with("enabled") {
                    format!("enabled = {enabled}")
                } else if line.starts_with("intake_thread") {
                    match lead {
                        Some(lead) => format!("{line}\nlead_thread = \"{lead}\""),
                        None => line.to_owned(),
                    }
                } else {
                    line.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, text).unwrap();
    };
    let named = |lead: &str| runtime::discord_candidates::DiscordLead::Named(Some(lead.to_owned()));
    write(true, Some(LEAD));
    rig.host.tick().await;
    assert_eq!(route(), Some((Some(LEAD.into()), 1)));
    assert_eq!(rig.host.lead_now(&intake.project_key, THREAD), named(LEAD));

    // The save turns the binding off and takes the lead away: the route follows at once, from the
    // save alone, and a lead that still holds a receipt records nothing on it.
    write(false, None);
    rig.host.observe_saved();
    assert_eq!(route(), Some((None, 2)));
    assert_eq!(
        rig.host.lead_now(&intake.project_key, THREAD),
        runtime::discord_candidates::DiscordLead::Named(None)
    );
    rig.host.tick().await;
    assert_eq!(route(), Some((None, 2)), "a tick changes nothing more");

    // A lead chosen in a binding that stays off is the route too, and so is its change.
    write(false, Some("thread-another"));
    rig.host.tick().await;
    assert_eq!(route(), Some((Some("thread-another".into()), 3)));
    write(false, Some(LEAD));
    rig.host.tick().await;
    assert_eq!(route(), Some((Some(LEAD.into()), 4)));

    // What cannot be read names nobody: nothing is accepted on the route that is stored.
    std::fs::write(&path, "this is [not toml").unwrap();
    assert_eq!(
        rig.host.lead_now(&intake.project_key, THREAD),
        runtime::discord_candidates::DiscordLead::Unknown
    );
    rig.host.tick().await;
    assert_eq!(
        route(),
        Some((Some(LEAD.into()), 4)),
        "an unreadable file moves no route"
    );
}

// Given: a candidate the lead took, and the owner then points the intake at another conversation
//        and back to the same one, each saved without a tick between them, the lead being the same
//        throughout
// When: the lead (same run, same receipt) records a word for the candidate it took first, and then
//       for one proposed after the intake came back
// Then: the route of the intake went on at every save (L, then none, then L again at a later
//       revision), the first candidate is retired and refused (`recorded` never), the new one is
//       recorded, a save that changes nothing, a tick or a part of the sources going moves no
//       revision, and an unreadable configuration leaves the route as it is
#[tokio::test]
async fn an_intake_the_owner_moved_away_from_and_back_does_not_keep_its_old_candidates() {
    use storage::discord_candidate::DiscordOutcomeRecorded;
    let lab = Lab::new(rules_for_roles()).await;
    lab.choose(Some(LEAD));
    let host = &lab.w.rig.host;
    let route = || {
        lab.w
            .rig
            .storage
            .handle()
            .discord_candidate_route(lab.intake())
            .unwrap()
            .map(|route| (route.lead_thread, route.revision))
    };
    host.observe_saved();
    let (_, start) = route().unwrap();
    lab.push(&[(1001, "5")]);
    let first = lab.reference(1001).await;
    let id = lab.queued(&first).await;
    lab.taken(&id);
    let word = |id: &str, outcome| {
        lab.w
            .rig
            .storage
            .handle()
            .record_discord_candidate_outcome(
                storage::discord_candidate::DiscordOutcomeRecord {
                    candidate_id: id.into(),
                    project_key: lab.project(),
                    lead_run_id: "run-77".into(),
                    lead_thread: LEAD.into(),
                    intake_run_id: lab.intake_run(),
                    outcome,
                },
                30,
            )
            .unwrap()
    };

    // The same settings again, a tick, and a plain re-observation move nothing.
    host.observe_saved();
    host.tick().await;
    assert_eq!(route(), Some((Some(LEAD.into()), start)));

    let binding = host.live()[0].binding.clone();
    let save = |intake: &str| {
        let mut binding = binding.clone();
        binding.intake_thread = intake.into();
        binding.lead_thread = Some(LEAD.into());
        let mut discord = config::DiscordConfig::default();
        discord.bindings.insert("main".into(), binding);
        host.override_config(Some(discord));
        host.observe_saved();
    };
    save("thread-b");
    assert_eq!(
        route(),
        Some((None, start + 1)),
        "the intake the configuration left has no lead"
    );
    save(THREAD);
    assert_eq!(
        route(),
        Some((Some(LEAD.into()), start + 2)),
        "back with the same lead, at a later revision"
    );
    host.tick().await;
    assert_eq!(
        route(),
        Some((Some(LEAD.into()), start + 2)),
        "a tick adds nothing"
    );
    assert_eq!(lab.state_of(&id), DiscordCandidateState::Retired);
    assert_eq!(
        word(&id, DiscordCandidateOutcome::Completed),
        DiscordOutcomeRecorded::Refused
    );
    assert_eq!(
        lab.w
            .rig
            .count("SELECT COUNT(*) FROM discord_candidate_outcomes"),
        0
    );

    // What is proposed after the intake came back is the lead's to answer.
    lab.push(&[(1002, "5")]);
    let second = lab.reference(1002).await;
    let fresh = lab.queued(&second).await;
    lab.taken(&fresh);
    assert_eq!(
        word(&fresh, DiscordCandidateOutcome::Completed),
        DiscordOutcomeRecorded::Recorded
    );

    // A configuration that cannot be read is no empty one: nothing is retired by it.
    host.override_config(None);
    std::fs::write(lab.w.rig.config_dir().join("config.toml"), "not [toml").unwrap();
    host.observe_saved();
    host.tick().await;
    assert_eq!(route(), Some((Some(LEAD.into()), start + 2)));
}

// Given: an intake with a lead, whose sources are then reduced to one parent, and then a
//        configuration that reads fine and holds no binding at all
// When: each is saved
// Then: dropping a parent of the same intake moves no revision, and an empty configuration (read
//       fine, not unreadable) takes the lead away from the intake it no longer holds (its row stays)
#[tokio::test]
async fn a_part_of_the_sources_going_keeps_the_route_and_an_empty_configuration_clears_it() {
    let lab = Lab::new(rules_for_roles()).await;
    lab.choose(Some(LEAD));
    let host = &lab.w.rig.host;
    let route = || {
        lab.w
            .rig
            .storage
            .handle()
            .discord_candidate_route(lab.intake())
            .unwrap()
            .map(|route| (route.lead_thread, route.revision))
    };
    let mut two = config::DiscordConfig::default();
    for (name, channel) in [("a", "200"), ("b", "201")] {
        let mut binding = host.live()[0].binding.clone();
        binding.channel_id = config::DiscordId::try_from(channel).unwrap();
        binding.lead_thread = Some(LEAD.into());
        two.bindings.insert(name.into(), binding);
    }
    host.override_config(Some(two.clone()));
    host.observe_saved();
    let (lead, start) = route().unwrap();
    assert_eq!(lead.as_deref(), Some(LEAD));
    two.bindings.remove("b");
    host.override_config(Some(two));
    host.observe_saved();
    assert_eq!(
        route(),
        Some((Some(LEAD.into()), start)),
        "a parent going is no new route"
    );
    host.override_config(Some(config::DiscordConfig::default()));
    host.observe_saved();
    assert_eq!(route(), Some((None, start + 1)));
    host.observe_saved();
    assert_eq!(
        route(),
        Some((None, start + 1)),
        "and nothing more once it is cleared"
    );
}

// Given: a lead chosen, a post of a normal author that the agent read and proposed, and later a
//        reply of the intake to it; the lead cannot take it yet
// When: the owner's screen asks for the status, time passes and the tick looks at the post
//       again, and then the owner's rules block the author
// Then: while nothing is answered the post is only counted as waiting; once answered it is listed
//       by name (author, never an ID, never the text); when the author is blocked neither the
//       post, nor the author's name, nor the count is in the status any more, though the stored
//       candidate has not been looked at by a delivery; reading the status asks Discord nothing,
//       writes nothing, moves nothing on
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owners_screen_lists_an_answered_post_by_name_and_drops_it_once_its_author_is_blocked()
{
    use workbench_protocol::namespaces::settings::{
        DiscordBindingStatus, DiscordPostOutcome, DiscordPostReply,
    };
    let lab = Lab::new(Rules::default()).await;
    // The owner's screen reads the configuration file: the lab runs under it, not under the
    // configuration the other tests hand the host.
    lab.w.rig.write_config(true, true);
    let file = lab.w.rig.config_dir().join("config.toml");
    let text = std::fs::read_to_string(&file).unwrap().replace(
        "intake_thread = \"thread-intake\"\n",
        &format!("intake_thread = \"thread-intake\"\nlead_thread = \"{LEAD}\"\n"),
    );
    std::fs::write(&file, text).unwrap();
    lab.w.rig.host.override_config(None);
    lab.w.baseline().await;
    lab.choose(Some(LEAD));
    lab.push(&[(1001, "5")]);
    let first = lab.reference(1001).await;
    lab.queued(&first).await;
    let project = workbench_protocol::ids::ProjectId::new("p1").unwrap();
    let view = |lab: &Lab| {
        lab.w.rig.host.refresh_status();
        match lab.w.rig.host.project_status(&project).binding_status {
            DiscordBindingStatus::Binding(view) => *view,
            other => panic!("a binding was expected: {other:?}"),
        }
    };
    let before = lab.dump("discord_candidates");
    let waiting = view(&lab);
    assert!(
        waiting.posts.is_empty(),
        "a post nobody answers is not listed: {waiting:?}"
    );
    assert_eq!(
        waiting.waiting.iter().map(|w| w.count).sum::<u32>(),
        1,
        "it is counted as waiting: {waiting:?}"
    );

    let answered = lab
        .w
        .rig
        .host
        .reply(&lab.w.rig.caller(), first.clone(), super::REPLY.into())
        .await;
    let _ = answered;
    let shown = view(&lab);
    assert_eq!(shown.posts.len(), 1, "{shown:?}");
    assert_eq!(shown.posts[0].author_name.as_deref(), Some("Person 5"));
    assert_eq!(shown.posts[0].outcome, Some(DiscordPostOutcome::Waiting));
    assert_eq!(shown.posts[0].reply, Some(DiscordPostReply::Sent));
    let wire = serde_json::to_string(&shown).unwrap();
    assert!(
        !wire.contains(BODY) && !wire.contains(super::REPLY) && !wire.contains("1001"),
        "no text and no message ID: {wire}"
    );
    assert_eq!(
        lab.dump("discord_candidates"),
        before,
        "reading changes nothing"
    );
    let asked = lab.w.rig.requests().await;
    let _ = view(&lab);
    assert_eq!(
        lab.w.rig.requests().await,
        asked,
        "opening the screen asks Discord nothing"
    );

    let file = lab.w.rig.config_dir().join("config.toml");
    let mut text = std::fs::read_to_string(&file).unwrap();
    text.push_str("\n[discord.bindings.main.users.5]\nvisibility = \"blocked\"\n");
    std::fs::write(&file, text).unwrap();
    // The post was confirmed a moment ago: until the tick looks again it stays, and the tick looks
    // again once the confirmation is half as old as it may be.
    lab.w.rig.time.0.fetch_add(
        super::super::names::POST_DUE_MS + 1,
        std::sync::atomic::Ordering::SeqCst,
    );
    lab.w.tick().await;
    let hidden = view(&lab);
    assert!(hidden.posts.is_empty(), "{hidden:?}");
    assert!(hidden.waiting.is_empty(), "{hidden:?}");
    let wire = serde_json::to_string(&hidden).unwrap();
    assert!(!wire.contains("Person 5"), "{wire}");
}

// Given: a post the intake answered and the core confirmed visible, and a core whose tick cannot
//        look at it again
// When: more than the time a confirmation lasts passes
// Then: the post is no longer listed or counted: what cannot be confirmed is not shown
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_whose_confirmation_has_run_out_is_not_listed_or_counted() {
    use workbench_protocol::namespaces::settings::DiscordBindingStatus;
    let lab = Lab::new(Rules::default()).await;
    lab.w.rig.write_config(true, true);
    lab.w.rig.host.override_config(None);
    lab.w.baseline().await;
    lab.choose(Some(LEAD));
    lab.push(&[(1001, "5")]);
    let first = lab.reference(1001).await;
    lab.queued(&first).await;
    let _ = lab
        .w
        .rig
        .host
        .reply(&lab.w.rig.caller(), first, super::REPLY.into())
        .await;
    let project = workbench_protocol::ids::ProjectId::new("p1").unwrap();
    let view = |lab: &Lab| {
        lab.w.rig.host.refresh_status();
        match lab.w.rig.host.project_status(&project).binding_status {
            DiscordBindingStatus::Binding(view) => *view,
            other => panic!("a binding was expected: {other:?}"),
        }
    };
    assert_eq!(view(&lab).posts.len(), 1);
    lab.w.rig.time.0.fetch_add(
        super::super::names::POST_CONFIRMED_MS + 1,
        std::sync::atomic::Ordering::SeqCst,
    );
    let later = view(&lab);
    assert!(later.posts.is_empty(), "{later:?}");
    assert!(later.waiting.is_empty(), "{later:?}");
}

// Given: a post the agent answered itself, with no hand-off to any conversation, and one the
//        intake handed on and answered
// When: the owner's screen asks for the status
// Then: both are listed once each, the one answered on its own with no outcome and the other with
//       its candidate's; a post answered before the core started (never confirmed by it) is not
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_answered_without_a_hand_off_is_listed_beside_the_handed_on_ones() {
    use workbench_protocol::namespaces::settings::{DiscordBindingStatus, DiscordPostReply};
    let lab = Lab::new(Rules::default()).await;
    lab.w.rig.write_config(true, true);
    lab.w.rig.host.override_config(None);
    lab.w.baseline().await;
    lab.choose(Some(LEAD));
    lab.push(&[(1001, "5"), (1002, "6")]);
    let read = lab.read().await;
    let handed = ref_of(&read, "1001");
    let alone = ref_of(&read, "1002");
    lab.queued(&handed).await;
    for message in [&handed, &alone] {
        let _ = lab
            .w
            .rig
            .host
            .reply(&lab.w.rig.caller(), message.clone(), super::REPLY.into())
            .await;
    }
    let project = workbench_protocol::ids::ProjectId::new("p1").unwrap();
    lab.w.rig.host.refresh_status();
    let DiscordBindingStatus::Binding(view) =
        lab.w.rig.host.project_status(&project).binding_status
    else {
        panic!("a binding was expected");
    };
    assert_eq!(view.posts.len(), 2, "{view:?}");
    let authors: Vec<_> = view
        .posts
        .iter()
        .map(|post| post.author_name.as_deref())
        .collect();
    assert!(authors.contains(&Some("Person 5")) && authors.contains(&Some("Person 6")));
    assert!(
        view.posts
            .iter()
            .all(|post| post.reply == Some(DiscordPostReply::Sent))
    );
    assert_eq!(
        view.posts
            .iter()
            .filter(|post| post.outcome.is_some())
            .count(),
        1,
        "only the handed-on one has an outcome"
    );
}

// Given: a post handed to the lead the intake hands to now and answered, and one only answered
// When: the owner reads the screen, then chooses another conversation, then none
// Then: the post of the conversation chosen now has the ID that says so (the mark and its
//       candidate), the one only answered and the post of any other conversation do not and show
//       no candidate ID; nothing else of the post changes
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_post_handed_to_the_conversation_chosen_now_has_the_id_that_says_so() {
    use workbench_protocol::namespaces::settings::DISCORD_POST_ID_CHOSEN;
    let lab = Lab::on_screen("", "").await;
    lab.push(&[(1001, "5"), (1002, "6")]);
    let read = lab.read().await;
    let (handed, alone) = (ref_of(&read, "1001"), ref_of(&read, "1002"));
    let id = lab.queued(&handed).await;
    lab.taken(&id);
    lab.answered(&id, DiscordCandidateOutcome::Accepted, true);
    for message in [&handed, &alone] {
        let _ = lab
            .w
            .rig
            .host
            .reply(&lab.w.rig.caller(), message.clone(), super::REPLY.into())
            .await;
    }
    let by_author = |view: &workbench_protocol::namespaces::settings::DiscordBindingView,
                     name: &str| {
        view.posts
            .iter()
            .find(|post| post.author_name.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("{name} is listed: {view:?}"))
            .clone()
    };
    let shown = screen_of(&lab.w.rig.host);
    let chosen = by_author(&shown, "Person 5");
    assert_eq!(chosen.post_id, format!("{DISCORD_POST_ID_CHOSEN}{id}"));
    assert_eq!(by_author(&shown, "Person 6").post_id, "reply-1");

    // The owner has chosen another conversation and the ledger has not caught up yet: the candidate still
    // names the first one, so the post is not the conversation chosen now's.
    lab.edit_config(|text| text.replace(LEAD, "thread-other"));
    let window = screen_of(&lab.w.rig.host);
    assert_eq!(
        by_author(&window, "Person 5").post_id,
        "handed-0",
        "the post is still listed, as the earlier conversation's"
    );
    assert!(
        window
            .posts
            .iter()
            .all(|post| !post.post_id.starts_with(DISCORD_POST_ID_CHOSEN)),
        "{window:?}"
    );

    // The owner chooses another conversation: the ledger retires what waited for the first one, and the
    // post is the one the intake answered, with no candidate to name.
    lab.choose(Some("thread-other"));
    lab.w.rig.host.observe_saved();
    let moved = screen_of(&lab.w.rig.host);
    let earlier = by_author(&moved, "Person 5");
    assert!(
        !earlier.post_id.contains(&id) && !earlier.post_id.starts_with(DISCORD_POST_ID_CHOSEN),
        "{earlier:?}"
    );
    assert_eq!(
        (earlier.reply, &earlier.author_name),
        (chosen.reply, &chosen.author_name)
    );

    // And with none chosen the post is not the current conversation's either.
    lab.edit_config(|text| text.replace("lead_thread = \"thread-other\"\n", ""));
    lab.choose(None);
    lab.w.rig.host.observe_saved();
    let none = screen_of(&lab.w.rig.host);
    assert!(
        none.posts
            .iter()
            .all(|post| !post.post_id.starts_with(DISCORD_POST_ID_CHOSEN)),
        "{none:?}"
    );
}

// What the owner's screen shows of one binding, read the way the screen reads it.
fn screen_of(
    host: &std::sync::Arc<crate::discord::host::DiscordHost>,
) -> workbench_protocol::namespaces::settings::DiscordBindingView {
    use workbench_protocol::namespaces::settings::DiscordBindingStatus;
    host.refresh_status();
    let project = workbench_protocol::ids::ProjectId::new("p1").unwrap();
    match host.project_status(&project).binding_status {
        DiscordBindingStatus::Binding(view) => *view,
        other => panic!("a binding was expected: {other:?}"),
    }
}

fn waiting_count(view: &workbench_protocol::namespaces::settings::DiscordBindingView) -> u32 {
    view.waiting.iter().map(|w| w.count).sum()
}

impl Lab {
    /// A lab that runs under the owner's configuration file, as the owner's screen reads it, with
    /// a conversation to hand on to. `channel` and `tail` add to the parent channel's table and to
    /// the end of the file.
    async fn on_screen(channel: &str, tail: &str) -> Self {
        let lab = Self::writing().await;
        lab.w.rig.write_config(true, true);
        lab.edit_config(|text| {
            text.replace(
                "intake_thread = \"thread-intake\"\n",
                &format!("intake_thread = \"thread-intake\"\nlead_thread = \"{LEAD}\"\n"),
            )
            .replace(
                "auto_reply = true\n",
                &format!("auto_reply = true\n{channel}"),
            ) + tail
        });
        lab.w.rig.host.override_config(None);
        lab.w.baseline().await;
        lab.choose(Some(LEAD));
        lab
    }

    fn edit_config(&self, change: impl FnOnce(String) -> String) {
        let file = self.w.rig.config_dir().join("config.toml");
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, change(text)).unwrap();
    }

    fn block(&self, users: &[&str]) {
        self.edit_config(|mut text| {
            for user in users {
                text.push_str(&format!(
                    "\n[discord.bindings.main.users.{user}]\nvisibility = \"blocked\"\n"
                ));
            }
            text
        });
        // The owner saved a rule: the way the screen that saves it tells the core.
        self.w.rig.host.observe_saved();
    }
}

// Given: a post handed on and answered, and one only answered, both confirmed visible a moment ago
// When: the owner blocks both authors and the screen is read at once: no tick, no time passing
// Then: neither author's name, nor a post, nor a count is on the screen, on the way of a candidate
//       and on the way of a reply alone
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_is_not_shown_the_moment_its_author_is_blocked() {
    let lab = Lab::on_screen("", "").await;
    lab.push(&[(1001, "5"), (1002, "6")]);
    let read = lab.read().await;
    let (handed, alone) = (ref_of(&read, "1001"), ref_of(&read, "1002"));
    lab.queued(&handed).await;
    for message in [&handed, &alone] {
        let _ = lab
            .w
            .rig
            .host
            .reply(&lab.w.rig.caller(), message.clone(), super::REPLY.into())
            .await;
    }
    let shown = screen_of(&lab.w.rig.host);
    assert_eq!(shown.posts.len(), 2, "{shown:?}");
    assert_eq!(waiting_count(&shown), 1, "{shown:?}");

    lab.block(&["5", "6"]);
    let hidden = screen_of(&lab.w.rig.host);
    assert!(hidden.posts.is_empty(), "{hidden:?}");
    assert_eq!(waiting_count(&hidden), 0, "{hidden:?}");
    let wire = serde_json::to_string(&hidden).unwrap();
    assert!(!wire.contains("Person"), "{wire}");
}

// Given: a post of a followed thread, handed on and answered, whose thread's creator is ordinary
// When: the creator gets a role the owner blocks (the rules themselves are unchanged), and the
//       candidate is looked at again before its delivery
// Then: it is retired, and what was shown of it (the author, the thread's name) is gone from the
//       screen at once, not listed again as a post that was only answered
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_thread_found_hidden_before_a_delivery_is_not_shown_as_an_answered_post() {
    let lab = Lab::on_screen(
        "discover_public_threads = true\n",
        "\n[discord.bindings.main.guilds.100.roles.12]\nvisibility = \"blocked\"\n",
    )
    .await;
    let (_, message_ref) = lab.followed_thread("700901", "Roadmap", "11", "6").await;
    let id = lab.queued(&message_ref).await;
    let _ = lab
        .w
        .rig
        .host
        .reply(&lab.w.rig.caller(), message_ref, super::REPLY.into())
        .await;
    let shown = screen_of(&lab.w.rig.host);
    assert_eq!(shown.posts.len(), 1, "{shown:?}");
    assert_eq!(shown.posts[0].thread_name.as_deref(), Some("Roadmap"));

    lab.w.set_member_roles("100", "11", &["12"]);
    assert_eq!(
        lab.w.rig.host.recheck_candidate(&id).await,
        CandidateRecheck::Gone
    );
    assert_eq!(lab.state_of(&id), DiscordCandidateState::Retired);
    let hidden = screen_of(&lab.w.rig.host);
    assert!(hidden.posts.is_empty(), "{hidden:?}");
    let wire = serde_json::to_string(&hidden).unwrap();
    assert!(
        !wire.contains("Roadmap") && !wire.contains("Person"),
        "{wire}"
    );
}

// Given: a post answered under one assignment of the parent channel
// When: the channel is taken away and registered again (a new assignment) and the core confirms
//       the same post visible under it
// Then: nothing of the first assignment's reply is shown under the new one, not even once the post
//       is confirmed; the stored attempt (what stops a second reply) is read as it was
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_of_an_earlier_assignment_is_not_shown_under_the_new_one_and_the_ledger_stays() {
    let lab = Lab::on_screen("", "").await;
    lab.push(&[(1001, "5")]);
    let first = lab.reference(1001).await;
    let _ = lab
        .w
        .rig
        .host
        .reply(&lab.w.rig.caller(), first, super::REPLY.into())
        .await;
    let before = screen_of(&lab.w.rig.host);
    assert_eq!(before.posts.len(), 1, "{before:?}");
    assert_eq!(lab.w.rig.posts().await.len(), 1);

    let config = lab.w.rig.config_dir().join("config.toml");
    let kept = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, "include = [\"config.d/*.toml\"]\n").unwrap();
    lab.w.tick().await;
    std::fs::write(&config, kept).unwrap();
    lab.w.tick().await;
    lab.w.tick().await;

    // The new assignment's own look at the same post (a read cannot show a post from before its
    // baseline, so it is confirmed here as a tick or a proposal would).
    let now = lab.w.rig.host.live().remove(0).resolved;
    lab.w.rig.host.name_book().confirm_post(
        &config::DiscordId::try_from("1001").unwrap(),
        crate::discord::names::PostFact {
            guild: "100".into(),
            channel: "200".into(),
            thread: None,
            subscription: 0,
            generation: now.generation.get(),
            policy: now.policy.get(),
            author_name: Some("Person 5".into()),
            confirmed_ms: 0,
        },
        lab.w.rig.time.0.load(std::sync::atomic::Ordering::SeqCst),
    );
    let under_new = screen_of(&lab.w.rig.host);
    assert!(under_new.posts.is_empty(), "{under_new:?}");
    let wire = serde_json::to_string(&under_new).unwrap();
    assert!(!wire.contains("Person 5"), "{wire}");
    let kept = lab
        .w
        .rig
        .storage
        .handle()
        .discord_reply_attempts("200".into())
        .unwrap();
    assert_eq!(
        kept.len(),
        1,
        "the ledger that stops a second reply is read as it was"
    );
    assert_eq!(kept[0].target_message_id, "1001");
}

// Given: a candidate waiting for its conversation, and a core that restarted: the ledger is
//        there, what the core confirmed is not
// When: the screen is read before any tick (asking Discord nothing), and after one tick, with the
//       author visible, blocked, or the post not to be looked at
// Then: before: nothing is listed or counted; after: one is waiting when the author is visible
//       and none when it is blocked or when the look could not be made
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_candidate_waiting_across_a_restart_is_counted_once_a_tick_has_confirmed_its_post() {
    for case in ["visible", "blocked", "unknown"] {
        let lab = Lab::on_screen("", "").await;
        lab.push(&[(1001, "5")]);
        let reference = lab.reference(1001).await;
        let id = lab.queued(&reference).await;
        assert_eq!(waiting_count(&screen_of(&lab.w.rig.host)), 1);

        let restarted = lab.w.rig.restarted_host();
        let asked = lab.w.rig.requests().await;
        let closed = screen_of(&restarted);
        assert_eq!(waiting_count(&closed), 0, "{case}: {closed:?}");
        assert_eq!(
            lab.w.rig.requests().await,
            asked,
            "{case}: opening the screen asks Discord nothing"
        );
        match case {
            "blocked" => lab.block(&["5"]),
            "unknown" => {
                Mock::given(method("GET"))
                    .and(path("/api/v10/channels/200/messages/1001"))
                    .respond_with(ResponseTemplate::new(500))
                    .with_priority(1)
                    .mount(&lab.w.rig.server)
                    .await;
            }
            _ => {}
        }
        restarted.rotate_to(0);
        restarted.tick().await;
        let after = screen_of(&restarted);
        let expected = u32::from(case == "visible");
        assert_eq!(waiting_count(&after), expected, "{case}: {after:?}");
        if case != "blocked" {
            assert_eq!(
                lab.state_of(&id),
                DiscordCandidateState::Queued,
                "{case}: the look only confirms; nothing is delivered, retired or resumed"
            );
        }
    }
}

// Given: a candidate whose recorded outcome waits for the intake, handed on first, and after it
//        as many candidates as one tick looks at that the conversation took and has nothing left
//        to deliver for, and a core that restarted
// When: the first tick runs
// Then: the looks go to what waits: the waiting candidate is confirmed and counted at once, the
//       handed-on ones are not looked at, and the look at the posts of the latter is not asked
//       of Discord
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_candidate_that_is_done_with_takes_no_look_that_one_that_waits_needs() {
    use storage::discord_candidate::DiscordCandidateOutcome;
    let lab = Lab::on_screen("", "").await;
    let waiting = 1001;
    let done_with: Vec<u64> = (1002..=1005).collect();
    lab.push(&[(waiting, "5")]);
    for message in &done_with {
        lab.push(&[(*message, "6")]);
    }
    let read = lab.read().await;
    let first = lab.queued(&ref_of(&read, &waiting.to_string())).await;
    lab.taken(&first);
    lab.answered(&first, DiscordCandidateOutcome::Completed, false);
    let mut ids = Vec::new();
    for message in &done_with {
        let id = lab.queued(&ref_of(&read, &message.to_string())).await;
        lab.taken(&id);
        ids.push(id);
    }
    assert!(
        done_with.len() >= crate::discord::host::POST_RECONFIRMS_PER_TICK,
        "as many as one tick looks at (the unattended limit allows no more)"
    );

    let restarted = lab.w.rig.restarted_host();
    assert_eq!(waiting_count(&screen_of(&restarted)), 0);
    let asked = lab.w.rig.requests().await;
    restarted.rotate_to(0);
    restarted.tick().await;
    let after = screen_of(&restarted);
    assert_eq!(waiting_count(&after), 1, "{after:?}");
    assert_eq!(
        lab.w
            .rig
            .server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .skip(asked)
            .filter(|r| r.url.path().ends_with("/messages/1001"))
            .count(),
        1,
        "the waiting candidate's post was looked at"
    );
    for message in &done_with {
        let path = format!("/messages/{message}");
        assert_eq!(
            lab.w
                .rig
                .server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .skip(asked)
                .filter(|r| r.url.path().ends_with(&path))
                .count(),
            0,
            "a candidate there is nothing left to deliver for is not looked at again: {message}"
        );
    }
}

// Given: after a restart, a candidate whose outcome waits for the intake, a handed-on post the
//        intake answered (a reply sent) with nothing left to deliver, and handed-on posts nobody
//        answered
// When: the first tick runs
// Then: what waits is confirmed first, the answered post is looked at with what is left and is
//       listed again (its author, never its text), and the posts nobody answered are not fetched
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answered_post_is_listed_again_after_a_restart_and_an_unanswered_one_is_not_looked_at() {
    use storage::discord_candidate::DiscordCandidateOutcome;
    let lab = Lab::on_screen("", "").await;
    lab.push(&[
        (1001, "5"),
        (1002, "6"),
        (1003, "7"),
        (1004, "7"),
        (1005, "7"),
    ]);
    let read = lab.read().await;
    let mut ids = Vec::new();
    for message in 1001..=1005u64 {
        let id = lab.queued(&ref_of(&read, &message.to_string())).await;
        lab.taken(&id);
        ids.push(id);
    }
    lab.answered(&ids[0], DiscordCandidateOutcome::Completed, false);
    let _ = lab
        .w
        .rig
        .host
        .reply(
            &lab.w.rig.caller(),
            ref_of(&read, "1002"),
            super::REPLY.into(),
        )
        .await;
    assert_eq!(lab.w.rig.posts().await.len(), 1, "the reply was sent");

    let restarted = lab.w.rig.restarted_host();
    let closed = screen_of(&restarted);
    assert!(
        closed.posts.is_empty() && waiting_count(&closed) == 0,
        "{closed:?}"
    );
    let asked = lab.w.rig.requests().await;
    restarted.rotate_to(0);
    restarted.tick().await;
    let after = screen_of(&restarted);
    assert_eq!(waiting_count(&after), 1, "{after:?}");
    assert_eq!(after.posts.len(), 1, "{after:?}");
    assert_eq!(after.posts[0].author_name.as_deref(), Some("Person 6"));
    let wire = serde_json::to_string(&after).unwrap();
    assert!(
        !wire.contains(BODY) && !wire.contains(super::REPLY),
        "{wire}"
    );
    let requests = lab.w.rig.server.received_requests().await.unwrap();
    let looked_at = |message: u64| {
        let path = format!("/messages/{message}");
        requests
            .iter()
            .skip(asked)
            .filter(|r| r.url.path().ends_with(&path))
            .count()
    };
    assert_eq!(looked_at(1001), 1, "what waits");
    assert_eq!(looked_at(1002), 1, "the answered post");
    for message in 1003..=1005 {
        assert_eq!(looked_at(message), 0, "nobody answered {message}");
    }
}

// Given: after a restart (the conversation handed on to is not running), more candidates waiting
//        for their conversation than one tick looks at, all by an author who got a blocked role, a
//        post the intake
//        answered whose author is blocked, a visible one it answered after it, and posts nobody
//        answered
// When: two ticks run
// Then: each tick looks at what waits first and at no more than the limit; the visible answered
//       post is listed within the two ticks (the waiting ones do not take every look), the blocked
//       author is not listed or counted, and the posts nobody answered are not looked at
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_posts_that_cannot_be_shown_do_not_keep_an_answered_post_from_being_listed() {
    let lab = Lab::on_screen(
        "",
        "\n[discord.bindings.main.guilds.100.roles.12]\nvisibility = \"blocked\"\n",
    )
    .await;
    let limit = crate::discord::host::POST_RECONFIRMS_PER_TICK;
    let waiting: Vec<u64> = (1001..=1005).collect();
    assert!(waiting.len() > limit, "more than one tick looks at");
    for message in &waiting {
        lab.push(&[(*message, "5")]);
    }
    lab.push(&[(1006, "6"), (1007, "7"), (1008, "8"), (1009, "8")]);
    let read = lab.read().await;
    for message in 1006..=1009u64 {
        let id = lab.queued(&ref_of(&read, &message.to_string())).await;
        lab.taken(&id);
    }
    for message in &waiting {
        lab.queued(&ref_of(&read, &message.to_string())).await;
    }
    for message in [1006, 1007] {
        let _ = lab
            .w
            .rig
            .host
            .reply(
                &lab.w.rig.caller(),
                ref_of(&read, &message.to_string()),
                super::REPLY.into(),
            )
            .await;
    }
    assert_eq!(lab.w.rig.posts().await.len(), 2, "both replies were sent");

    let restarted = lab.w.rig.restarted_host();
    let closed = screen_of(&restarted);
    assert!(closed.posts.is_empty() && waiting_count(&closed) == 0);
    for member in ["5", "6"] {
        lab.w.set_member_roles("100", member, &["12"]);
    }
    let mut seen = Vec::new();
    for _ in 0..2 {
        let asked = lab.w.rig.requests().await;
        restarted.rotate_to(0);
        restarted.tick().await;
        let requests = lab.w.rig.server.received_requests().await.unwrap();
        let looked: Vec<u64> = requests
            .iter()
            .skip(asked)
            .filter_map(|r| {
                r.url
                    .path()
                    .rsplit_once("/messages/")
                    .and_then(|(_, id)| id.parse::<u64>().ok())
            })
            .collect();
        assert!(looked.len() <= limit, "no more than the limit: {looked:?}");
        let first = looked.iter().take_while(|m| waiting.contains(m)).count();
        assert!(
            looked[first..].iter().all(|m| !waiting.contains(m)),
            "what waits is looked at first: {looked:?}"
        );
        assert!(
            looked.iter().all(|m| (1001..=1007).contains(m)),
            "nobody answered 1008 and 1009: {looked:?}"
        );
        seen.extend(looked);
    }
    assert!(
        seen.contains(&1007),
        "the visible answered post was looked at: {seen:?}"
    );
    let after = screen_of(&restarted);
    assert_eq!(after.posts.len(), 1, "{after:?}");
    assert_eq!(after.posts[0].author_name.as_deref(), Some("Person 7"));
    assert_eq!(waiting_count(&after), 0, "blocked authors are not counted");
    let wire = serde_json::to_string(&after).unwrap();
    assert!(
        !wire.contains("Person 5") && !wire.contains("Person 6"),
        "{wire}"
    );
}

impl Lab {
    /// A lab whose owner has no automatic replies, with a titled conversation for the lead.
    async fn with_cards(title: Option<&str>) -> Self {
        let lab = Self::new(Rules::default()).await;
        set_flags(&lab.w, false, false);
        mount_writes(&lab.w).await;
        lab.choose(Some(LEAD));
        lab.titled(LEAD, title);
        lab
    }

    fn titled(&self, thread: &str, title: Option<&str>) {
        self.w
            .rig
            .storage
            .handle()
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: thread.into(),
                project_id: Some("p1".into()),
                project_root: Some(self.project()),
                title: title.map(str::to_owned),
                created_at_ns: 1,
                updated_at_ns: 1,
                ..Default::default()
            }])
            .unwrap();
    }

    /// The reply of the intake to `message_ref`, which waits for the owner; its card's whole input.
    async fn card_for(&self, message_ref: String, text: &str) -> Value {
        let answer = self
            .w
            .rig
            .host
            .reply(&self.w.rig.caller(), message_ref, text.into())
            .await;
        assert_eq!(status_text(answer), "awaiting_confirmation");
        assert_eq!(pending(&self.w).len(), 1);
        card_input(&self.w)
    }

    /// The owner rejects the one card that waits, and the reply lets go of its post: a new reply to
    /// the same post is refused until it has.
    async fn reject(&self) {
        let _ = decide(&self.w, sandbox::approval::ApprovalDecision::Deny).await;
        for _ in 0..500 {
            if self.w.rig.host.waiting_replies("s200") == Some(0) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the reply still holds its post after it was rejected");
    }
}

// Given: a post handed to the lead the owner chose, a post the intake only answers, and a lead whose
//        conversation is titled
// When: the intake's reply to each waits for the owner, by the reference a read gave and, for the
//       post whose terminal word the intake took, by the reference of the second look
// Then: the card of a handed-on post names the conversation and what it reported (`waiting` before a
//       word, `done` after it), the card of the post only answered has no such field, and nothing the
//       owner approves is different: the summary, the words and the one POST are what they would be
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_card_of_a_reply_to_a_handed_on_post_names_its_conversation_and_what_it_reported() {
    let lab = Lab::with_cards(Some("Release planning")).await;
    lab.push(&[(1001, "5"), (1002, "6")]);
    let read = lab.read().await;
    let (handed, alone) = (ref_of(&read, "1001"), ref_of(&read, "1002"));
    let id = lab.queued(&handed).await;

    let card = lab.card_for(handed.clone(), "WORDS-ONE").await;
    assert_eq!(
        card["handed_off"],
        json!({"conversation": "Release planning", "reported": "waiting"}),
        "{card}"
    );
    assert_eq!(pending(&lab.w)[0].summary, "Discord reply");
    lab.reject().await;

    lab.taken(&id);
    lab.answered(&id, DiscordCandidateOutcome::Completed, true);
    let again = lab.again(&id).await.expect("the post is shown");
    let card = lab.card_for(again, "WORDS-TWO").await;
    assert_eq!(
        card["handed_off"],
        json!({"conversation": "Release planning", "reported": "done"}),
        "{card}"
    );
    let keys: Vec<_> = card.as_object().unwrap().keys().cloned().collect();
    assert!(
        !keys
            .iter()
            .any(|key| key.contains("guild") || key.contains("channel")),
        "{keys:?}"
    );
    let shown = card.to_string();
    assert!(
        !shown.contains(LEAD) && !shown.contains(&id),
        "no ID: {shown}"
    );
    assert_eq!(
        decide(&lab.w, sandbox::approval::ApprovalDecision::Approve).await,
        Some(crate::discord::reply::ReplyStatus::Sent)
    );
    let posts = calls(&lab.w, "POST").await;
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].1["content"], "WORDS-TWO");

    let card = lab.card_for(alone, "WORDS-THREE").await;
    assert!(card.get("handed_off").is_none(), "{card}");
    lab.reject().await;
}

// Given: a post handed to the lead and taken by it, and then the owner chooses another conversation
// When: the intake's reply to the post waits for the owner
// Then: the card does not say the post was handed to the old conversation as if it were the one
//       chosen now, nor to the new one: it has no such field, and the reply is otherwise the same
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_handed_to_an_earlier_conversation_gets_no_line_on_the_card() {
    let lab = Lab::with_cards(Some("Release planning")).await;
    lab.titled("thread-another-lead", Some("Another"));
    lab.push(&[(1001, "5")]);
    let handed = lab.reference(1001).await;
    let id = lab.queued(&handed).await;
    lab.taken(&id);
    lab.answered(&id, DiscordCandidateOutcome::Accepted, true);
    assert!(
        lab.card_for(handed.clone(), "FIRST")
            .await
            .get("handed_off")
            .is_some(),
        "it is the chosen conversation's while it is chosen"
    );
    lab.reject().await;

    // The owner has chosen it and the ledger has not caught up yet: the candidate still names the first.
    lab.w.rig.host.override_lead(Some("thread-another-lead"));
    let window = lab.card_for(handed.clone(), "WINDOW").await;
    assert!(window.get("handed_off").is_none(), "{window}");
    lab.reject().await;

    lab.choose(Some("thread-another-lead"));
    let card = lab.card_for(handed, "SECOND").await;
    assert!(card.get("handed_off").is_none(), "{card}");
    assert_eq!(card["text"], "SECOND");
    lab.reject().await;
}

// Given: a handed-on post whose lead conversation has no title the screen can use
// When: its reply waits for the owner
// Then: the card has no line for it (a name the core does not have is never made up or replaced by an ID)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversation_without_a_usable_title_gets_no_line_on_the_card() {
    for title in [None, Some("  \n ")] {
        let lab = Lab::with_cards(title).await;
        lab.push(&[(1001, "5")]);
        let handed = lab.reference(1001).await;
        lab.queued(&handed).await;
        let card = lab.card_for(handed, "WORDS").await;
        assert!(card.get("handed_off").is_none(), "{title:?}: {card}");
        lab.reject().await;
    }
}

// Given: a post handed on in a followed thread, and then the thread unfollowed and followed again,
//        so that the message has a new reference under a new subscription
// When: the reply by the new reference waits for the owner
// Then: the candidate was named under the earlier subscription and the card has no line for it
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_named_under_an_earlier_subscription_of_its_thread_gets_no_line_on_the_card() {
    let lab = Lab::with_cards(Some("Release planning")).await;
    let (thread_ref, message_ref) = lab.followed_thread("700901", "Roadmap", "11", "6").await;
    let id = lab.queued(&message_ref).await;
    lab.taken(&id);
    lab.answered(&id, DiscordCandidateOutcome::Accepted, true);
    let card = lab.card_for(message_ref, "FIRST").await;
    assert_eq!(
        card["handed_off"]["conversation"], "Release planning",
        "a post of a followed thread is told like any other: {card}"
    );
    lab.reject().await;

    let caller = lab.w.rig.caller();
    json_of(lab.w.rig.host.subscribe(&caller, &thread_ref, false).await);
    json_of(lab.w.rig.host.subscribe(&caller, &thread_ref, true).await);
    let renewed = lab.thread_message_ref(&thread_ref).await;
    let answer = lab
        .w
        .rig
        .host
        .reply(&caller, renewed, "SECOND".into())
        .await;
    assert_eq!(status_text(answer), "awaiting_confirmation");
    let card = card_input(&lab.w);
    assert!(
        card.get("handed_off").is_none(),
        "the candidate belongs to the earlier subscription: {card}"
    );
    lab.reject().await;
}
