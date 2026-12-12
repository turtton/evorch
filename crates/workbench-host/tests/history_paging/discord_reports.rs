//! What the intake's history shows of the words a lead recorded: read through `ReadCommittedHistory`
//! on the indexed route, the legacy route and the live stream, from records the ledger and the
//! receipts really hold. The ledger is written with the storage handle's own operations; a delivered
//! receipt is the one the intake's run is given (`discord-outcome:<candidate>:<word>`).
use super::*;
use storage::discord_candidate::{
    DISCORD_CANDIDATE_RECEIPT_PREFIX, DISCORD_OUTCOME_RECEIPT_PREFIX, DiscordCandidateAnnouncement,
    DiscordCandidateClaim, DiscordCandidateEnqueue, DiscordCandidateIntake,
    DiscordCandidateOutcome, DiscordCandidatePost, DiscordCandidateProposal,
    DiscordCandidateReserve, DiscordCandidateSource, DiscordOutcomeRecord,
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

/// What a subscription says next about the history: a committed row, or that it must be read again.
enum Heard {
    Row(Box<CommittedMessage>),
    Resync,
}

fn hear(f: &Fixture, sub: &mut workbench_host::subscriptions::Subscription) -> Heard {
    f.rt.block_on(async {
        let wait = async {
            loop {
                match sub.recv().await.expect("open subscription").event {
                    UiEvent::Conversation(ConversationEvent::MessageCommitted { message }) => {
                        break Heard::Row(Box::new(message));
                    }
                    UiEvent::Projection(ProjectionEvent::ResyncRequired { .. }) => {
                        break Heard::Resync;
                    }
                    _ => {}
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .expect("the stream says something")
    })
}

/// The next `count` committed rows of the stream; a request to read again is a failure.
fn rows_heard(
    f: &Fixture,
    sub: &mut workbench_host::subscriptions::Subscription,
    count: usize,
) -> Vec<CommittedMessage> {
    (0..count)
        .map(|_| match hear(f, sub) {
            Heard::Row(row) => *row,
            Heard::Resync => panic!("the stream asked for a new read"),
        })
        .collect()
}

fn refresh(f: &Fixture) {
    f.host.projection().refresh().unwrap();
}

/// The delivered receipt of a human message of the intake.
fn human(f: &Fixture, id: &str, text: &str, at: i64) {
    receipt(
        &f.store,
        INTAKE_RUN,
        id,
        text,
        at,
        storage::HostInputStatus::Delivered,
    );
}

// Given: a subscription to the intake's history that is up before anything is written, then two
//        deliveries of recorded words (one of three words) between the intake's own messages, and a
//        human message that says exactly what a report says, with a read between the two halves
// When: the stream is heard
// Then: it carries every row once, as the same Notice, User and Assistant rows at the same indices
//       as the indexed and the legacy history read them: nothing is missing, repeated or numbered
//       differently
#[test]
fn the_stream_carries_the_words_and_the_lookalike_as_the_history_reads_them() {
    let f = fixture("Release planning");
    let first = candidate(&f, 1, "901");
    let second = candidate(&f, 2, "902");
    let third = candidate(&f, 3, "903");
    let mut sub = f.subscribe();
    refresh(&f);
    say(&f, 10, "m10");
    human(&f, "human-1", "ask", 15);
    say(&f, 20, "m20");
    deliver_outcome(&f, &second, DiscordCandidateOutcome::Declined, 25);
    deliver_outcome(&f, &first, DiscordCandidateOutcome::Accepted, 25);
    deliver_outcome(&f, &first, DiscordCandidateOutcome::Completed, 25);
    refresh(&f);
    let mut heard = rows_heard(&f, &mut sub, 6);
    let lookalike = "Reported by Release planning: Done";
    human(&f, "human-2", lookalike, 28);
    say(&f, 30, "m30");
    deliver_outcome(&f, &third, DiscordCandidateOutcome::Completed, 35);
    say(&f, 40, "m40");
    refresh(&f);
    heard.extend(rows_heard(&f, &mut sub, 4));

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
    heard.sort_by_key(|row| row.index.get());
    assert_eq!(
        heard.iter().map(|row| row.index.get()).collect::<Vec<_>>(),
        (0..expected.len() as u64).collect::<Vec<_>>(),
        "every index once"
    );
    assert_eq!(shown(&heard), expected);
    rebuild(&f);
    assert_eq!(heard, stream(&f, 3), "the indexed history");
    dirty(&f);
    assert_eq!(heard, stream(&f, 4), "the legacy history");
}

// Given: a stream that carried the first words, and then a restart
// When: the history is read again and a new subscription hears what is recorded after it
// Then: the rows read and the rows heard make the whole history, each once, with the words that
//       were already shown not shown again
#[test]
fn a_restart_joins_the_history_read_again_and_the_stream_without_a_gap_or_a_repeat() {
    let f = fixture("Release planning");
    let first = candidate(&f, 1, "901");
    let second = candidate(&f, 2, "902");
    let mut sub = f.subscribe();
    refresh(&f);
    say(&f, 10, "m10");
    deliver_outcome(&f, &first, DiscordCandidateOutcome::Accepted, 20);
    refresh(&f);
    let before = rows_heard(&f, &mut sub, 2);
    drop(sub);

    let f = restart(f);
    rebuild(&f);
    let read = stream(&f, 2);
    assert_eq!(read, before, "what was heard is what the history reads");
    let mut sub = f.subscribe();
    refresh(&f);
    say(&f, 30, "m30");
    deliver_outcome(&f, &second, DiscordCandidateOutcome::Declined, 35);
    deliver_outcome(&f, &first, DiscordCandidateOutcome::Completed, 35);
    say(&f, 40, "m40");
    refresh(&f);
    let after = rows_heard(&f, &mut sub, 4);
    let joined: Vec<_> = read.into_iter().chain(after).collect();
    assert_eq!(
        joined.iter().map(|row| row.index.get()).collect::<Vec<_>>(),
        (0..6).collect::<Vec<_>>(),
        "no gap and no repeat"
    );
    assert_eq!(
        shown(&joined),
        vec![
            (MessageRole::Assistant, "m10".to_owned()),
            notice("Release planning", "In progress"),
            (MessageRole::Assistant, "m30".to_owned()),
            notice("Release planning", "Done"),
            notice("Release planning", "Declined"),
            (MessageRole::Assistant, "m40".to_owned()),
        ]
    );
    rebuild(&f);
    assert_eq!(joined, stream(&f, 3), "the history now");
}

// Given: a stream that carried a recorded word and a row after it, and then the ledger no longer
//        stands behind the word (what retention leaves of a deleted conversation's candidates), so the
//        history no longer reads it
// When: the intake says something more
// Then: the stream either asks for a new read or numbers the row as the history does: it never
//       goes on counting the word that is gone
#[test]
fn a_word_the_ledger_stops_standing_behind_is_not_counted_by_the_stream_any_more() {
    let f = fixture("Release planning");
    let id = candidate(&f, 1, "901");
    let mut sub = f.subscribe();
    refresh(&f);
    say(&f, 10, "m10");
    deliver_outcome(&f, &id, DiscordCandidateOutcome::Accepted, 20);
    say(&f, 25, "m25");
    refresh(&f);
    let before = rows_heard(&f, &mut sub, 3);
    assert_eq!(before[1].role, MessageRole::Notice);
    assert_eq!(
        before[2].index.get(),
        2,
        "the word is counted, as it is read now"
    );

    let sql = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
    sql.execute(
        "DELETE FROM discord_candidate_outcomes WHERE candidate_id = ?1",
        [&id],
    )
    .unwrap();
    drop(sql);
    say(&f, 30, "m30");
    refresh(&f);
    rebuild(&f);
    let history = stream(&f, 5);
    assert_eq!(
        shown(&history),
        vec![
            (MessageRole::Assistant, "m10".to_owned()),
            (MessageRole::Assistant, "m25".to_owned()),
            (MessageRole::Assistant, "m30".to_owned()),
        ]
    );
    match hear(&f, &mut sub) {
        Heard::Resync => {}
        Heard::Row(row) => assert_eq!(
            *row,
            history[row.index.get() as usize],
            "numbered as the history numbers it"
        ),
    }
}

// ---- the lead's own history: the notice of the candidate it was told ----

fn lead_page(f: &Fixture, cursor: Option<PageCursor>, limit: u32) -> Page<CommittedMessage> {
    let QueryReply::Conversation(ConversationReply::CommittedHistory(page)) =
        f.query(Query::Conversation(
            ConversationQuery::ReadCommittedHistory(ReadCommittedHistory {
                direction: Default::default(),
                thread: ThreadId::new(LEAD).unwrap(),
                run: None,
                page: PageRequest { cursor, limit },
            }),
        ))
    else {
        panic!()
    };
    page
}

fn lead_stream(f: &Fixture, limit: u32) -> Vec<CommittedMessage> {
    let mut rows = Vec::new();
    let mut cursor = None;
    loop {
        let read = lead_page(f, cursor, limit);
        rows.extend(read.items);
        let Some(next) = read.next_cursor else {
            return rows;
        };
        cursor = Some(next);
    }
}

fn lead_says(f: &Fixture, at: u64, text: &str) {
    saved_event(
        f,
        at,
        MessageEvent::MessageCompleted {
            run_id: LEAD_RUN.into(),
            text: text.into(),
        },
    );
}

/// What the lead was told of candidate `n` of message `message`: the text the runtime builds from the
/// ledger's own record of it.
fn told(n: u128, message: &str) -> String {
    runtime::discord_candidates::candidate_body(&DiscordCandidateAnnouncement {
        candidate_id: format!("dcand-{n:032x}"),
        intake_thread: INTAKE.into(),
        intake_run_id: INTAKE_RUN.into(),
        source: DiscordCandidateSource {
            call_id: format!("call-{message}"),
            result_ordinal: 4,
            result_block: 0,
            element: 1,
            match_ref: format!("ref-{message}"),
        },
    })
    .unwrap()
}

fn told_row(n: u128, message: &str) -> (MessageRole, String) {
    (MessageRole::Notice, told(n, message))
}

/// The receipt the lead's run is given when it takes candidate `id` (what the adoption writes),
/// delivered at `at` nanoseconds.
fn candidate_receipt(f: &Fixture, id: &str, at: i64) {
    f.store
        .handle()
        .append_host_input_accepted(
            &[],
            &[],
            None,
            &storage::HostInputReceipt {
                provenance: storage::HostInputProvenance::DiscordCandidate {
                    candidate_id: id.into(),
                    destination_thread_id: LEAD.into(),
                },
                prompt_id: format!("{DISCORD_CANDIDATE_RECEIPT_PREFIX}{id}"),
                run_id: LEAD_RUN.into(),
                root_run_id: LEAD_RUN.into(),
                text: String::new(),
                status: storage::HostInputStatus::Delivered,
                reason: None,
                accepted_at_ns: at,
                status_at_ns: at,
                evidence_id: None,
            },
        )
        .unwrap();
}

fn lead_human(f: &Fixture, id: &str, text: &str, at: i64) {
    receipt(
        &f.store,
        LEAD_RUN,
        id,
        text,
        at,
        storage::HostInputStatus::Delivered,
    );
}

/// Candidate `n` of message `message`, proposed, reserved, delivered to the lead's run and shown in
/// its history at `at`.
fn handed(f: &Fixture, n: u128, message: &str, at: i64) -> String {
    let id = candidate(f, n, message);
    candidate_receipt(f, &id, at);
    id
}

// Given: three candidates the lead's run took (two in one delivery), a message of the owner that says
//        exactly what the first notice says, and the lead's own messages between them
// When: the lead's history is read on the indexed route, on the legacy route and after a restart
// Then: each notice is a Notice of exactly the words the runtime tells the lead, where the run took it,
//       the two of one delivery in the order of their receipts, the owner's message stays the owner's
//       and nothing is numbered twice or twice the same on any route
#[test]
fn the_candidates_a_lead_took_are_notices_of_its_history_on_every_route_and_after_a_restart() {
    let f = fixture("Release planning");
    lead_says(&f, 10, "m10");
    handed(&f, 1, "901", 15);
    lead_human(&f, "human-1", "ask", 18);
    lead_says(&f, 20, "m20");
    handed(&f, 2, "902", 25);
    handed(&f, 3, "903", 25);
    lead_human(&f, "human-2", &told(1, "901"), 28);
    lead_says(&f, 30, "m30");

    let user = |text: &str| (MessageRole::User, text.to_owned());
    let assistant = |text: &str| (MessageRole::Assistant, text.to_owned());
    let expected = vec![
        assistant("m10"),
        told_row(1, "901"),
        user("ask"),
        assistant("m20"),
        told_row(2, "902"),
        told_row(3, "903"),
        user(&told(1, "901")),
        assistant("m30"),
    ];
    let read = |f: &Fixture, limit: u32| {
        let rows = lead_stream(f, limit);
        assert_eq!(
            rows.iter().map(|row| row.index.get()).collect::<Vec<_>>(),
            (0..rows.len() as u64).collect::<Vec<_>>()
        );
        rows
    };

    rebuild_run(&f, LEAD_RUN);
    let indexed = read(&f, 1);
    assert_eq!(
        f.host.projection().history_route(),
        Some(HistoryRoute::Indexed)
    );
    assert_eq!(shown(&indexed), expected);
    assert_eq!(
        shown(&read(&f, 3)),
        expected,
        "the page size is no part of the order"
    );

    dirty_run(&f, LEAD_RUN);
    let legacy = read(&f, 3);
    assert!(matches!(
        f.host.projection().history_route(),
        Some(HistoryRoute::Legacy(_))
    ));
    assert_eq!(legacy, indexed);

    let f = restart(f);
    rebuild_run(&f, LEAD_RUN);
    let again = read(&f, 2);
    assert_eq!(
        f.host.projection().history_route(),
        Some(HistoryRoute::Indexed)
    );
    assert_eq!(again, indexed);
    assert!(
        again.iter().any(|row| row.role == MessageRole::User
            && row.content
                == MessageContent::Inline {
                    text: told(1, "901")
                }),
        "the same words typed by the owner are still the owner's message"
    );
}

// Given: the lead's history, and receipts the ledger does not stand behind: for a candidate that is not
//        the lead's, of a run that did not take it, for another conversation, with a receipt ID that is
//        not the candidate's own, one not delivered, one of an intake that was deleted, and a candidate
//        retired since (its author was blocked or the lead was changed)
// When: the lead's history is read on both routes
// Then: none of them is a row, and the history is only what the lead said
#[test]
fn a_receipt_the_ledger_does_not_confirm_is_no_notice_of_the_lead() {
    let f = fixture("Release planning");
    lead_says(&f, 10, "m10");
    // A candidate delivered to the lead whose receipt names another conversation.
    let elsewhere = candidate(&f, 1, "901");
    f.store
        .handle()
        .append_host_input_accepted(
            &[],
            &[],
            None,
            &storage::HostInputReceipt {
                provenance: storage::HostInputProvenance::DiscordCandidate {
                    candidate_id: elsewhere.clone(),
                    destination_thread_id: "thread-elsewhere".into(),
                },
                prompt_id: format!("{DISCORD_CANDIDATE_RECEIPT_PREFIX}{elsewhere}"),
                run_id: LEAD_RUN.into(),
                root_run_id: LEAD_RUN.into(),
                text: String::new(),
                status: storage::HostInputStatus::Delivered,
                reason: None,
                accepted_at_ns: 12,
                status_at_ns: 12,
                evidence_id: None,
            },
        )
        .unwrap();
    // A receipt for a candidate no ledger row has.
    candidate_receipt(&f, "dcand-00000000000000000000000000000fff", 13);
    // A receipt that was never delivered.
    let undelivered = candidate(&f, 2, "902");
    f.store
        .handle()
        .append_host_input_accepted(
            &[],
            &[],
            None,
            &storage::HostInputReceipt {
                provenance: storage::HostInputProvenance::DiscordCandidate {
                    candidate_id: undelivered.clone(),
                    destination_thread_id: LEAD.into(),
                },
                prompt_id: format!("{DISCORD_CANDIDATE_RECEIPT_PREFIX}{undelivered}"),
                run_id: LEAD_RUN.into(),
                root_run_id: LEAD_RUN.into(),
                text: String::new(),
                status: storage::HostInputStatus::Accepted,
                reason: None,
                accepted_at_ns: 14,
                status_at_ns: 14,
                evidence_id: None,
            },
        )
        .unwrap();
    // A candidate retired after the lead was told (its author is held quiet since).
    let retired = handed(&f, 3, "903", 16);
    assert!(f.store.handle().retire_discord_candidate(retired).unwrap());
    // A candidate of an intake that was deleted.
    handed(&f, 4, "904", 17);
    let sql = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
    sql.execute(
        "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES (?1,'family',1)",
        [INTAKE],
    )
    .unwrap();
    drop(sql);
    lead_says(&f, 20, "m20");

    let expected = vec![
        (MessageRole::Assistant, "m10".to_owned()),
        (MessageRole::Assistant, "m20".to_owned()),
    ];
    rebuild_run(&f, LEAD_RUN);
    assert_eq!(shown(&lead_stream(&f, 1)), expected);
    dirty_run(&f, LEAD_RUN);
    assert_eq!(shown(&lead_stream(&f, 1)), expected);
}

// Given: a subscription to the lead's history that is up before anything is written, then candidates the
//        lead took (two in one delivery) between its own messages, an owner's message that says what a
//        notice says, with a read between the two halves
// When: the stream is heard
// Then: it carries every row once, as the same Notice, User and Assistant rows at the same indices as the
//       indexed and the legacy history read them
#[test]
fn the_stream_carries_the_candidates_a_lead_took_as_the_history_reads_them() {
    let f = fixture("Release planning");
    let mut sub = f.subscribe();
    refresh(&f);
    lead_says(&f, 10, "m10");
    handed(&f, 1, "901", 15);
    lead_human(&f, "human-1", "ask", 18);
    lead_says(&f, 20, "m20");
    handed(&f, 2, "902", 25);
    handed(&f, 3, "903", 25);
    refresh(&f);
    let mut heard = rows_heard(&f, &mut sub, 6);
    lead_human(&f, "human-2", &told(1, "901"), 28);
    lead_says(&f, 30, "m30");
    refresh(&f);
    heard.extend(rows_heard(&f, &mut sub, 2));

    heard.sort_by_key(|row| row.index.get());
    assert_eq!(
        heard.iter().map(|row| row.index.get()).collect::<Vec<_>>(),
        (0..8).collect::<Vec<_>>(),
        "every index once"
    );
    assert_eq!(
        shown(&heard),
        vec![
            (MessageRole::Assistant, "m10".to_owned()),
            told_row(1, "901"),
            (MessageRole::User, "ask".to_owned()),
            (MessageRole::Assistant, "m20".to_owned()),
            told_row(2, "902"),
            told_row(3, "903"),
            (MessageRole::User, told(1, "901")),
            (MessageRole::Assistant, "m30".to_owned()),
        ]
    );
    rebuild_run(&f, LEAD_RUN);
    assert_eq!(heard, lead_stream(&f, 3), "the indexed history");
    dirty_run(&f, LEAD_RUN);
    assert_eq!(heard, lead_stream(&f, 4), "the legacy history");
}

// Given: a stream that carried the first notice, and then a restart
// When: the history is read again and a new subscription hears what the lead is told after it
// Then: the rows read and the rows heard make the whole history, each once
#[test]
fn a_restart_joins_the_lead_history_read_again_and_the_stream_without_a_gap_or_a_repeat() {
    let f = fixture("Release planning");
    let mut sub = f.subscribe();
    refresh(&f);
    lead_says(&f, 10, "m10");
    handed(&f, 1, "901", 20);
    refresh(&f);
    let before = rows_heard(&f, &mut sub, 2);
    drop(sub);

    let f = restart(f);
    rebuild_run(&f, LEAD_RUN);
    let read = lead_stream(&f, 2);
    assert_eq!(read, before, "what was heard is what the history reads");
    let mut sub = f.subscribe();
    refresh(&f);
    lead_says(&f, 30, "m30");
    handed(&f, 2, "902", 35);
    lead_says(&f, 40, "m40");
    refresh(&f);
    let after = rows_heard(&f, &mut sub, 3);
    let joined: Vec<_> = read.into_iter().chain(after).collect();
    assert_eq!(
        joined.iter().map(|row| row.index.get()).collect::<Vec<_>>(),
        (0..5).collect::<Vec<_>>(),
        "no gap and no repeat"
    );
    assert_eq!(
        shown(&joined),
        vec![
            (MessageRole::Assistant, "m10".to_owned()),
            told_row(1, "901"),
            (MessageRole::Assistant, "m30".to_owned()),
            told_row(2, "902"),
            (MessageRole::Assistant, "m40".to_owned()),
        ]
    );
    rebuild_run(&f, LEAD_RUN);
    assert_eq!(joined, lead_stream(&f, 3), "the history now");
}

// Given: a stream that carried a candidate the lead took and a row after it, and then the candidate is
//        retired (its author is held quiet), so the history no longer reads the notice
// When: the lead says something more
// Then: the stream either asks for a new read or numbers the row as the history does: it never goes on
//       counting the notice that is gone
#[test]
fn a_candidate_retired_after_it_was_shown_is_not_counted_by_the_stream_any_more() {
    let f = fixture("Release planning");
    let mut sub = f.subscribe();
    refresh(&f);
    lead_says(&f, 10, "m10");
    let id = handed(&f, 1, "901", 20);
    lead_says(&f, 25, "m25");
    refresh(&f);
    let before = rows_heard(&f, &mut sub, 3);
    assert_eq!(before[1].role, MessageRole::Notice);
    assert_eq!(
        before[2].index.get(),
        2,
        "the notice is counted, as it is read now"
    );

    assert!(f.store.handle().retire_discord_candidate(id).unwrap());
    lead_says(&f, 30, "m30");
    refresh(&f);
    rebuild_run(&f, LEAD_RUN);
    let history = lead_stream(&f, 5);
    assert_eq!(
        shown(&history),
        vec![
            (MessageRole::Assistant, "m10".to_owned()),
            (MessageRole::Assistant, "m25".to_owned()),
            (MessageRole::Assistant, "m30".to_owned()),
        ]
    );
    match hear(&f, &mut sub) {
        Heard::Resync => {}
        Heard::Row(row) => assert_eq!(
            *row,
            history[row.index.get() as usize],
            "numbered as the history numbers it"
        ),
    }
}
