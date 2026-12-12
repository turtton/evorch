//! What the intake's history shows of the words a lead recorded: read through `ReadCommittedHistory`
//! on the indexed route, the legacy route and the live stream, from records the ledger and the
//! receipts really hold. The ledger is written with the storage handle's own operations; a delivered
//! receipt is the one the intake's run is given (`discord-outcome:<candidate>:<word>`).
use super::*;
use storage::discord_candidate::{
    DISCORD_OUTCOME_RECEIPT_PREFIX, DiscordCandidateClaim, DiscordCandidateEnqueue,
    DiscordCandidateIntake, DiscordCandidateOutcome, DiscordCandidatePost,
    DiscordCandidateProposal, DiscordCandidateReserve, DiscordCandidateSource,
    DiscordOutcomeRecord,
};

const INTAKE: &str = "thread-1";
const INTAKE_RUN: &str = "run-1";
const LEAD: &str = "thread-2";
const LEAD_RUN: &str = "run-2";
const PROJECT: &str = "/work/project";
const CORE: &str = "core-a";

fn intake() -> DiscordCandidateIntake {
    DiscordCandidateIntake {
        project_key: PROJECT.into(),
        intake_thread: INTAKE.into(),
    }
}

/// An intake with its lead conversation titled `title`.
fn fixture(title: &str) -> Fixture {
    let f = current_thread_fixture();
    f.thread(LEAD, LEAD_RUN, title);
    f.store
        .handle()
        .set_discord_candidate_route(intake(), Some(LEAD.into()))
        .unwrap();
    f
}

/// Proposes, reserves and delivers the candidate `n` of message `message` to the lead's run, as the
/// ledger does; returns its ID.
fn candidate(f: &Fixture, n: u128, message: &str) -> String {
    let h = f.store.handle();
    let proposal = DiscordCandidateProposal {
        intake: intake(),
        candidate_id: format!("dcand-{n:032x}"),
        intake_run_id: INTAKE_RUN.into(),
        post: DiscordCandidatePost {
            guild_id: "100".into(),
            channel_id: "200".into(),
            thread_id: None,
            message_id: message.into(),
            author_id: "5".into(),
            generation: 1,
            policy: 1,
            subscription: 0,
        },
        source: DiscordCandidateSource {
            call_id: format!("call-{message}"),
            result_ordinal: 4,
            result_block: 0,
            element: 1,
            match_ref: format!("ref-{message}"),
        },
    };
    let DiscordCandidateEnqueue::Queued { candidate_id } =
        h.enqueue_discord_candidate(proposal, 10).unwrap()
    else {
        panic!("not queued")
    };
    let reserved = h
        .reserve_discord_candidate(DiscordCandidateClaim {
            project_key: PROJECT.into(),
            lead_thread: LEAD.into(),
            core_epoch: CORE.into(),
        })
        .unwrap();
    let DiscordCandidateReserve::Reserved(reserved) = reserved.result else {
        panic!("not reserved")
    };
    assert_eq!(reserved.candidate_id, candidate_id);
    h.commit_discord_candidate_delivery(candidate_id.clone(), LEAD_RUN.into(), CORE.into(), 20)
        .unwrap();
    candidate_id
}

/// The lead records `word` for `id`, and the intake's run takes it at `at` (nanoseconds), which is
/// the receipt's time and so its place in the history.
fn deliver_outcome(f: &Fixture, id: &str, word: DiscordCandidateOutcome, at: i64) {
    let h = f.store.handle();
    h.record_discord_candidate_outcome(
        DiscordOutcomeRecord {
            candidate_id: id.into(),
            project_key: PROJECT.into(),
            lead_run_id: LEAD_RUN.into(),
            lead_thread: LEAD.into(),
            intake_run_id: INTAKE_RUN.into(),
            outcome: word,
        },
        30,
    )
    .unwrap();
    h.commit_discord_candidate_outcome_delivery(id.into(), word, INTAKE_RUN.into(), at / 1_000_000)
        .unwrap();
    outcome_receipt(f, id, word, INTAKE, at, storage::HostInputStatus::Delivered);
}

fn outcome_receipt(
    f: &Fixture,
    id: &str,
    word: DiscordCandidateOutcome,
    destination: &str,
    at: i64,
    status: storage::HostInputStatus,
) {
    f.store
        .handle()
        .append_host_input_accepted(
            &[],
            &[],
            None,
            &storage::HostInputReceipt {
                provenance: storage::HostInputProvenance::DiscordOutcome {
                    candidate_id: id.into(),
                    outcome: word.as_str().into(),
                    destination_thread_id: destination.into(),
                },
                prompt_id: format!("{DISCORD_OUTCOME_RECEIPT_PREFIX}{id}:{}", word.as_str()),
                run_id: INTAKE_RUN.into(),
                root_run_id: INTAKE_RUN.into(),
                text: String::new(),
                status,
                reason: None,
                accepted_at_ns: at,
                status_at_ns: at,
                evidence_id: None,
            },
        )
        .unwrap();
}

fn say(f: &Fixture, at: u64, text: &str) {
    saved_event(
        f,
        at,
        MessageEvent::MessageCompleted {
            run_id: INTAKE_RUN.into(),
            text: text.into(),
        },
    );
}

fn stream(f: &Fixture, limit: u32) -> Vec<CommittedMessage> {
    let mut rows = Vec::new();
    let mut cursor = None;
    loop {
        let read = page(f, cursor, limit);
        rows.extend(read.items);
        let Some(next) = read.next_cursor else {
            return rows;
        };
        cursor = Some(next);
    }
}

fn shown(rows: &[CommittedMessage]) -> Vec<(MessageRole, String)> {
    rows.iter()
        .map(|row| {
            let MessageContent::Inline { text } = &row.content else {
                panic!("a row of this test is inline")
            };
            (row.role, text.clone())
        })
        .collect()
}

fn notice(name: &str, word: &str) -> (MessageRole, String) {
    (MessageRole::Notice, format!("Reported by {name}: {word}"))
}

fn restart(f: Fixture) -> Fixture {
    let Fixture {
        rt,
        dir,
        store,
        runtime,
        host,
    } = f;
    drop((host, runtime, store));
    let (runtime, store) = common::runtime_with_store_and_bus_capacity(dir.path(), 64);
    let host = common::host_with_project(&rt, runtime.clone(), dir.path());
    Fixture {
        rt,
        dir,
        store,
        runtime,
        host,
    }
}

// Given: two deliveries of recorded words between the intake's own messages, a human message that
//        says exactly what a report says, and a lead conversation with a title
// When: the intake's history is read on the indexed route, on the legacy route and after a restart
// Then: each word is a Notice of the report sentence where the intake took it, the two of one
//       delivery in the order of their words, the human message stays the user's own and nothing is
//       numbered twice or twice the same on any route
#[test]
fn recorded_words_are_notices_of_the_intake_history_on_every_route_and_after_a_restart() {
    let f = fixture("Release planning");
    let first = candidate(&f, 1, "901");
    let second = candidate(&f, 2, "902");
    say(&f, 10, "m10");
    receipt(
        &f.store,
        INTAKE_RUN,
        "human-1",
        "ask",
        15,
        storage::HostInputStatus::Delivered,
    );
    say(&f, 20, "m20");
    // One delivery of two candidates: the order inside it is the order of the receipts' ids.
    deliver_outcome(&f, &second, DiscordCandidateOutcome::Declined, 25);
    deliver_outcome(&f, &first, DiscordCandidateOutcome::Accepted, 25);
    deliver_outcome(&f, &first, DiscordCandidateOutcome::Completed, 25);
    let lookalike = "Reported by Release planning: Done";
    receipt(
        &f.store,
        INTAKE_RUN,
        "human-2",
        lookalike,
        28,
        storage::HostInputStatus::Delivered,
    );
    say(&f, 30, "m30");
    // A later delivery.
    let third = candidate(&f, 3, "903");
    deliver_outcome(&f, &third, DiscordCandidateOutcome::Completed, 35);
    say(&f, 40, "m40");

    let user = |text: &str| (MessageRole::User, text.to_owned());
    let assistant = |text: &str| (MessageRole::Assistant, text.to_owned());
    let expected = vec![
        assistant("m10"),
        user("ask"),
        assistant("m20"),
        notice("Release planning", "In progress"),
        notice("Release planning", "Done"),
        notice("Release planning", "Declined"),
        user(lookalike),
        assistant("m30"),
        notice("Release planning", "Done"),
        assistant("m40"),
    ];
    let read = |f: &Fixture, limit: u32| {
        let rows = stream(f, limit);
        assert_eq!(
            rows.iter().map(|row| row.index.get()).collect::<Vec<_>>(),
            (0..rows.len() as u64).collect::<Vec<_>>()
        );
        rows
    };

    rebuild(&f);
    let indexed = read(&f, 1);
    assert_eq!(
        f.host.projection().history_route(),
        Some(HistoryRoute::Indexed)
    );
    assert_eq!(shown(&indexed), expected);
    assert_eq!(
        shown(&read(&f, 4)),
        expected,
        "the page size is no part of the order"
    );

    dirty(&f);
    let legacy = read(&f, 3);
    assert!(matches!(
        f.host.projection().history_route(),
        Some(HistoryRoute::Legacy(_))
    ));
    assert_eq!(legacy, indexed);

    let f = restart(f);
    rebuild(&f);
    let again = read(&f, 2);
    assert_eq!(
        f.host.projection().history_route(),
        Some(HistoryRoute::Indexed)
    );
    assert_eq!(again, indexed);
    // The same text a person typed is still the person's message and not a row of the screen.
    assert!(again.iter().any(|row| row.role == MessageRole::User
        && row.content
            == MessageContent::Inline {
                text: lookalike.into()
            }));
}

// Given: a subscription to the intake's history
// When: the intake takes a recorded word
// Then: the stream carries the same Notice, at the index the history reads for it
#[test]
fn a_word_the_intake_takes_arrives_on_the_stream_as_the_notice_the_history_reads() {
    let f = fixture("Release planning");
    let id = candidate(&f, 1, "901");
    let mut sub = f.subscribe();
    say(&f, 10, "m10");
    let first = next_message(&f, &mut sub);
    assert_eq!(first.role, MessageRole::Assistant);
    deliver_outcome(&f, &id, DiscordCandidateOutcome::Accepted, 20);
    f.runtime
        .event_bus()
        .emit(Event::new(event_bus::LifecycleEvent::HostInputDelivered {
            run_id: INTAKE_RUN.into(),
            prompt_id: format!(
                "{DISCORD_OUTCOME_RECEIPT_PREFIX}{id}:{}",
                DiscordCandidateOutcome::Accepted.as_str()
            ),
        }));
    let live = next_message(&f, &mut sub);
    assert_eq!(live.role, MessageRole::Notice);
    assert_eq!(
        shown(std::slice::from_ref(&live)),
        vec![notice("Release planning", "In progress")]
    );
    assert_eq!(live.index.get(), 1);
    assert_eq!(messages_of(&f), vec![first, live]);
}

fn messages_of(f: &Fixture) -> Vec<CommittedMessage> {
    stream(f, 50)
}

// Given: receipts the ledger does not stand behind: for another conversation, for a candidate it
//        does not know, for a word its run did not take, and one not delivered
// When: the intake's history is read on both routes
// Then: none of them is a row, and the history is only what it was
#[test]
fn a_receipt_the_ledger_does_not_confirm_shows_nothing() {
    let f = fixture("Release planning");
    let id = candidate(&f, 1, "901");
    say(&f, 10, "m10");
    let word = DiscordCandidateOutcome::Completed;
    // The ledger knows the word (recorded, taken by the intake), but the receipt names another
    // conversation as its destination.
    f.store
        .handle()
        .record_discord_candidate_outcome(
            DiscordOutcomeRecord {
                candidate_id: id.clone(),
                project_key: PROJECT.into(),
                lead_run_id: LEAD_RUN.into(),
                lead_thread: LEAD.into(),
                intake_run_id: INTAKE_RUN.into(),
                outcome: word,
            },
            30,
        )
        .unwrap();
    f.store
        .handle()
        .commit_discord_candidate_outcome_delivery(id.clone(), word, INTAKE_RUN.into(), 1)
        .unwrap();
    outcome_receipt(
        &f,
        &id,
        word,
        "thread-elsewhere",
        15,
        storage::HostInputStatus::Delivered,
    );
    // A candidate no ledger row has.
    let unknown = "dcand-00000000000000000000000000000fff";
    outcome_receipt(
        &f,
        unknown,
        word,
        INTAKE,
        16,
        storage::HostInputStatus::Delivered,
    );
    // A word nobody recorded for a candidate that exists.
    outcome_receipt(
        &f,
        &id,
        DiscordCandidateOutcome::Declined,
        INTAKE,
        17,
        storage::HostInputStatus::Delivered,
    );
    // A receipt that was never delivered.
    let other = candidate(&f, 2, "902");
    f.store
        .handle()
        .record_discord_candidate_outcome(
            DiscordOutcomeRecord {
                candidate_id: other.clone(),
                project_key: PROJECT.into(),
                lead_run_id: LEAD_RUN.into(),
                lead_thread: LEAD.into(),
                intake_run_id: INTAKE_RUN.into(),
                outcome: word,
            },
            30,
        )
        .unwrap();
    f.store
        .handle()
        .commit_discord_candidate_outcome_delivery(other.clone(), word, INTAKE_RUN.into(), 1)
        .unwrap();
    outcome_receipt(
        &f,
        &other,
        word,
        INTAKE,
        18,
        storage::HostInputStatus::Accepted,
    );
    say(&f, 20, "m20");

    let expected = vec![
        (MessageRole::Assistant, "m10".to_owned()),
        (MessageRole::Assistant, "m20".to_owned()),
    ];
    rebuild(&f);
    assert_eq!(shown(&stream(&f, 1)), expected);
    dirty(&f);
    assert_eq!(shown(&stream(&f, 1)), expected);
}

// Given: a delivered word of a lead conversation that was deleted
// When: the intake's history is read on both routes
// Then: it is no row
#[test]
fn a_word_of_a_deleted_lead_conversation_shows_nothing() {
    let f = fixture("Release planning");
    let id = candidate(&f, 3, "903");
    say(&f, 10, "m10");
    deliver_outcome(&f, &id, DiscordCandidateOutcome::Completed, 19);
    say(&f, 20, "m20");
    let expected = vec![
        (MessageRole::Assistant, "m10".to_owned()),
        (
            MessageRole::Notice,
            "Reported by Release planning: Done".to_owned(),
        ),
        (MessageRole::Assistant, "m20".to_owned()),
    ];
    rebuild(&f);
    assert_eq!(shown(&stream(&f, 1)), expected, "before it is deleted");
    let sql = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
    sql.execute(
        "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES (?1,'family',1)",
        [LEAD],
    )
    .unwrap();
    drop(sql);
    let expected = vec![expected[0].clone(), expected[2].clone()];
    rebuild(&f);
    assert_eq!(shown(&stream(&f, 1)), expected);
    dirty(&f);
    assert_eq!(shown(&stream(&f, 1)), expected);
}

// Given: a lead conversation whose title has a line break and a masked secret shape, and one with none
// When: the intake's history is read
// Then: the sentence is one clean line, and a conversation without a title is named Untitled
#[test]
fn the_conversation_is_named_by_one_clean_line_of_its_title() {
    let f = fixture("Release\nplanning");
    let id = candidate(&f, 1, "901");
    deliver_outcome(&f, &id, DiscordCandidateOutcome::Completed, 5);
    say(&f, 10, "m10");
    assert_eq!(shown(&stream(&f, 5))[0], notice("Release planning", "Done"));
    let f = fixture("   ");
    let id = candidate(&f, 1, "901");
    deliver_outcome(&f, &id, DiscordCandidateOutcome::Completed, 5);
    say(&f, 10, "m10");
    assert_eq!(shown(&stream(&f, 5))[0], notice("Untitled", "Done"));
}
