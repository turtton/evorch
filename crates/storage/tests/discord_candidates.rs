//! The ledger of work candidates (ADR 0049 §7; DC-14, DC-16, DC-18, DC-19): one live candidate per
//! message, the room for waiting and unattended candidates, the lead's route and its revisions, the
//! receipt, the three-word outcome with its transitions, and what a row that cannot be read does to
//! the others. The clock and the cores are values the test passes in; nothing here is a Discord
//! connection.

use storage::discord_candidate::*;
use storage::discord_notice::*;
use storage::discord_role::*;
use storage::thread_index::*;
use storage::{Storage, StorageConfig, StorageHandle};

const PROJECT: &str = "/work/project";
const INTAKE: &str = "thread-intake";
const LEAD_A: &str = "thread-lead-a";
const LEAD_B: &str = "thread-lead-b";
const INTAKE_RUN: &str = "run-intake";
const LEAD_RUN: &str = "run-lead";
const GUILD: &str = "100";
const PARENT: &str = "200";
const BOT: &str = "300";
const CORE: &str = "core-a";

struct Db {
    _dir: tempfile::TempDir,
    config: StorageConfig,
}

impl Db {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("candidates.db"),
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
    fn count(&self, sql: &str) -> i64 {
        self.sql().query_row(sql, [], |r| r.get(0)).unwrap()
    }
}

fn intake_of(project: &str, thread: &str) -> DiscordCandidateIntake {
    DiscordCandidateIntake {
        project_key: project.into(),
        intake_thread: thread.into(),
    }
}

fn intake() -> DiscordCandidateIntake {
    intake_of(PROJECT, INTAKE)
}

fn route(h: &StorageHandle, lead: Option<&str>) -> DiscordCandidateRoute {
    h.set_discord_candidate_route(intake(), lead.map(String::from))
        .unwrap()
}

fn cid(n: u128) -> String {
    format!("dcand-{n:032x}")
}

fn post(message: &str) -> DiscordCandidatePost {
    DiscordCandidatePost {
        guild_id: GUILD.into(),
        channel_id: PARENT.into(),
        thread_id: None,
        message_id: message.into(),
        author_id: "5".into(),
        generation: 1,
        policy: 1,
        subscription: 0,
    }
}

fn source_of(message: &str) -> DiscordCandidateSource {
    DiscordCandidateSource {
        call_id: format!("call-{message}"),
        result_ordinal: 4,
        result_block: 0,
        element: 1,
        match_ref: format!("ref-{message}"),
    }
}

fn proposal(n: u128, message: &str) -> DiscordCandidateProposal {
    DiscordCandidateProposal {
        intake: intake(),
        candidate_id: cid(n),
        intake_run_id: INTAKE_RUN.into(),
        post: post(message),
        source: source_of(message),
    }
}

fn enqueue(h: &StorageHandle, n: u128, message: &str) -> DiscordCandidateEnqueue {
    h.enqueue_discord_candidate(proposal(n, message), 10)
        .unwrap()
}

fn queued(outcome: DiscordCandidateEnqueue) -> String {
    match outcome {
        DiscordCandidateEnqueue::Queued { candidate_id } => candidate_id,
        other => panic!("expected a queued candidate, got {other:?}"),
    }
}

fn claim(lead: &str, core: &str) -> DiscordCandidateClaim {
    DiscordCandidateClaim {
        project_key: PROJECT.into(),
        lead_thread: lead.into(),
        core_epoch: core.into(),
    }
}

fn reserve(h: &StorageHandle, lead: &str, core: &str) -> DiscordCandidateReservation {
    h.reserve_discord_candidate(claim(lead, core)).unwrap()
}

fn reserved_id(reservation: DiscordCandidateReservation) -> String {
    match reservation.result {
        DiscordCandidateReserve::Reserved(candidate) => candidate.candidate_id,
        other => panic!("expected a reservation, got {other:?}"),
    }
}

fn deliver(h: &StorageHandle, id: &str, lead_run: &str, core: &str) -> DiscordCandidateDelivery {
    h.commit_discord_candidate_delivery(id.into(), lead_run.into(), core.into(), 20)
        .unwrap()
}

/// Proposes, reserves and delivers one candidate to `LEAD_RUN`; returns its ID.
fn delivered(h: &StorageHandle, n: u128, message: &str) -> String {
    let id = queued(enqueue(h, n, message));
    assert_eq!(reserved_id(reserve(h, LEAD_A, CORE)), id);
    assert_eq!(
        deliver(h, &id, LEAD_RUN, CORE),
        DiscordCandidateDelivery::Committed
    );
    id
}

fn say(id: &str, outcome: DiscordCandidateOutcome) -> DiscordOutcomeRecord {
    DiscordOutcomeRecord {
        candidate_id: id.into(),
        project_key: PROJECT.into(),
        lead_run_id: LEAD_RUN.into(),
        lead_thread: LEAD_A.into(),
        intake_run_id: INTAKE_RUN.into(),
        outcome,
    }
}

fn record(h: &StorageHandle, id: &str, outcome: DiscordCandidateOutcome) -> DiscordOutcomeRecorded {
    h.record_discord_candidate_outcome(say(id, outcome), 30)
        .unwrap()
}

fn state_of(h: &StorageHandle, id: &str) -> DiscordCandidateState {
    h.discord_candidate(id.into()).unwrap().unwrap().state
}

use DiscordCandidateOutcome::{Accepted, Completed, Declined};

// Given: an intake with no lead chosen, then one with a lead
// When: the same message is proposed again and again, by other calls with other IDs and by another run
// Then: nothing is stored while there is no lead; with one, the message has exactly one candidate
//       whose ID every later proposal gets back, and its post is kept apart from the candidate
#[test]
fn a_message_has_one_live_candidate_however_often_it_is_proposed() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    assert_eq!(enqueue(&h, 1, "900"), DiscordCandidateEnqueue::Unavailable);
    route(&h, None);
    assert_eq!(enqueue(&h, 1, "900"), DiscordCandidateEnqueue::Unavailable);
    assert_eq!(db.count("SELECT COUNT(*) FROM discord_candidates"), 0);

    route(&h, Some(LEAD_A));
    let first = queued(enqueue(&h, 1, "900"));
    assert_eq!(first, cid(1));
    let mut other_run = proposal(2, "900");
    other_run.intake_run_id = "run-other".into();
    assert_eq!(
        queued(h.enqueue_discord_candidate(other_run, 11).unwrap()),
        first
    );
    assert_eq!(queued(enqueue(&h, 3, "900")), first);
    assert_eq!(db.count("SELECT COUNT(*) FROM discord_candidates"), 1);
    assert_eq!(db.count("SELECT COUNT(*) FROM discord_candidate_posts"), 1);

    let second = queued(enqueue(&h, 4, "901"));
    assert_ne!(second, first);
    let mut in_thread = proposal(5, "900");
    in_thread.post.thread_id = Some("700".into());
    in_thread.post.subscription = 3;
    let third = queued(h.enqueue_discord_candidate(in_thread, 12).unwrap());
    assert!(
        third != first && third != second,
        "the same message ID in a thread is another message"
    );
    let stored = h.discord_candidate_post(third).unwrap().unwrap();
    assert_eq!(stored.thread_id.as_deref(), Some("700"));
    assert_eq!(stored.subscription, 3);
    let row = h.discord_candidate(first).unwrap().unwrap();
    assert_eq!(
        (
            row.project_key.as_str(),
            row.lead_thread.as_str(),
            row.route_revision
        ),
        (PROJECT, LEAD_A, 2),
    );
    assert_eq!(row.state, DiscordCandidateState::Queued);
}

// Given: five candidates waiting in one project
// When: a sixth message is proposed, then the first message again, then another project proposes
// Then: the sixth is paused and stores nothing and takes no room; the first message still answers
//       with its own candidate; another project has a room of its own
#[test]
fn the_sixth_waiting_candidate_is_paused_and_stores_nothing() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let ids: Vec<String> = (1..=5)
        .map(|n| queued(enqueue(&h, n, &format!("90{n}"))))
        .collect();
    assert_eq!(enqueue(&h, 6, "906"), DiscordCandidateEnqueue::Paused);
    assert_eq!(db.count("SELECT COUNT(*) FROM discord_candidates"), 5);
    assert_eq!(queued(enqueue(&h, 7, "901")), ids[0]);

    let other = intake_of("/work/other", "thread-other-intake");
    h.set_discord_candidate_route(other.clone(), Some("thread-other-lead".into()))
        .unwrap();
    let mut elsewhere = proposal(8, "906");
    elsewhere.intake = other;
    assert!(matches!(
        h.enqueue_discord_candidate(elsewhere, 11).unwrap(),
        DiscordCandidateEnqueue::Queued { .. }
    ));

    // A reserved candidate still waits; one the lead took no longer does.
    let first = reserved_id(reserve(&h, LEAD_A, CORE));
    assert_eq!(first, ids[0]);
    assert_eq!(enqueue(&h, 9, "907"), DiscordCandidateEnqueue::Paused);
    deliver(&h, &first, LEAD_RUN, CORE);
    assert!(matches!(
        enqueue(&h, 9, "907"),
        DiscordCandidateEnqueue::Queued { .. }
    ));
}

// Given: a lead A with a candidate delivered and one waiting
// When: the lead is changed to B, then to nobody, then back to A
// Then: each change is a new revision and retires the candidates of the older one with their posts; a
//       return to A brings nothing back, the lead cannot record for the old candidate, the same
//       message may be proposed anew under the new revision, and choosing the same lead again moves
//       nothing
#[test]
fn choosing_a_then_b_then_a_brings_back_no_old_candidate() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    assert_eq!(route(&h, Some(LEAD_A)).revision, 1);
    assert_eq!(
        route(&h, Some(LEAD_A)).revision,
        1,
        "the same lead is no change"
    );
    let taken = delivered(&h, 1, "901");
    let waiting = queued(enqueue(&h, 2, "902"));
    assert_eq!(
        record(&h, &taken, Accepted),
        DiscordOutcomeRecorded::Recorded
    );

    assert_eq!(route(&h, Some(LEAD_B)).revision, 2);
    assert_eq!(state_of(&h, &taken), DiscordCandidateState::Retired);
    assert_eq!(state_of(&h, &waiting), DiscordCandidateState::Retired);
    assert_eq!(db.count("SELECT COUNT(*) FROM discord_candidate_posts"), 0);
    assert_eq!(route(&h, None).revision, 3);
    assert_eq!(route(&h, Some(LEAD_A)).revision, 4);

    assert_eq!(
        reserve(&h, LEAD_A, CORE).result,
        DiscordCandidateReserve::NothingQueued
    );
    assert_eq!(
        record(&h, &taken, Completed),
        DiscordOutcomeRecorded::Refused
    );
    assert!(h.discord_candidate_post(taken.clone()).unwrap().is_none());
    assert!(
        h.pending_discord_candidate_outcomes(INTAKE.into(), 10)
            .unwrap()
            .outcomes
            .is_empty(),
        "what the lead recorded under the old route is not shown"
    );
    let again = queued(enqueue(&h, 3, "901"));
    assert_ne!(again, taken);
    assert_eq!(
        h.discord_candidate(again).unwrap().unwrap().route_revision,
        4
    );
}

// Given: a project whose waiting candidates are delivered five at a time
// When: the sixth is asked for, and then the owner acts on the lead of the project, on another
//       lead, and on a lead of another project
// Then: five rooms are taken and the sixth is refused with the candidate left waiting; only the
//       owner's action on a lead some route of the project names starts the count again, one
//       candidate per request
#[test]
fn five_unattended_presentations_then_the_owner_has_to_act() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    for n in 1..=5 {
        delivered(&h, n, &format!("90{n}"));
    }
    assert_eq!(
        h.discord_candidate_budget(PROJECT.into()).unwrap(),
        DiscordCandidateBudget {
            epoch: 1,
            presented: 5
        }
    );
    let sixth = queued(enqueue(&h, 6, "906"));
    let refused = reserve(&h, LEAD_A, CORE);
    assert_eq!(refused.result, DiscordCandidateReserve::UnattendedLimit);
    assert_eq!(state_of(&h, &sixth), DiscordCandidateState::Queued);

    assert!(
        !h.note_discord_lead_intervention(PROJECT.into(), "thread-not-a-lead".into())
            .unwrap()
    );
    assert!(
        !h.note_discord_lead_intervention("/work/other".into(), LEAD_A.into())
            .unwrap()
    );
    assert_eq!(
        reserve(&h, LEAD_A, CORE).result,
        DiscordCandidateReserve::UnattendedLimit
    );
    assert!(
        h.note_discord_lead_intervention(PROJECT.into(), LEAD_A.into())
            .unwrap()
    );
    assert_eq!(
        h.discord_candidate_budget(PROJECT.into()).unwrap(),
        DiscordCandidateBudget {
            epoch: 2,
            presented: 0
        }
    );
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), sixth);
    assert_eq!(
        h.discord_candidate_budget(PROJECT.into())
            .unwrap()
            .presented,
        1
    );
}

// Given: a candidate reserved by one core
// When: the core is replaced (another core settles the orphans), the lead is not woken twice, and
//       the owner acts; and separately a definite non-delivery is released without a hold
// Then: the room comes back and the candidate waits for the owner, a held candidate is not offered
//       before the owner acts, an immediate release is offered at once, and one core cannot release
//       another's reservation
#[test]
fn a_reservation_that_ended_in_the_dark_gives_its_room_back_and_waits_for_the_owner() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = queued(enqueue(&h, 1, "901"));
    assert_eq!(reserved_id(reserve(&h, LEAD_A, "core-old")), id);
    assert_eq!(
        h.discord_candidate_budget(PROJECT.into())
            .unwrap()
            .presented,
        1
    );
    assert!(
        !h.release_discord_candidate(id.clone(), "core-other".into(), false)
            .unwrap()
    );

    assert_eq!(
        h.settle_orphaned_discord_candidates("core-old".into())
            .unwrap(),
        0
    );
    storage.close();
    let storage = db.open();
    let h = storage.handle();
    assert_eq!(state_of(&h, &id), DiscordCandidateState::Reserved);
    assert_eq!(
        h.settle_orphaned_discord_candidates("core-new".into())
            .unwrap(),
        1
    );
    assert_eq!(state_of(&h, &id), DiscordCandidateState::Queued);
    assert_eq!(
        h.discord_candidate_budget(PROJECT.into())
            .unwrap()
            .presented,
        0
    );
    assert_eq!(
        reserve(&h, LEAD_A, "core-new").result,
        DiscordCandidateReserve::NothingQueued,
        "not offered, so not woken, a second time before the owner acts"
    );
    assert_eq!(
        deliver(&h, &id, LEAD_RUN, "core-new"),
        DiscordCandidateDelivery::Refused
    );
    h.note_discord_lead_intervention(PROJECT.into(), LEAD_A.into())
        .unwrap();
    assert_eq!(reserved_id(reserve(&h, LEAD_A, "core-new")), id);

    // A release the core knows was in time: offered again at once, and the room is back.
    assert!(
        h.release_discord_candidate(id.clone(), "core-new".into(), false)
            .unwrap()
    );
    assert_eq!(
        h.discord_candidate_budget(PROJECT.into())
            .unwrap()
            .presented,
        0
    );
    assert_eq!(reserved_id(reserve(&h, LEAD_A, "core-new")), id);
}

// Given: a reserved candidate
// When: its delivery is committed, committed again after a lost acknowledgement, and tried by
//       another core, for another lead run, or for a candidate that was never reserved
// Then: there is one receipt and one delivered state; the replay changes nothing; the others are
//       refused
#[test]
fn a_delivery_commits_once_and_a_replay_adds_nothing() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = queued(enqueue(&h, 1, "901"));
    let waiting = queued(enqueue(&h, 2, "902"));
    assert_eq!(
        deliver(&h, &id, LEAD_RUN, CORE),
        DiscordCandidateDelivery::Refused
    );
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), id);
    assert_eq!(
        deliver(&h, &id, LEAD_RUN, "core-b"),
        DiscordCandidateDelivery::Refused
    );
    assert_eq!(
        deliver(&h, &waiting, LEAD_RUN, CORE),
        DiscordCandidateDelivery::Refused
    );
    assert_eq!(
        deliver(&h, &id, LEAD_RUN, CORE),
        DiscordCandidateDelivery::Committed
    );
    assert_eq!(
        deliver(&h, &id, LEAD_RUN, CORE),
        DiscordCandidateDelivery::AlreadyDelivered
    );
    assert_eq!(
        deliver(&h, &id, "run-other", CORE),
        DiscordCandidateDelivery::Refused
    );
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_candidate_receipts"),
        1
    );
    assert_eq!(
        h.discord_candidate_budget(PROJECT.into())
            .unwrap()
            .presented,
        1
    );
    assert_eq!(state_of(&h, &id), DiscordCandidateState::Delivered);
    assert!(!h.release_discord_candidate(id, CORE.into(), true).unwrap());
}

// Given: a delivered candidate
// When: the lead records words in every order the words can come in
// Then: nothing, accepted, then a final word is the way; the same word again is the same answer; a
//       step back and a second, different final word are conflicts; at most two rows exist and the
//       candidate holds the last word
#[test]
fn an_outcome_goes_from_nothing_to_accepted_to_one_final_word_and_never_back() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = delivered(&h, 1, "901");
    assert_eq!(record(&h, &id, Accepted), DiscordOutcomeRecorded::Recorded);
    assert_eq!(record(&h, &id, Accepted), DiscordOutcomeRecorded::Recorded);
    assert_eq!(record(&h, &id, Completed), DiscordOutcomeRecorded::Recorded);
    assert_eq!(record(&h, &id, Completed), DiscordOutcomeRecorded::Recorded);
    assert_eq!(record(&h, &id, Accepted), DiscordOutcomeRecorded::Conflict);
    assert_eq!(record(&h, &id, Declined), DiscordOutcomeRecorded::Conflict);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_candidate_outcomes"),
        2
    );
    assert_eq!(
        h.discord_candidate(id).unwrap().unwrap().outcome,
        Some(Completed)
    );

    let direct = delivered(&h, 2, "902");
    assert_eq!(
        record(&h, &direct, Declined),
        DiscordOutcomeRecorded::Recorded
    );
    assert_eq!(
        record(&h, &direct, Completed),
        DiscordOutcomeRecorded::Conflict
    );
    assert_eq!(
        record(&h, &direct, Accepted),
        DiscordOutcomeRecorded::Conflict
    );
    assert_eq!(
        db.count(&format!(
            "SELECT COUNT(*) FROM discord_candidate_outcomes WHERE candidate_id='{direct}'"
        )),
        1
    );
}

// Given: one delivered candidate and a second one not delivered, an intake run, a lead run
// When: anybody else tries to record: another run, another thread, another project, a wrong intake
//       run, a candidate that was never delivered, one that does not exist, an ID of another shape
// Then: every one is refused with one answer and records nothing; the lead run that took it can
#[test]
fn only_the_lead_run_that_took_the_candidate_can_record_for_it() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = delivered(&h, 1, "901");
    let waiting = queued(enqueue(&h, 2, "902"));
    let attempt = |change: &dyn Fn(&mut DiscordOutcomeRecord)| {
        let mut record = say(&id, Completed);
        change(&mut record);
        h.record_discord_candidate_outcome(record, 31).unwrap()
    };
    for refused in [
        attempt(&|r| r.lead_run_id = "run-forked".into()),
        attempt(&|r| r.lead_thread = LEAD_B.into()),
        attempt(&|r| r.project_key = "/work/other".into()),
        attempt(&|r| r.intake_run_id = "run-other-intake".into()),
        attempt(&|r| r.candidate_id = cid(77)),
        attempt(&|r| r.candidate_id = "msg-1".into()),
        attempt(&|r| r.candidate_id = waiting.clone()),
    ] {
        assert_eq!(refused, DiscordOutcomeRecorded::Refused);
    }
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_candidate_outcomes"),
        0
    );
    assert_eq!(
        h.discord_candidate(id.clone()).unwrap().unwrap().outcome,
        None
    );
    assert_eq!(record(&h, &id, Completed), DiscordOutcomeRecorded::Recorded);
}

// Given: a delivered candidate and two threads that hold a final word each
// When: both record at the same moment
// Then: exactly one records, the other is a conflict, and one final row exists
#[test]
fn concurrent_final_words_leave_exactly_one() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = delivered(&h, 1, "901");
    let gate = std::sync::Arc::new(std::sync::Barrier::new(2));
    let results: Vec<_> = [Declined, Completed]
        .into_iter()
        .map(|outcome| {
            let (h, id, gate) = (h.clone(), id.clone(), gate.clone());
            std::thread::spawn(move || {
                gate.wait();
                h.record_discord_candidate_outcome(say(&id, outcome), 40)
                    .unwrap()
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|t| t.join().unwrap())
        .collect();
    assert_eq!(
        results
            .iter()
            .filter(|r| **r == DiscordOutcomeRecorded::Recorded)
            .count(),
        1,
        "{results:?}"
    );
    assert!(
        results.contains(&DiscordOutcomeRecorded::Conflict),
        "{results:?}"
    );
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_candidate_outcomes"),
        1
    );
}

fn filled_with_pending_notices(h: &StorageHandle) {
    let notices = |ids: Vec<String>, progress| DiscordPageCommit {
        channel_id: PARENT.into(),
        destination_thread_id: INTAKE.into(),
        generation: 1,
        policy: 1,
        notices: ids
            .iter()
            .map(|id| DiscordNoticeInput {
                message_id: id.clone(),
                author: Some("5".into()),
                standing: DiscordNoticeStanding::General,
                direct_mention: false,
            })
            .collect(),
        progress,
        undecided: false,
    };
    h.commit_discord_page(notices(
        vec![],
        DiscordPageProgress::Baseline {
            latest: None,
            recovered_floor: 0,
        },
    ))
    .unwrap();
    let ids: Vec<String> = (1..=100).map(|n| format!("{}", 5_000 + n)).collect();
    h.commit_discord_page(notices(
        ids,
        DiscordPageProgress::Complete {
            upper: "5100".into(),
        },
    ))
    .unwrap();
}

// Given: a source whose 100 pending-notice places are all taken, and an intake that is stopped
// When: the lead records a final word, and the intake later takes it
// Then: it is `Recorded` at once, the notices are neither counted nor changed by it, the outcome waits
//       for the intake and is taken once, by the intake run that proposed the candidate only
#[test]
fn recording_needs_no_room_among_the_pending_notices_and_waits_for_the_intake() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = delivered(&h, 1, "901");
    filled_with_pending_notices(&h);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_notices WHERE state='pending'"),
        100
    );
    assert_eq!(record(&h, &id, Accepted), DiscordOutcomeRecorded::Recorded);
    assert_eq!(record(&h, &id, Completed), DiscordOutcomeRecorded::Recorded);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_notices WHERE state='pending'"),
        100
    );

    let waiting = h
        .pending_discord_candidate_outcomes(INTAKE.into(), 10)
        .unwrap();
    let words: Vec<_> = waiting.outcomes.iter().map(|o| o.outcome).collect();
    assert_eq!(
        words,
        vec![Accepted, Completed],
        "in the order they were recorded"
    );
    assert!(
        waiting
            .outcomes
            .iter()
            .all(|o| o.intake_run_id == INTAKE_RUN)
    );
    assert!(
        h.pending_discord_candidate_outcomes("thread-other".into(), 10)
            .unwrap()
            .outcomes
            .is_empty()
    );
    let take = |run: &str, outcome| {
        h.commit_discord_candidate_outcome_delivery(id.clone(), outcome, run.into(), 50)
            .unwrap()
    };
    assert_eq!(
        take("run-not-the-proposer", Accepted),
        DiscordOutcomeDelivery::Refused
    );
    assert_eq!(
        take(INTAKE_RUN, Accepted),
        DiscordOutcomeDelivery::Delivered
    );
    assert_eq!(
        take(INTAKE_RUN, Accepted),
        DiscordOutcomeDelivery::AlreadyDelivered
    );
    assert_eq!(
        take("run-not-the-proposer", Accepted),
        DiscordOutcomeDelivery::Refused
    );
    let rest = h
        .pending_discord_candidate_outcomes(INTAKE.into(), 10)
        .unwrap();
    assert_eq!(rest.outcomes.len(), 1);
    assert_eq!(rest.outcomes[0].outcome, Completed);
    assert_eq!(
        take(INTAKE_RUN, Completed),
        DiscordOutcomeDelivery::Delivered
    );
    assert!(
        h.pending_discord_candidate_outcomes(INTAKE.into(), 10)
            .unwrap()
            .outcomes
            .is_empty()
    );
    assert_eq!(
        h.commit_discord_candidate_outcome_delivery(id, Declined, INTAKE_RUN.into(), 51)
            .unwrap(),
        DiscordOutcomeDelivery::Refused,
        "a word that was never recorded is not delivered"
    );
}

fn hold_member(h: &StorageHandle, member: &str) -> i64 {
    match h
        .reserve_discord_role(
            DiscordRoleReservation {
                bot_user_id: BOT.into(),
                guild_id: GUILD.into(),
                member_id: member.into(),
                role_id: "20".into(),
                assigned: true,
                channel_id: PARENT.into(),
                generation: 1,
                policy: 1,
                call_id: format!("call-{member}"),
                core_epoch: CORE.into(),
                quiet_channels: vec![PARENT.into()],
            },
            1_000_000,
        )
        .unwrap()
    {
        DiscordRoleReserve::Reserved { attempt_id } => attempt_id,
        other => panic!("expected a reservation, got {other:?}"),
    }
}

// Given: a person whose role is being changed by the agent
// When: a message of theirs is proposed, and then a waiting candidate of theirs is asked for
// Then: the proposal is unavailable and stores nothing; a candidate stored before is retired, never
//       offered, and not offered after the change settles either; someone else's candidate is
//       unaffected
#[test]
fn a_person_held_quiet_by_a_role_change_has_no_candidate_and_gets_none_late() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let before = queued(enqueue(&h, 1, "901"));
    let other = {
        let mut p = proposal(2, "902");
        p.post.author_id = "6".into();
        queued(h.enqueue_discord_candidate(p, 11).unwrap())
    };
    let attempt = hold_member(&h, "5");
    assert_eq!(
        state_of(&h, &before),
        DiscordCandidateState::Retired,
        "retired by the reservation of the change itself, not left to a later claim"
    );
    assert!(h.discord_candidate_post(before.clone()).unwrap().is_none());
    assert_eq!(enqueue(&h, 3, "903"), DiscordCandidateEnqueue::Unavailable);
    assert_eq!(db.count("SELECT COUNT(*) FROM discord_candidates"), 2);

    let reservation = reserve(&h, LEAD_A, CORE);
    assert_eq!(reservation.retired, 0);
    assert_eq!(reserved_id(reservation), other);
    assert_eq!(state_of(&h, &before), DiscordCandidateState::Retired);
    assert!(h.discord_candidate_post(before.clone()).unwrap().is_none());
    h.settle_discord_role(attempt, DiscordRoleResult::NotApplied, 1_000_001)
        .unwrap();
    assert_eq!(state_of(&h, &before), DiscordCandidateState::Retired);
    let late = enqueue(&h, 4, "901");
    assert!(
        matches!(late, DiscordCandidateEnqueue::Queued { candidate_id } if candidate_id != before),
        "once the change is settled the message may be proposed anew, as a new candidate"
    );
}

// Given: a public thread started by one person, and a post of somebody else in it
// When: a role change for the thread's creator, or for its starter, is under way
// Then: the post is no candidate, whoever wrote it
#[test]
fn a_post_in_a_thread_of_a_person_held_quiet_is_no_candidate() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    db.sql()
        .execute_batch(
            "INSERT INTO discord_threads(channel_id,thread_id,generation,policy,destination_thread_id,state,subscribed,subscription,creator_id,starter_id)
             VALUES ('200','700',1,1,'thread-intake','known',1,3,'8','9')",
        )
        .unwrap();
    let in_thread = |n: u128, message: &str| {
        let mut p = proposal(n, message);
        p.post.thread_id = Some("700".into());
        p.post.author_id = "6".into();
        h.enqueue_discord_candidate(p, 12).unwrap()
    };
    assert!(matches!(
        in_thread(1, "910"),
        DiscordCandidateEnqueue::Queued { .. }
    ));
    hold_member(&h, "8");
    assert_eq!(in_thread(2, "911"), DiscordCandidateEnqueue::Unavailable);
    let reservation = reserve(&h, LEAD_A, CORE);
    assert_eq!(
        reservation.retired, 0,
        "the one stored before was retired when the change was reserved"
    );
    assert_eq!(reservation.result, DiscordCandidateReserve::NothingQueued);
}

// Given: a delivered candidate whose lead recorded a word, and then a role change for its author
// When: the intake asks for what the lead recorded
// Then: it is not shown, now or after the change settles
#[test]
fn an_outcome_of_a_person_held_quiet_is_not_shown_late() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = delivered(&h, 1, "901");
    assert_eq!(record(&h, &id, Completed), DiscordOutcomeRecorded::Recorded);
    let attempt = hold_member(&h, "5");
    let found = h
        .pending_discord_candidate_outcomes(INTAKE.into(), 10)
        .unwrap();
    assert!(found.outcomes.is_empty());
    assert_eq!(found.retired, 1);
    h.settle_discord_role(attempt, DiscordRoleResult::NotApplied, 1_000_001)
        .unwrap();
    assert!(
        h.pending_discord_candidate_outcomes(INTAKE.into(), 10)
            .unwrap()
            .outcomes
            .is_empty()
    );
}

// Given: waiting candidates one of which has an unreadable route revision, one whose post is gone,
//        and one that is fine, then a budget row that cannot be read
// When: the lead's next candidate is asked for
// Then: the two broken ones are retired and counted, and the fine one is offered; an unreadable
//       budget is no unused room (nothing is offered) and the owner's action replaces it
#[test]
fn rows_that_cannot_be_read_are_set_aside_and_the_next_valid_one_is_offered() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let broken_revision = queued(enqueue(&h, 1, "901"));
    let no_post = queued(enqueue(&h, 2, "902"));
    let fine = queued(enqueue(&h, 3, "903"));
    {
        let sql = db.sql();
        sql.execute(
            "UPDATE discord_candidates SET route_revision='many' WHERE candidate_id=?1",
            [&broken_revision],
        )
        .unwrap();
        sql.execute(
            "DELETE FROM discord_candidate_posts WHERE candidate_id=?1",
            [&no_post],
        )
        .unwrap();
    }
    let reservation = reserve(&h, LEAD_A, CORE);
    assert_eq!(reservation.quarantined, 2);
    assert_eq!(reserved_id(reservation), fine);
    assert_eq!(state_of_lenient(&db, &broken_revision), "retired");
    assert_eq!(state_of(&h, &no_post), DiscordCandidateState::Retired);

    let next = queued(enqueue(&h, 4, "904"));
    db.sql()
        .execute_batch("UPDATE discord_candidate_budget SET presented='many'")
        .unwrap();
    assert_eq!(
        reserve(&h, LEAD_A, CORE).result,
        DiscordCandidateReserve::UnattendedLimit
    );
    assert_eq!(state_of(&h, &next), DiscordCandidateState::Queued);
    h.note_discord_lead_intervention(PROJECT.into(), LEAD_A.into())
        .unwrap();
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), next);
}

fn state_of_lenient(db: &Db, id: &str) -> String {
    db.sql()
        .query_row(
            "SELECT state FROM discord_candidates WHERE candidate_id=?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
}

// Given: two delivered candidates and the receipt of one of them damaged
// When: the lead records for each, and the intake asks for what was recorded
// Then: the damaged one is refused and the other is recorded; a damaged outcome row is retired with
//       its candidate while the valid next one is shown; a damaged route row refuses proposals of
//       its intake only, and choosing the lead again replaces it with a revision no candidate had
#[test]
fn a_damaged_receipt_outcome_or_route_stops_only_what_it_belongs_to() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let damaged = delivered(&h, 1, "901");
    let fine = delivered(&h, 2, "902");
    db.sql()
        .execute(
            "UPDATE discord_candidate_receipts SET lead_run_id=x'ff00' WHERE candidate_id=?1",
            [&damaged],
        )
        .unwrap();
    assert_eq!(
        record(&h, &damaged, Completed),
        DiscordOutcomeRecorded::Refused
    );
    assert_eq!(
        record(&h, &fine, Completed),
        DiscordOutcomeRecorded::Recorded
    );

    let third = delivered(&h, 3, "903");
    assert_eq!(
        record(&h, &third, Declined),
        DiscordOutcomeRecorded::Recorded
    );
    {
        let sql = db.sql();
        sql.execute_batch("PRAGMA ignore_check_constraints=ON")
            .unwrap();
        sql.execute(
            "UPDATE discord_candidate_outcomes SET outcome='finished' WHERE candidate_id=?1",
            [&fine],
        )
        .unwrap();
    }
    let found = h
        .pending_discord_candidate_outcomes(INTAKE.into(), 10)
        .unwrap();
    assert_eq!(found.retired, 1);
    assert_eq!(
        found
            .outcomes
            .iter()
            .map(|o| o.candidate_id.clone())
            .collect::<Vec<_>>(),
        vec![third.clone()]
    );
    assert_eq!(state_of(&h, &fine), DiscordCandidateState::Retired);

    let other = intake_of(PROJECT, "thread-other-intake");
    h.set_discord_candidate_route(other.clone(), Some("thread-other-lead".into()))
        .unwrap();
    db.sql()
        .execute_batch(
            "UPDATE discord_candidate_routes SET revision='x' WHERE intake_thread='thread-intake'",
        )
        .unwrap();
    assert_eq!(enqueue(&h, 4, "904"), DiscordCandidateEnqueue::Unavailable);
    let mut elsewhere = proposal(5, "905");
    elsewhere.intake = other;
    assert!(matches!(
        h.enqueue_discord_candidate(elsewhere, 13).unwrap(),
        DiscordCandidateEnqueue::Queued { .. }
    ));
    let repaired = route(&h, Some(LEAD_A));
    assert!(
        repaired.revision > 1,
        "beyond every revision a candidate carried"
    );
    assert_eq!(state_of(&h, &third), DiscordCandidateState::Retired);
}

// Given: the candidate tables after a full round
// When: every column of every candidate table is listed, and every stored text value is read
// Then: no column could hold a body, a summary, a display name, a token or a URL, and no value is
//       anything but an ID, a key, a state or a word
#[test]
fn nothing_that_could_be_a_body_a_name_or_a_token_is_stored() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = delivered(&h, 1, "901");
    record(&h, &id, Accepted);
    record(&h, &id, Completed);
    let sql = db.sql();
    let tables: Vec<String> = sql
        .prepare(
            "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'discord_candidate%'",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(tables.len(), 7);
    let allowed = |value: &str| {
        value.starts_with("dcand-")
            || [
                PROJECT,
                "discord",
                INTAKE,
                LEAD_A,
                INTAKE_RUN,
                LEAD_RUN,
                CORE,
                "delivered",
                "accepted",
                "completed",
                GUILD,
                PARENT,
                "901",
                "call-901",
                "ref-901",
                "5",
                "",
            ]
            .contains(&value)
    };
    for table in tables {
        let columns: Vec<String> = sql
            .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for column in &columns {
            for forbidden in [
                "body", "text", "summary", "name", "token", "title", "url", "content",
            ] {
                assert!(
                    !column.contains(forbidden),
                    "{table}.{column} could hold a {forbidden}"
                );
            }
        }
        for column in &columns {
            let values: Vec<rusqlite::types::Value> = sql
                .prepare(&format!("SELECT {column} FROM {table}"))
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            for value in values {
                if let rusqlite::types::Value::Text(text) = value {
                    assert!(allowed(&text), "{table}.{column} holds {text:?}");
                }
            }
        }
    }
}

// Given: a candidate delivered and an outcome recorded, then a restart
// When: the ledger is opened again
// Then: the route, the candidate, its receipt, its word and the spent room are what they were
#[test]
fn the_ledger_survives_a_restart() {
    let db = Db::new();
    let id = {
        let storage = db.open();
        let h = storage.handle();
        route(&h, Some(LEAD_A));
        let id = delivered(&h, 1, "901");
        record(&h, &id, Declined);
        storage.close();
        id
    };
    let storage = db.open();
    let h = storage.handle();
    assert_eq!(
        h.discord_candidate_route(intake()).unwrap(),
        Some(DiscordCandidateRoute {
            lead_thread: Some(LEAD_A.into()),
            revision: 1
        })
    );
    let row = h.discord_candidate(id.clone()).unwrap().unwrap();
    assert_eq!(
        (row.state, row.outcome),
        (DiscordCandidateState::Delivered, Some(Declined))
    );
    assert_eq!(
        h.discord_candidate_budget(PROJECT.into())
            .unwrap()
            .presented,
        1
    );
    assert_eq!(record(&h, &id, Declined), DiscordOutcomeRecorded::Recorded);
    assert_eq!(record(&h, &id, Completed), DiscordOutcomeRecorded::Conflict);
}

// Given: a waiting candidate and a delivered one whose lead recorded a word
// When: a look at Discord shows each must not be shown and the host retires it
// Then: the waiting one is never offered and loses its message; the delivered one's word is not shown
//       to the intake; retiring again, or an ID that is no candidate's, changes nothing
#[test]
fn a_candidate_a_look_at_discord_rejects_is_retired_and_never_shown_late() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let taken = delivered(&h, 1, "901");
    record(&h, &taken, Completed);
    let waiting = queued(enqueue(&h, 2, "902"));
    assert!(h.retire_discord_candidate(waiting.clone()).unwrap());
    assert!(h.retire_discord_candidate(taken.clone()).unwrap());
    assert!(!h.retire_discord_candidate(taken.clone()).unwrap());
    assert!(!h.retire_discord_candidate(cid(99)).unwrap());
    assert!(!h.retire_discord_candidate("msg-1".into()).unwrap());
    assert_eq!(
        reserve(&h, LEAD_A, CORE).result,
        DiscordCandidateReserve::NothingQueued
    );
    assert!(h.discord_candidate_post(waiting).unwrap().is_none());
    assert!(
        h.pending_discord_candidate_outcomes(INTAKE.into(), 10)
            .unwrap()
            .outcomes
            .is_empty()
    );
    assert_eq!(
        record(&h, &taken, Completed),
        DiscordOutcomeRecorded::Refused
    );
}

// Given: a person's waiting candidate, one reserved for a lead, and one a lead already took
// When: a role change for that person is reserved and settles, so their quiet period ends
// Then: the waiting and the reserved ones are retired at once with their posts, never offered after
//       the period ends, and the room the reserved one took stays spent; the taken one stays taken
#[test]
fn a_role_change_retires_the_unadopted_candidates_of_the_person_for_good() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let taken = delivered(&h, 1, "901");
    let reserved = queued(enqueue(&h, 2, "902"));
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), reserved);
    let waiting = queued(enqueue(&h, 3, "903"));
    let someone_else = {
        let mut p = proposal(4, "904");
        p.post.author_id = "6".into();
        queued(h.enqueue_discord_candidate(p, 11).unwrap())
    };
    let presented = h
        .discord_candidate_budget(PROJECT.into())
        .unwrap()
        .presented;

    let attempt = hold_member(&h, "5");
    h.settle_discord_role(attempt, DiscordRoleResult::NotApplied, 1_000_001)
        .unwrap();
    for id in [&reserved, &waiting] {
        assert_eq!(state_of(&h, id), DiscordCandidateState::Retired);
        assert!(h.discord_candidate_post(id.clone()).unwrap().is_none());
    }
    assert_eq!(state_of(&h, &taken), DiscordCandidateState::Delivered);
    assert_eq!(state_of(&h, &someone_else), DiscordCandidateState::Queued);
    assert_eq!(
        h.discord_candidate_budget(PROJECT.into())
            .unwrap()
            .presented,
        presented,
        "a retired reservation gives no room back"
    );
    let claimed = reserve(&h, LEAD_A, CORE);
    assert_eq!(claimed.retired, 0);
    assert_eq!(reserved_id(claimed), someone_else);
}

// Given: five waiting candidates of an intake, one of them reserved, and a new intake with a lead
// When: the old intake's thread is deleted, and the new intake proposes and claims
// Then: the deleted intake's candidates fill no waiting room and are never claimed; the new
//       intake's proposal is queued and claimed; the room the reserved one took is not given back
#[test]
fn the_candidates_of_a_deleted_intake_fill_no_room_and_are_not_claimed() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    for n in 1..=5 {
        queued(enqueue(&h, n, &format!("90{n}")));
    }
    reserved_id(reserve(&h, LEAD_A, CORE));
    assert_eq!(enqueue(&h, 6, "906"), DiscordCandidateEnqueue::Paused);

    db.sql()
        .execute(
            "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES (?1,'family',11)",
            [INTAKE],
        )
        .unwrap();
    let fresh = intake_of(PROJECT, "thread-intake-new");
    h.set_discord_candidate_route(fresh.clone(), Some(LEAD_A.into()))
        .unwrap();
    let mut next = proposal(7, "907");
    next.intake = fresh;
    let id = queued(h.enqueue_discord_candidate(next, 12).unwrap());
    assert_eq!(
        reserved_id(reserve(&h, LEAD_A, CORE)),
        id,
        "the deleted intake's four waiting candidates are passed over"
    );
    assert_eq!(
        h.discord_candidate_budget(PROJECT.into())
            .unwrap()
            .presented,
        2,
        "what was presented stays counted"
    );
    assert_eq!(
        reserve(&h, LEAD_A, CORE).result,
        DiscordCandidateReserve::NothingQueued
    );
}

// Given: a waiting candidate proposed under a subscription version, and one a lead took
// When: the same message is proposed under another version, and again under the same one
// Then: the waiting one is retired with its post and a new candidate is stored in the same call; the
//       same version asked again gets the same candidate; the taken one stays the message's, whatever
//       the version that is newer, and a changed generation or policy is told apart the same way
#[test]
fn a_candidate_proposed_under_an_older_scope_is_replaced_not_returned() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let taken = delivered(&h, 6, "902");
    let old = queued(enqueue(&h, 1, "901"));
    let with = |n: u128, message: &str, f: &dyn Fn(&mut DiscordCandidatePost)| {
        let mut p = proposal(n, message);
        f(&mut p.post);
        h.enqueue_discord_candidate(p, 12).unwrap()
    };
    let newer = queued(with(2, "901", &|p| p.subscription = 4));
    assert_eq!(newer, cid(2));
    assert_eq!(state_of(&h, &old), DiscordCandidateState::Retired);
    assert!(h.discord_candidate_post(old).unwrap().is_none());
    assert_eq!(
        h.discord_candidate_post(newer.clone())
            .unwrap()
            .unwrap()
            .subscription,
        4
    );
    assert_eq!(queued(with(3, "901", &|p| p.subscription = 4)), newer);
    let policy = queued(with(4, "901", &|p| {
        p.subscription = 4;
        p.policy = 2;
    }));
    assert_eq!(policy, cid(4));
    let generation = queued(with(5, "901", &|p| {
        p.subscription = 4;
        p.policy = 3;
        p.generation = 2;
    }));
    assert_eq!(generation, cid(5));
    assert_eq!(db.count("SELECT COUNT(*) FROM discord_candidate_posts"), 2);

    assert_eq!(queued(with(7, "902", &|p| p.subscription = 9)), taken);
    assert_eq!(state_of(&h, &taken), DiscordCandidateState::Delivered);
}

// Given: five waiting candidates, the first of them proposed under an older subscription version
// When: that message is proposed under the current version
// Then: the older one frees its place in the same transaction, so the replacement is queued and not
//       paused
#[test]
fn replacing_an_older_candidate_needs_no_room_beyond_its_own() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    for n in 1..=5 {
        queued(enqueue(&h, n, &format!("90{n}")));
    }
    let mut again = proposal(6, "901");
    again.post.subscription = 2;
    assert_eq!(
        queued(h.enqueue_discord_candidate(again, 12).unwrap()),
        cid(6)
    );
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_candidates WHERE state='queued'"),
        5
    );
}

// Given: two outcomes recorded for one candidate while the clock ran backwards
// When: the intake asks for what is waiting
// Then: they come in the order they were recorded, not the order of their time stamps
#[test]
fn outcomes_are_offered_in_the_order_they_were_recorded() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = delivered(&h, 1, "901");
    assert_eq!(
        h.record_discord_candidate_outcome(say(&id, Accepted), 200)
            .unwrap(),
        DiscordOutcomeRecorded::Recorded
    );
    assert_eq!(
        h.record_discord_candidate_outcome(say(&id, Completed), 199)
            .unwrap(),
        DiscordOutcomeRecorded::Recorded
    );
    let found = h
        .pending_discord_candidate_outcomes(INTAKE.into(), 10)
        .unwrap();
    let words: Vec<_> = found.outcomes.iter().map(|o| o.outcome).collect();
    assert_eq!(words, vec![Accepted, Completed]);
}

/// One proposal of a message of the parent under (generation, policy, subscription).
fn under(
    h: &StorageHandle,
    n: u128,
    message: &str,
    (generation, policy, subscription): (u64, u64, u64),
) -> DiscordCandidateEnqueue {
    let mut p = proposal(n, message);
    p.post.generation = generation;
    p.post.policy = policy;
    p.post.subscription = subscription;
    h.enqueue_discord_candidate(p, 12).unwrap()
}

fn scope_of(h: &StorageHandle, id: &str) -> (u64, u64, u64) {
    let p = h.discord_candidate_post(id.into()).unwrap().unwrap();
    (p.generation, p.policy, p.subscription)
}

// Given: a candidate under policy version 2
// When: a proposal that was made under version 1 reaches the ledger afterwards
// Then: it is unavailable and names nothing: the candidate of version 2 keeps its ID, its state and its
//       post, no row of the late proposal exists, and neither the waiting count nor the room moved;
//       the other way round (1, then 2) the older one is replaced and one candidate remains
#[test]
fn a_late_proposal_of_an_older_version_changes_nothing() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let newer = queued(under(&h, 1, "901", (1, 2, 0)));
    let budget = h.discord_candidate_budget(PROJECT.into()).unwrap();
    assert_eq!(
        under(&h, 2, "901", (1, 1, 0)),
        DiscordCandidateEnqueue::Unavailable
    );
    assert_eq!(state_of(&h, &newer), DiscordCandidateState::Queued);
    assert_eq!(scope_of(&h, &newer), (1, 2, 0));
    assert_eq!(db.count("SELECT COUNT(*) FROM discord_candidates"), 1);
    assert_eq!(
        db.count(&format!(
            "SELECT COUNT(*) FROM discord_candidates WHERE candidate_id='{}'",
            cid(2)
        )),
        0,
        "the late proposal left no row"
    );
    assert_eq!(db.count("SELECT COUNT(*) FROM discord_candidate_posts"), 1);
    assert_eq!(h.discord_candidate_budget(PROJECT.into()).unwrap(), budget);
    assert_eq!(queued(under(&h, 3, "901", (1, 2, 0))), newer);

    let reverse = queued(under(&h, 4, "902", (1, 1, 0)));
    let replaced = queued(under(&h, 5, "902", (1, 2, 0)));
    assert_ne!(replaced, reverse);
    assert_eq!(state_of(&h, &reverse), DiscordCandidateState::Retired);
    assert_eq!(scope_of(&h, &replaced), (1, 2, 0));
    assert_eq!(db.count("SELECT COUNT(*) FROM discord_candidate_posts"), 2);
}

// Given: a candidate under (generation 7, policy 12, subscription 5), in the parent and in a thread
// When: proposals arrive that are older, that cannot be told to be older or newer, and that are newer
// Then: a pair whose policy rose while its subscription fell (same generation) is unavailable, so is
//       a new generation whose policy did not rise; a new generation whose policy rose is newer
//       whatever its subscription (it starts again), and so is a same-generation pair that rose
#[test]
fn only_a_proposal_that_is_certainly_newer_replaces_a_candidate() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    for thread in [None, Some("700")] {
        let base = if thread.is_some() { 100 } else { 0 };
        let message = if thread.is_some() { "911" } else { "901" };
        let at = |n: u128, scope: (u64, u64, u64)| {
            let mut p = proposal(base + n, message);
            p.post.thread_id = thread.map(String::from);
            p.post.generation = scope.0;
            p.post.policy = scope.1;
            p.post.subscription = scope.2;
            h.enqueue_discord_candidate(p, 12).unwrap()
        };
        let first = queued(at(1, (7, 12, 5)));
        for (n, stale) in [
            (2, (7, 13, 3)),
            (3, (7, 11, 9)),
            (4, (7, 12, 4)),
            (5, (8, 12, 1)),
            (6, (8, 11, 9)),
            (7, (6, 13, 9)),
        ] {
            assert_eq!(
                at(n, stale),
                DiscordCandidateEnqueue::Unavailable,
                "{stale:?} is not certainly newer than (7, 12, 5)"
            );
            assert_eq!(state_of(&h, &first), DiscordCandidateState::Queued);
        }
        assert_eq!(
            at(8, (7, 12, 5)),
            DiscordCandidateEnqueue::Queued {
                candidate_id: first.clone()
            }
        );
        let second = queued(at(9, (8, 13, 1)));
        assert_ne!(second, first);
        assert_eq!(state_of(&h, &first), DiscordCandidateState::Retired);
        let third = queued(at(10, (8, 14, 1)));
        assert_ne!(third, second);
        let fourth = queued(at(11, (8, 14, 2)));
        assert_ne!(fourth, third);
        assert_eq!(scope_of(&h, &fourth), (8, 14, 2));
        assert_eq!(
            at(12, (8, 15, 1)),
            DiscordCandidateEnqueue::Unavailable,
            "policy up, subscription down in one generation cannot be told: unchanged"
        );
        assert_eq!(state_of(&h, &fourth), DiscordCandidateState::Queued);
    }
}

// Given: a candidate a lead took, under policy version 2
// When: the same message is proposed under the same version, a newer one, and an older one
// Then: the same and the newer get the taken candidate back and change nothing (receipt and state
//       stay); the older one is unavailable
#[test]
fn a_candidate_a_lead_took_is_not_replaced_and_a_late_proposal_gets_nothing() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = queued(under(&h, 1, "901", (1, 2, 0)));
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), id);
    assert_eq!(
        deliver(&h, &id, LEAD_RUN, CORE),
        DiscordCandidateDelivery::Committed
    );
    assert_eq!(queued(under(&h, 2, "901", (1, 2, 0))), id);
    assert_eq!(queued(under(&h, 3, "901", (1, 3, 0))), id);
    assert_eq!(
        under(&h, 4, "901", (1, 1, 0)),
        DiscordCandidateEnqueue::Unavailable
    );
    assert_eq!(state_of(&h, &id), DiscordCandidateState::Delivered);
    assert_eq!(scope_of(&h, &id), (1, 2, 0));
    assert_eq!(db.count("SELECT COUNT(*) FROM discord_candidates"), 1);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_candidate_receipts"),
        1
    );
}

// Given: a candidate reserved for its lead, under policy version 1, with the waiting room full
// When: an older proposal arrives, then a newer one, and the original core commits the old ID
// Then: the older one is unavailable (not paused) and the reservation stands; the newer replaces the
//       reserved candidate, the room it took stays spent, and the late delivery of the retired ID is
//       refused
#[test]
fn a_reservation_survives_a_late_proposal_and_a_newer_one_retires_it() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let first = queued(under(&h, 1, "901", (1, 2, 0)));
    for n in 2..=5 {
        queued(enqueue(&h, n, &format!("90{n}")));
    }
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), first);
    assert_eq!(
        under(&h, 6, "901", (1, 1, 0)),
        DiscordCandidateEnqueue::Unavailable
    );
    assert_eq!(state_of(&h, &first), DiscordCandidateState::Reserved);
    let presented = h
        .discord_candidate_budget(PROJECT.into())
        .unwrap()
        .presented;
    assert_eq!(presented, 1);

    let newer = queued(under(&h, 7, "901", (1, 3, 0)));
    assert_ne!(newer, first);
    assert_eq!(state_of(&h, &first), DiscordCandidateState::Retired);
    assert_eq!(
        h.discord_candidate_budget(PROJECT.into())
            .unwrap()
            .presented,
        presented,
        "the room it took stays spent"
    );
    assert_eq!(
        deliver(&h, &first, LEAD_RUN, CORE),
        DiscordCandidateDelivery::Refused
    );
    assert_eq!(state_of(&h, &newer), DiscordCandidateState::Queued);
}

// Given: a stale proposal and the delivery of the candidate it would have replaced, in either order
// When: the reserved candidate is delivered once before and once after the stale proposal
// Then: the stale proposal never makes a second candidate, and the delivery commits once
#[test]
fn a_stale_proposal_before_or_after_the_delivery_makes_no_second_candidate() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = queued(under(&h, 1, "901", (1, 2, 0)));
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), id);
    assert_eq!(
        deliver(&h, &id, LEAD_RUN, CORE),
        DiscordCandidateDelivery::Committed
    );
    assert_eq!(
        under(&h, 2, "901", (1, 1, 0)),
        DiscordCandidateEnqueue::Unavailable
    );
    assert_eq!(
        deliver(&h, &id, LEAD_RUN, CORE),
        DiscordCandidateDelivery::AlreadyDelivered
    );
    assert_eq!(db.count("SELECT COUNT(*) FROM discord_candidates"), 1);
}

// Given: a store whose only trace of a generation and a policy version is a candidate's message
// When: the high water a restarted core recovers its counters from is read
// Then: the candidate ledger is counted, and a value that is not a number is not (the other
// column of its row still is)
#[test]
fn the_recovery_high_water_counts_the_candidate_ledger_alone() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    assert_eq!(h.discord_high_water().unwrap(), DiscordHighWater::default());
    route(&h, Some(LEAD_A));
    queued(under(&h, 1, "901", (7, 9, 0)));
    assert_eq!(
        h.discord_high_water().unwrap(),
        DiscordHighWater {
            generation: 7,
            policy: 9
        }
    );
    db.sql()
        .execute(
            "UPDATE discord_candidate_posts SET generation='nan' WHERE candidate_id=?1",
            [cid(1)],
        )
        .unwrap();
    assert_eq!(
        h.discord_high_water().unwrap(),
        DiscordHighWater {
            generation: 0,
            policy: 9
        }
    );
}

/// The lead's snapshot as the runtime writes it for a candidate: one message, whose only block is
/// the candidate, with no owner text in it.
fn candidate_write(expected: Option<u64>, run: &str, id: &str) -> SnapshotWrite {
    SnapshotWrite {
        record: storage::RunContextRecord {
            run_id: run.into(),
            role: "Orchestrator".into(),
            name: "lead".into(),
            parent_run_id: None,
            config_json: serde_json::json!({"thread_id":LEAD_A}).to_string(),
            messages_json: r#"[{"role":"user","content":[{"type":"text","text":"candidate"}]}]"#
                .into(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Checkpoint".into(),
            restorable: true,
            updated_at_ns: 1,
            host_inputs_json: "[]".into(),
        },
        expected_snapshot_revision: expected,
        binding: None,
        status: ProvenanceStatus::Verified {
            evidence: ProvenanceEvidence::CompletePositionMap,
        },
        map: ProvenanceMap {
            version: PROVENANCE_FORMAT_VERSION,
            raw_message_count: 1,
            checkpoint_count: 0,
            messages: vec![MessageProvenance {
                raw_index: 0,
                ordinal: 0,
                blocks: vec![BlockProvenance {
                    block_index: 0,
                    origin: BlockOrigin::DiscordCandidate {
                        candidate_id: id.into(),
                    },
                    excluded_reason: Some(ExcludedReason::GeneratedBoundary),
                }],
            }],
        },
    }
}

fn accept(
    h: &StorageHandle,
    id: &str,
    core: &str,
    write: SnapshotWrite,
) -> Result<Option<SnapshotReceipt>, storage::StorageError> {
    h.accept_discord_candidate(id.into(), core.into(), write, 20_000_000)
}

// Given: three waiting candidates of two leads, the oldest of one held for the owner
// When: the next candidate and the leads that wait are asked for
// Then: the oldest one that is not held comes first, per lead, and the leads come in order
#[test]
fn the_next_candidate_of_a_lead_skips_what_is_held_and_leads_are_listed_in_order() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let first = queued(enqueue(&h, 1, "901"));
    let second = queued(enqueue(&h, 2, "902"));
    let next = h
        .next_queued_discord_candidate(LEAD_A.into())
        .unwrap()
        .unwrap();
    assert_eq!(next.candidate_id, first);
    assert_eq!(
        (next.project_key.as_str(), next.intake_run_id.as_str()),
        (PROJECT, INTAKE_RUN)
    );
    assert!(
        h.next_queued_discord_candidate(LEAD_B.into())
            .unwrap()
            .is_none()
    );
    assert_eq!(
        h.discord_candidate_leads_waiting(String::new(), 10)
            .unwrap(),
        [LEAD_A]
    );
    assert!(
        h.discord_candidate_leads_waiting(LEAD_A.into(), 10)
            .unwrap()
            .is_empty()
    );
    // The first was reserved and its reservation ended in the dark: it waits for the owner.
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), first);
    assert_eq!(
        h.settle_orphaned_discord_candidates("core-b".into())
            .unwrap(),
        1
    );
    assert_eq!(
        h.next_queued_discord_candidate(LEAD_A.into())
            .unwrap()
            .unwrap()
            .candidate_id,
        second
    );
    assert!(
        h.note_discord_lead_intervention(PROJECT.into(), LEAD_A.into())
            .unwrap()
    );
    assert_eq!(
        h.next_queued_discord_candidate(LEAD_A.into())
            .unwrap()
            .unwrap()
            .candidate_id,
        first,
        "the owner acting frees what was held"
    );
}

// Given: a candidate proposed with the place its message was shown in
// When: the announcement is read, and the candidate is retired
// Then: it names the intake, its run and the place; a retired candidate has none
#[test]
fn the_announcement_names_the_place_and_goes_with_a_retired_candidate() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = queued(enqueue(&h, 1, "901"));
    let shown = h
        .discord_candidate_announcement(id.clone())
        .unwrap()
        .unwrap();
    assert_eq!(shown.intake_thread, INTAKE);
    assert_eq!(shown.intake_run_id, INTAKE_RUN);
    assert_eq!(shown.source, source_of("901"));
    assert!(h.retire_discord_candidate(id.clone()).unwrap());
    assert!(h.discord_candidate_announcement(id).unwrap().is_none());
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_candidate_sources"),
        0
    );
    let mut bad = proposal(2, "902");
    bad.source.match_ref = "x".repeat(161);
    assert!(h.enqueue_discord_candidate(bad, 1).is_err());
}

// Given: a reserved candidate and the lead run's snapshot
// When: it is accepted, and again after a lost acknowledgement
// Then: the snapshot, a receipt that is not the owner's input and the delivered state commit
//       together once; a replay adds nothing; the lead run holds the receipt that lets it record
#[test]
fn accepting_a_candidate_commits_snapshot_receipt_and_state_together_once() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = queued(enqueue(&h, 1, "901"));
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), id);
    // A snapshot that cannot commit (wrong revision) takes nothing: the candidate stays reserved.
    assert!(accept(&h, &id, CORE, candidate_write(Some(99), LEAD_RUN, &id)).is_err());
    assert_eq!(state_of(&h, &id), DiscordCandidateState::Reserved);
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 0);
    assert!(
        accept(&h, &id, CORE, candidate_write(None, LEAD_RUN, &id))
            .unwrap()
            .is_some()
    );
    assert_eq!(state_of(&h, &id), DiscordCandidateState::Delivered);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM host_input_receipts WHERE json_extract(provenance_json,'$.kind')='discord_candidate' AND text='' AND evidence_id IS NULL AND status='delivered' AND run_id='run-lead'"),
        1
    );
    assert_eq!(
        db.count("SELECT COUNT(*) FROM host_input_receipts WHERE json_extract(provenance_json,'$.kind')='user'"),
        0
    );
    assert!(h.discord_candidate_received_by(LEAD_RUN.into()).unwrap());
    assert!(!h.discord_candidate_received_by("run-other".into()).unwrap());
    assert_eq!(
        accept(&h, &id, CORE, candidate_write(None, LEAD_RUN, &id)).unwrap(),
        None
    );
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 1);
    assert_eq!(record(&h, &id, Accepted), DiscordOutcomeRecorded::Recorded);
}

// Given: a candidate that is not reserved, one reserved by another core, one whose lead was changed
//        and one whose author is held quiet since it was reserved
// When: each is accepted
// Then: every one is refused whole: no snapshot, no receipt, and the room is not given back
#[test]
fn a_candidate_that_is_not_the_lead_runs_to_take_is_refused_with_nothing_written() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let waiting = queued(enqueue(&h, 1, "901"));
    assert!(
        accept(
            &h,
            &waiting,
            CORE,
            candidate_write(None, LEAD_RUN, &waiting)
        )
        .is_err()
    );
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), waiting);
    assert!(
        accept(
            &h,
            &waiting,
            "core-b",
            candidate_write(None, LEAD_RUN, &waiting)
        )
        .is_err()
    );
    let mut child = candidate_write(None, LEAD_RUN, &waiting);
    child.record.parent_run_id = Some("run-parent".into());
    assert!(accept(&h, &waiting, CORE, child).is_err());
    assert!(
        accept(
            &h,
            "dcand-nope",
            CORE,
            candidate_write(None, LEAD_RUN, &waiting)
        )
        .is_err()
    );
    route(&h, Some(LEAD_B));
    assert!(
        accept(
            &h,
            &waiting,
            CORE,
            candidate_write(None, LEAD_RUN, &waiting)
        )
        .is_err()
    );
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 0);
    assert_eq!(db.count("SELECT COUNT(*) FROM run_contexts"), 0);

    route(&h, Some(LEAD_A));
    let again = queued(enqueue(&h, 2, "902"));
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), again);
    hold_member(&h, "5");
    assert!(accept(&h, &again, CORE, candidate_write(None, LEAD_RUN, &again)).is_err());
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 0);
    assert_eq!(
        h.discord_candidate_budget(PROJECT.into())
            .unwrap()
            .presented,
        2
    );
}

fn threaded(n: u128, message: &str, subscription: u64) -> DiscordCandidateProposal {
    let mut proposal = proposal(n, message);
    proposal.post.thread_id = Some("700".into());
    proposal.post.subscription = subscription;
    proposal
}

fn subscribe(db: &Db, subscribed: i64, subscription: i64) {
    db.sql()
        .execute(
            "INSERT INTO discord_threads(channel_id,thread_id,generation,policy,destination_thread_id,state,subscribed,subscription)
             VALUES (?1,'700',1,1,?2,'known',?3,?4)
             ON CONFLICT(channel_id,thread_id) DO UPDATE SET subscribed=?3,subscription=?4",
            rusqlite::params![PARENT, INTAKE, subscribed, subscription],
        )
        .unwrap();
}

// Given: a message of a subscribed thread, a candidate waiting and one reserved
// When: the subscription is cancelled (it counts, so a new one is another), after the Discord look
//       the host made outside every transaction
// Then: the waiting one is retired and not reserved, the reserved one is refused at its adoption,
//       retired and gives its room back: nothing of an ended subscription is shown (DC-14)
#[test]
fn a_candidate_of_a_subscription_that_ended_is_retired_at_the_reservation_and_at_the_adoption() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    subscribe(&db, 1, 3);
    let waiting = queued(
        h.enqueue_discord_candidate(threaded(1, "901", 3), 10)
            .unwrap(),
    );
    let reserved = queued(
        h.enqueue_discord_candidate(threaded(2, "902", 3), 10)
            .unwrap(),
    );
    // The first is reserved and shown to the lead's loop; the subscription ends before its adoption.
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), waiting);
    subscribe(&db, 0, 4);
    assert!(
        accept(
            &h,
            &waiting,
            CORE,
            candidate_write(None, LEAD_RUN, &waiting)
        )
        .is_err()
    );
    assert_eq!(state_of(&h, &waiting), DiscordCandidateState::Retired);
    assert_eq!(
        h.discord_candidate_budget(PROJECT.into())
            .unwrap()
            .presented,
        0
    );
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 0);
    // The second one never gets a room: it is retired by the reservation itself.
    assert!(matches!(
        reserve(&h, LEAD_A, CORE).result,
        DiscordCandidateReserve::NothingQueued
    ));
    assert_eq!(state_of(&h, &reserved), DiscordCandidateState::Retired);
    assert_eq!(
        h.discord_candidate_budget(PROJECT.into())
            .unwrap()
            .presented,
        0
    );
    // A new subscription is another one: the old candidate does not come back.
    subscribe(&db, 1, 5);
    assert!(matches!(
        reserve(&h, LEAD_A, CORE).result,
        DiscordCandidateReserve::NothingQueued
    ));
}

// Given: a candidate of a channel whose connection generation or policy version moved on in the
//        ledger since it was proposed, and one of a channel the ledger only knows as old as it
// When: they are reserved and accepted
// Then: the one that is certainly out of date is retired; the other is not
#[test]
fn a_candidate_older_than_the_stored_generation_or_policy_is_retired_and_a_newer_one_is_not() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let scan = |generation: i64, policy: i64| {
        db.sql()
            .execute(
                "INSERT INTO discord_scan_state(channel_id,destination_thread_id,generation,policy) VALUES (?1,?2,?3,?4)
                 ON CONFLICT(channel_id) DO UPDATE SET generation=?3,policy=?4",
                rusqlite::params![PARENT, INTAKE, generation, policy],
            )
            .unwrap();
    };
    // The host proposed under (1, 1); the ledger has not seen a version of it yet: not against it.
    let id = queued(enqueue(&h, 1, "901"));
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), id);
    scan(1, 2);
    assert!(accept(&h, &id, CORE, candidate_write(None, LEAD_RUN, &id)).is_err());
    assert_eq!(state_of(&h, &id), DiscordCandidateState::Retired);
    scan(1, 1);
    let next = queued(enqueue(&h, 2, "902"));
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), next);
    assert!(
        accept(&h, &next, CORE, candidate_write(None, LEAD_RUN, &next))
            .unwrap()
            .is_some()
    );
    // A candidate from before a new generation is out of date for good.
    let old = queued(enqueue(&h, 3, "903"));
    scan(2, 1);
    assert!(matches!(
        reserve(&h, LEAD_A, CORE).result,
        DiscordCandidateReserve::NothingQueued
    ));
    assert_eq!(state_of(&h, &old), DiscordCandidateState::Retired);
}

// Given: a candidate reserved under one intervention epoch of the project
// When: the owner acts on the lead (the epoch moves, the count starts again) and the lead's loop then
//       adopts it
// Then: it is made again under the new epoch before it is shown, so that it counts in it (a sixth
//       is not shown after four more); with no room left in the new epoch it is refused and the
//       count is not exceeded
#[test]
fn a_reservation_of_an_earlier_epoch_is_made_again_under_the_current_one_before_it_is_shown() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = queued(enqueue(&h, 1, "901"));
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), id);
    assert_eq!(
        h.discord_candidate_budget(PROJECT.into())
            .unwrap()
            .presented,
        1
    );
    assert!(
        h.note_discord_lead_intervention(PROJECT.into(), LEAD_A.into())
            .unwrap()
    );
    let reset = h.discord_candidate_budget(PROJECT.into()).unwrap();
    assert_eq!(reset.presented, 0);
    assert!(
        accept(&h, &id, CORE, candidate_write(None, LEAD_RUN, &id))
            .unwrap()
            .is_some()
    );
    let after = h.discord_candidate_budget(PROJECT.into()).unwrap();
    assert_eq!(
        (after.epoch, after.presented),
        (reset.epoch, 1),
        "it counts in the epoch it is shown in"
    );
    // Another candidate reserved before the next intervention, when the new epoch is full, is refused
    // rather than shown beyond the count.
    let late = queued(enqueue(&h, 2, "902"));
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), late);
    assert!(
        h.note_discord_lead_intervention(PROJECT.into(), LEAD_A.into())
            .unwrap()
    );
    for n in 3..=7 {
        let id = queued(enqueue(&h, n, &format!("90{n}")));
        assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), id);
        assert!(
            accept(&h, &id, CORE, candidate_write(None, LEAD_RUN, &id))
                .unwrap()
                .is_some()
        );
    }
    assert_eq!(
        h.discord_candidate_budget(PROJECT.into())
            .unwrap()
            .presented,
        5
    );
    assert!(accept(&h, &late, CORE, candidate_write(None, LEAD_RUN, &late)).is_err());
    assert_eq!(state_of(&h, &late), DiscordCandidateState::Reserved);
    assert_eq!(
        h.discord_candidate_budget(PROJECT.into())
            .unwrap()
            .presented,
        5
    );
}

fn scan_row(db: &Db, channel: &str, generation: i64, policy: i64) {
    db.sql()
        .execute(
            "INSERT INTO discord_scan_state(channel_id,destination_thread_id,generation,policy) VALUES (?1,?2,?3,?4)
             ON CONFLICT(channel_id) DO UPDATE SET generation=?3,policy=?4",
            rusqlite::params![channel, INTAKE, generation, policy],
        )
        .unwrap();
}

fn retired_through(db: &Db, channel: &str) -> i64 {
    db.sql()
        .query_row(
            "SELECT retired_through FROM discord_scan_state WHERE channel_id=?1",
            [channel],
            |r| r.get(0),
        )
        .unwrap()
}

fn on(n: u128, message: &str, channel: &str, generation: u64) -> DiscordCandidateProposal {
    let mut proposal = proposal(n, message);
    proposal.post.channel_id = channel.into();
    proposal.post.generation = generation;
    proposal
}

fn presented(h: &StorageHandle) -> u64 {
    h.discord_candidate_budget(PROJECT.into())
        .unwrap()
        .presented
}

// Given: two candidates of a source and one of another, one of the first reserved
// When: the source is taken out of the configuration (the ledger keeps its generation and policy and
//       moves only `retired_through`) and the reserved one is adopted
// Then: it is refused and retired with its room given back, no receipt written; the queued one is
//       retired by the next reservation, which gives the other source's candidate; a replay of that
//       one adds nothing; a candidate of a newer generation of the removed source still goes through
#[test]
fn a_candidate_of_a_source_taken_out_of_the_configuration_is_not_shown_after_its_reservation() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    scan_row(&db, PARENT, 1, 1);
    scan_row(&db, "201", 1, 1);
    let reserved = queued(enqueue(&h, 1, "901"));
    let waiting = queued(enqueue(&h, 2, "902"));
    let other = queued(
        h.enqueue_discord_candidate(on(3, "903", "201", 1), 10)
            .unwrap(),
    );
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), reserved);
    assert_eq!(presented(&h), 1);

    h.retire_discord_sources(
        vec![DiscordSourceEpoch {
            channel_id: "201".into(),
            generation: 1,
            policy: 1,
        }],
        1,
    )
    .unwrap();
    assert_eq!(retired_through(&db, PARENT), 1);
    assert_eq!(retired_through(&db, "201"), 0);
    assert_eq!(
        db.count("SELECT generation*10+policy FROM discord_scan_state WHERE channel_id='200'"),
        11,
        "the removed source keeps its generation and policy"
    );

    assert!(
        accept(
            &h,
            &reserved,
            CORE,
            candidate_write(None, LEAD_RUN, &reserved)
        )
        .is_err()
    );
    assert_eq!(state_of(&h, &reserved), DiscordCandidateState::Retired);
    assert_eq!(presented(&h), 0, "its room came back once");
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 0);
    assert!(!h.discord_candidate_received_by(LEAD_RUN.into()).unwrap());

    let next = reserve(&h, LEAD_A, CORE);
    assert_eq!(next.retired, 1, "the queued one of the removed source");
    assert_eq!(reserved_id(next), other);
    assert_eq!(state_of(&h, &waiting), DiscordCandidateState::Retired);
    assert!(
        accept(&h, &other, CORE, candidate_write(None, LEAD_RUN, &other))
            .unwrap()
            .is_some()
    );
    assert_eq!(presented(&h), 1);
    assert_eq!(
        accept(&h, &other, CORE, candidate_write(None, LEAD_RUN, &other)).unwrap(),
        None
    );
    assert_eq!(presented(&h), 1, "a replay counts nothing");
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 1);

    // A new generation of the removed source is not the removed one.
    let newer = queued(
        h.enqueue_discord_candidate(on(4, "904", PARENT, 2), 10)
            .unwrap(),
    );
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), newer);
    assert!(
        accept(&h, &newer, CORE, candidate_write(None, LEAD_RUN, &newer))
            .unwrap()
            .is_some()
    );
}

// Given: a candidate reserved, then its intake deleted
// When: it is adopted
// Then: it is refused and retired with its room given back, nothing written to a receipt
#[test]
fn a_candidate_of_an_intake_deleted_after_the_reservation_is_not_adopted() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = queued(enqueue(&h, 1, "901"));
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), id);
    db.sql()
        .execute(
            "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES (?1,'family',11)",
            [INTAKE],
        )
        .unwrap();
    assert!(accept(&h, &id, CORE, candidate_write(None, LEAD_RUN, &id)).is_err());
    assert_eq!(state_of(&h, &id), DiscordCandidateState::Retired);
    assert_eq!(presented(&h), 0);
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 0);
}

// Given: a reserved candidate whose post can no longer be read
// When: it is adopted, by the snapshot path and by the plain one
// Then: nothing is shown: it stays reserved with its room, no receipt, no delivered state
#[test]
fn a_candidate_whose_post_cannot_be_read_is_not_adopted() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = queued(enqueue(&h, 1, "901"));
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), id);
    db.sql()
        .execute(
            "DELETE FROM discord_candidate_posts WHERE candidate_id=?1",
            [&id],
        )
        .unwrap();
    assert!(accept(&h, &id, CORE, candidate_write(None, LEAD_RUN, &id)).is_err());
    assert_eq!(
        deliver(&h, &id, LEAD_RUN, CORE),
        DiscordCandidateDelivery::Refused
    );
    assert_eq!(state_of(&h, &id), DiscordCandidateState::Reserved);
    assert_eq!(presented(&h), 1);
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 0);
}

// Given: a candidate reserved by this core whose scope has moved on
// When: another core calls for its adoption, and then the core that holds the reservation
// Then: the other core changes nothing (still reserved, room still taken); the holder closes it
#[test]
fn only_the_core_that_holds_a_reservation_closes_it() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    scan_row(&db, PARENT, 1, 1);
    let id = queued(enqueue(&h, 1, "901"));
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), id);
    scan_row(&db, PARENT, 1, 2);
    assert!(accept(&h, &id, "core-b", candidate_write(None, LEAD_RUN, &id)).is_err());
    assert_eq!(
        deliver(&h, &id, LEAD_RUN, "core-b"),
        DiscordCandidateDelivery::Refused
    );
    assert_eq!(state_of(&h, &id), DiscordCandidateState::Reserved);
    assert_eq!(presented(&h), 1);
    assert!(accept(&h, &id, CORE, candidate_write(None, LEAD_RUN, &id)).is_err());
    assert_eq!(state_of(&h, &id), DiscordCandidateState::Retired);
    assert_eq!(presented(&h), 0);
}

// ---------------------------------------------------------------------------------------------
// P5c: the way back. A candidate of a removed source is set aside alone; the post of a candidate is
// read again only by the run that took its terminal word; what the lead recorded goes to the intake
// run with its own receipts, in the one batch of the intake's unattended room.
// ---------------------------------------------------------------------------------------------

fn current_epochs() -> Vec<DiscordSourceEpoch> {
    vec![DiscordSourceEpoch {
        channel_id: PARENT.into(),
        generation: 1,
        policy: 1,
    }]
}

/// The intake's snapshot as the runtime writes it for what the lead recorded.
fn outcome_write(run: &str, ids: &[String]) -> SnapshotWrite {
    let mut write = candidate_write(None, run, "unused");
    write.record.name = "intake".into();
    write.record.restorable = false;
    write.record.config_json = serde_json::json!({"thread_id": INTAKE}).to_string();
    write.map.messages[0].blocks[0].origin = BlockOrigin::DiscordOutcome {
        candidate_ids: ids.to_vec(),
    };
    write
}

fn outcome_claim(run: &str, notices: Vec<DiscordNotice>) -> DiscordNoticeClaim {
    DiscordNoticeClaim {
        run_id: run.into(),
        destination_thread_id: INTAKE.into(),
        notices,
    }
}

fn waiting_outcomes(h: &StorageHandle) -> Vec<DiscordPendingOutcome> {
    h.pending_discord_candidate_outcomes_of_run(INTAKE.into(), INTAKE_RUN.into(), 20)
        .unwrap()
        .outcomes
}

fn attention(db: &Db) -> i64 {
    db.sql()
        .query_row(
            "SELECT COALESCE((SELECT unattended_batches FROM discord_intake_attention WHERE destination_thread_id=?1),0)",
            [INTAKE],
            |r| r.get(0),
        )
        .unwrap()
}

fn outcome_receipts(db: &Db) -> i64 {
    db.count("SELECT COUNT(*) FROM host_input_receipts WHERE json_extract(provenance_json,'$.kind')='discord_outcome' AND text='' AND evidence_id IS NULL AND status='delivered'")
}

// Given: three queued candidates, the first of a source the owner has taken out of the
//        configuration (as the ledger shows), the second of a source with no row in the ledger, the
//        third of a source still configured
// When: each is asked about on its own
// Then: only the first is retired, with its message, and a candidate that is no longer queued is
//       never retired by it; the others wait as they did
#[test]
fn only_the_ledger_showing_a_removed_source_retires_a_queued_candidate() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    scan_row(&db, PARENT, 1, 1);
    scan_row(&db, "201", 1, 1);
    let removed = queued(enqueue(&h, 1, "901"));
    let unknown = queued(
        h.enqueue_discord_candidate(on(2, "902", "999", 1), 10)
            .unwrap(),
    );
    let kept = queued(
        h.enqueue_discord_candidate(on(3, "903", "201", 1), 10)
            .unwrap(),
    );
    let ask = |id: &str| {
        h.retire_discord_candidate_of_removed_source(id.into())
            .unwrap()
    };
    for id in [&removed, &unknown, &kept] {
        assert!(
            !ask(id),
            "nothing is confirmed while the source is configured"
        );
    }
    h.retire_discord_sources(
        vec![DiscordSourceEpoch {
            channel_id: "201".into(),
            generation: 1,
            policy: 1,
        }],
        1,
    )
    .unwrap();
    assert!(
        !ask(&unknown),
        "a source the ledger has no row for is no removal"
    );
    assert!(!ask(&kept));
    assert!(!ask("not-a-candidate"));
    assert!(ask(&removed));
    assert_eq!(state_of(&h, &removed), DiscordCandidateState::Retired);
    assert!(h.discord_candidate_post(removed.clone()).unwrap().is_none());
    assert!(!ask(&removed), "a retired candidate is retired once");
    assert_eq!(state_of(&h, &unknown), DiscordCandidateState::Queued);
    assert_eq!(state_of(&h, &kept), DiscordCandidateState::Queued);
    assert_eq!(
        h.next_queued_discord_candidate(LEAD_A.into())
            .unwrap()
            .unwrap()
            .candidate_id,
        unknown,
        "what was behind it is the head now"
    );
}

// Given: a ledger whose row of the source cannot be read
// When: the head candidate of that source is asked about
// Then: nothing is confirmed and nothing is retired
#[test]
fn a_ledger_row_that_cannot_be_read_confirms_no_removal() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    scan_row(&db, PARENT, 1, 1);
    let id = queued(enqueue(&h, 1, "901"));
    db.sql()
        .execute_batch("UPDATE discord_scan_state SET retired_through='x'")
        .unwrap();
    assert!(
        !h.retire_discord_candidate_of_removed_source(id.clone())
            .unwrap()
    );
    assert_eq!(state_of(&h, &id), DiscordCandidateState::Queued);
}

// Given: a candidate its lead took and recorded `accepted` and then `completed` for
// When: its post is asked for again by the intake run, before and after that run took each word,
//       by another run, and after the candidate was retired
// Then: only the run that took a terminal word gets the post, and `accepted` alone opens nothing
#[test]
fn the_post_is_read_again_only_by_the_run_that_took_a_terminal_word() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = delivered(&h, 1, "901");
    let again = |run: &str| {
        h.discord_candidate_reread_post(id.clone(), run.into())
            .unwrap()
            .map(|post| post.message_id)
    };
    assert_eq!(again(INTAKE_RUN), None, "nothing was recorded");
    record(&h, &id, Accepted);
    h.commit_discord_candidate_outcome_delivery(id.clone(), Accepted, INTAKE_RUN.into(), 50)
        .unwrap();
    assert_eq!(again(INTAKE_RUN), None, "`accepted` alone opens nothing");
    record(&h, &id, Completed);
    assert_eq!(again(INTAKE_RUN), None, "recorded is not taken");
    assert_eq!(
        h.commit_discord_candidate_outcome_delivery(
            id.clone(),
            Completed,
            "run-not-the-proposer".into(),
            51
        )
        .unwrap(),
        DiscordOutcomeDelivery::Refused
    );
    assert_eq!(again("run-not-the-proposer"), None);
    h.commit_discord_candidate_outcome_delivery(id.clone(), Completed, INTAKE_RUN.into(), 52)
        .unwrap();
    assert_eq!(again(INTAKE_RUN).as_deref(), Some("901"));
    assert_eq!(again("run-not-the-proposer"), None);
    assert_eq!(again(""), None);
    assert!(
        h.discord_candidate_reread_post("dcand-nope".into(), INTAKE_RUN.into())
            .unwrap()
            .is_none()
    );
    // Another candidate of the same intake is not opened by this one's word.
    let other = queued(enqueue(&h, 2, "902"));
    assert!(
        h.discord_candidate_reread_post(other, INTAKE_RUN.into())
            .unwrap()
            .is_none()
    );
    assert!(h.retire_discord_candidate(id.clone()).unwrap());
    assert_eq!(
        again(INTAKE_RUN),
        None,
        "a retired candidate has no message"
    );
}

// Given: a source whose 100 pending-notice places are taken, and two words the lead recorded
// When: the intake run takes them in one batch (no notice in it), a batch of another run comes first,
//       and the batch is replayed
// Then: another run's batch is refused whole and takes nothing; the right one writes the snapshot,
//       two receipts of their own kind and one count of the intake's room; the notices are
//       untouched; a replay adds nothing
#[test]
fn the_intake_takes_what_the_lead_recorded_with_its_own_receipts_and_one_batch_count() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = delivered(&h, 1, "901");
    filled_with_pending_notices(&h);
    record(&h, &id, Accepted);
    record(&h, &id, Completed);
    assert!(h.discord_candidate_outcomes_waiting(INTAKE.into()).unwrap());
    assert_eq!(
        h.discord_outcome_destinations(String::new()).unwrap(),
        vec![INTAKE.to_owned()]
    );
    let outcomes = waiting_outcomes(&h);
    assert_eq!(outcomes.len(), 2);
    let ids = vec![id.clone()];

    let other = h.adopt_discord_batch(
        outcome_claim("run-other", vec![]),
        outcomes.clone(),
        outcome_write("run-other", &ids),
        60,
    );
    assert!(
        matches!(
            other,
            Err(storage::StorageError::LaneDeliveryConflict("stale_outcome"))
        ),
        "{other:?}"
    );
    assert_eq!(waiting_outcomes(&h).len(), 2);
    assert_eq!((outcome_receipts(&db), attention(&db)), (0, 0));

    let saved = h
        .adopt_discord_batch(
            outcome_claim(INTAKE_RUN, vec![]),
            outcomes.clone(),
            outcome_write(INTAKE_RUN, &ids),
            61_000_000,
        )
        .unwrap();
    assert!(saved.is_some());
    assert_eq!((outcome_receipts(&db), attention(&db)), (2, 1));
    assert!(waiting_outcomes(&h).is_empty());
    assert!(!h.discord_candidate_outcomes_waiting(INTAKE.into()).unwrap());
    assert!(
        h.discord_outcome_destinations(String::new())
            .unwrap()
            .is_empty()
    );
    for word in [Accepted, Completed] {
        assert!(
            h.discord_candidate_outcome_taken(id.clone(), word, INTAKE_RUN.into())
                .unwrap()
        );
    }
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_notices WHERE state='pending'"),
        100,
        "the notices were not touched"
    );
    assert_eq!(
        h.adopt_discord_batch(
            outcome_claim(INTAKE_RUN, vec![]),
            outcomes,
            outcome_write(INTAKE_RUN, &ids),
            62_000_000,
        )
        .unwrap(),
        None
    );
    assert_eq!((outcome_receipts(&db), attention(&db)), (2, 1));
    assert_eq!(
        db.count("SELECT COUNT(*) FROM host_input_receipts WHERE json_extract(provenance_json,'$.kind')='user'"),
        0,
        "no receipt of the owner's input"
    );
}

// Given: two words the lead recorded and the intake took in one batch, the lead's conversation with
//        a title, and a candidate that was retired afterwards
// When: the intake's history inputs are read the three ways the host reads them
// Then: each reading shows both words, in the order of their words, with the lead's conversation and
//       no text; the retired candidate's words stay; a receipt written by hand for a word the
//       ledger never gave this run is no input at all
#[test]
fn the_receipts_an_adoption_writes_are_read_as_reports_by_every_reader() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = delivered(&h, 1, "901");
    filled_with_pending_notices(&h);
    record(&h, &id, Accepted);
    record(&h, &id, Completed);
    let ids = vec![id.clone()];
    h.adopt_discord_batch(
        outcome_claim(INTAKE_RUN, vec![]),
        waiting_outcomes(&h),
        outcome_write(INTAKE_RUN, &ids),
        61_000_000,
    )
    .unwrap()
    .unwrap();
    db.sql()
        .execute(
            "INSERT INTO threads(thread_id,title,created_at_ns,updated_at_ns,source) VALUES (?1,'Release planning',1,1,'runtime')",
            [LEAD_A],
        )
        .unwrap();
    // A receipt written by hand for a word the ledger never recorded.
    db.sql()
        .execute(
            "INSERT INTO host_input_receipts(prompt_id,run_id,root_run_id,text,status,accepted_at_ns,status_at_ns,provenance_json)
             VALUES (?1,?2,?2,'','delivered',61000001,61000001,?3)",
            rusqlite::params![
                format!("{DISCORD_OUTCOME_RECEIPT_PREFIX}{id}:declined"),
                INTAKE_RUN,
                serde_json::json!({"kind":"discord_outcome","candidate_id":id,
                    "outcome":"declined","destination_thread_id":INTAKE})
                .to_string()
            ],
        )
        .unwrap();
    assert!(h.retire_discord_candidate(id.clone()).unwrap());

    let read = storage::Database::open(&db.config).unwrap();
    let report = |word| {
        storage::host_input::DiscordReport::Outcome(storage::host_input::DiscordOutcomeReport {
            candidate_id: id.clone(),
            intake_thread: INTAKE.into(),
            outcome: word,
            lead_thread: LEAD_A.into(),
            lead_title: Some("Release planning".into()),
        })
    };
    let history = read.delivered_host_input_history(INTAKE_RUN).unwrap();
    let reports: Vec<_> = history
        .iter()
        .map(|input| (input.text.clone(), input.discord_report.clone()))
        .collect();
    assert_eq!(
        reports,
        vec![
            (None, Some(report(Accepted))),
            (None, Some(report(Completed)))
        ]
    );
    let headers = read.delivered_host_input_headers().unwrap();
    assert_eq!(
        headers
            .iter()
            .map(|header| (header.prompt_id.as_str(), header.is_discord_report))
            .collect::<Vec<_>>(),
        vec![
            (
                "discord-outcome:dcand-00000000000000000000000000000001:accepted",
                true
            ),
            (
                "discord-outcome:dcand-00000000000000000000000000000001:completed",
                true
            ),
            (
                "discord-outcome:dcand-00000000000000000000000000000001:declined",
                true
            ),
        ],
        "the headers carry the kind; the per-receipt read below decides what is a row"
    );
    for (header, want) in headers.iter().zip([Some(Accepted), Some(Completed), None]) {
        assert_eq!(
            read.discord_report_delivery(&header.prompt_id).unwrap(),
            want.map(report),
            "{}",
            header.prompt_id
        );
    }
}

// Given: a candidate the lead's run took through the real adoption, and receipts written by hand that
//        the ledger does not stand behind: one for a candidate that was never delivered, one of a run
//        that did not take it, one for another conversation, and one with a receipt ID that is not
//        the candidate's own; then the candidate is retired
// When: the lead's history inputs are read the three ways the host reads them
// Then: the real receipt is the notice the lead was told, with where the intake read it and no text,
//       and nothing of the owner's; every forged one is no input at all; once retired the real one is
//       none either, as the ledger forgets where the candidate was read
#[test]
fn the_receipt_an_adoption_writes_is_read_as_the_notice_the_lead_was_told_by_every_reader() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let id = queued(enqueue(&h, 1, "901"));
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), id);
    assert!(
        accept(&h, &id, CORE, candidate_write(None, LEAD_RUN, &id))
            .unwrap()
            .is_some()
    );
    let forged = |prompt: &str, candidate: &str, run: &str, destination: &str| {
        db.sql()
            .execute(
                "INSERT INTO host_input_receipts(prompt_id,run_id,root_run_id,text,status,accepted_at_ns,status_at_ns,provenance_json)
                 VALUES (?1,?2,?2,'','delivered',61000001,61000001,?3)",
                rusqlite::params![
                    prompt,
                    run,
                    serde_json::json!({"kind":"discord_candidate","candidate_id":candidate,
                        "destination_thread_id":destination})
                    .to_string()
                ],
            )
            .unwrap();
    };
    let other_run = delivered(&h, 3, "903");
    forged(
        &format!("{DISCORD_CANDIDATE_RECEIPT_PREFIX}{other_run}"),
        &other_run,
        "run-other",
        LEAD_A,
    );
    let elsewhere = delivered(&h, 4, "904");
    forged(
        &format!("{DISCORD_CANDIDATE_RECEIPT_PREFIX}{elsewhere}"),
        &elsewhere,
        LEAD_RUN,
        "thread-elsewhere",
    );
    let foreign = delivered(&h, 5, "905");
    forged("discord-candidate:not-its-own", &foreign, LEAD_RUN, LEAD_A);
    let never = queued(enqueue(&h, 2, "902"));
    forged(
        &format!("{DISCORD_CANDIDATE_RECEIPT_PREFIX}{never}"),
        &never,
        LEAD_RUN,
        LEAD_A,
    );

    let read = storage::Database::open(&db.config).unwrap();
    let notice =
        storage::host_input::DiscordReport::Candidate(storage::host_input::DiscordCandidateShown {
            announcement: DiscordCandidateAnnouncement {
                candidate_id: id.clone(),
                intake_thread: INTAKE.into(),
                intake_run_id: INTAKE_RUN.into(),
                source: source_of("901"),
            },
            lead_thread: LEAD_A.into(),
        });
    let shown = |read: &storage::Database| {
        read.delivered_host_input_history(LEAD_RUN)
            .unwrap()
            .iter()
            .map(|input| (input.text.clone(), input.discord_report.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(shown(&read), vec![(None, Some(notice.clone()))]);
    let headers = read.delivered_host_input_headers().unwrap();
    assert!(
        headers.iter().all(|header| header.is_discord_report),
        "the headers carry the kind; the per-receipt read decides what is a row"
    );
    assert_eq!(headers.len(), 5);
    for header in &headers {
        let want = (header.prompt_id == format!("{DISCORD_CANDIDATE_RECEIPT_PREFIX}{id}"))
            .then(|| notice.clone());
        assert_eq!(
            read.discord_report_delivery(&header.prompt_id).unwrap(),
            want,
            "{}",
            header.prompt_id
        );
    }
    assert!(h.retire_discord_candidate(id.clone()).unwrap());
    let read = storage::Database::open(&db.config).unwrap();
    assert_eq!(shown(&read), Vec::new());
    assert_eq!(
        read.discord_report_delivery(&format!("{DISCORD_CANDIDATE_RECEIPT_PREFIX}{id}"))
            .unwrap(),
        None
    );
}

// Given: notices and a recorded word, an intake whose room has one batch left, and then none
// When: they are taken in one mixed batch, and a further word is offered after the room is spent
// Then: the mixed batch is one count; with the room spent the word is refused whole, stays recorded,
//       and goes out once the owner has acted
#[test]
fn notices_and_outcomes_share_one_batch_and_the_owners_room() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let first = delivered(&h, 1, "901");
    let second = delivered(&h, 2, "902");
    filled_with_pending_notices(&h);
    record(&h, &first, Completed);
    let notices = h
        .pending_discord_notices(INTAKE.into(), current_epochs(), 19)
        .unwrap()
        .notices;
    assert_eq!(notices.len(), 19);
    let outcomes = waiting_outcomes(&h);
    assert_eq!(outcomes.len(), 1);
    db.sql()
        .execute(
            "INSERT INTO discord_intake_attention(destination_thread_id,unattended_batches) VALUES (?1,4)",
            [INTAKE],
        )
        .unwrap();
    let ids = vec![first.clone()];
    assert!(
        h.adopt_discord_batch(
            outcome_claim(INTAKE_RUN, notices),
            outcomes,
            outcome_write(INTAKE_RUN, &ids),
            70_000_000,
        )
        .unwrap()
        .is_some()
    );
    assert_eq!(attention(&db), 5, "notices and outcome were one batch");
    assert_eq!(outcome_receipts(&db), 1);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_notices WHERE state='adopted'"),
        19
    );

    record(&h, &second, Declined);
    let waiting = waiting_outcomes(&h);
    let refused = h.adopt_discord_batch(
        outcome_claim(INTAKE_RUN, vec![]),
        waiting.clone(),
        outcome_write(INTAKE_RUN, std::slice::from_ref(&second)),
        71_000_000,
    );
    assert!(
        matches!(
            refused,
            Err(storage::StorageError::LaneDeliveryConflict(
                "unattended_limit"
            ))
        ),
        "{refused:?}"
    );
    assert_eq!(attention(&db), 5);
    assert_eq!(waiting_outcomes(&h), waiting, "it stays recorded");
    h.reset_discord_attention(INTAKE.into()).unwrap();
    assert!(
        h.adopt_discord_batch(
            outcome_claim(INTAKE_RUN, vec![]),
            waiting,
            outcome_write(INTAKE_RUN, std::slice::from_ref(&second)),
            72_000_000,
        )
        .unwrap()
        .is_some()
    );
    assert_eq!((attention(&db), outcome_receipts(&db)), (1, 2));
}

// Given: a recorded word of a candidate of this intake run and one of an older run of the same intake
// When: the intake looks at what waits, for its own run
// Then: only its own run's word is offered, and the other run's word keeps waiting for its own run
#[test]
fn what_waits_for_one_run_is_judged_apart_from_what_waits_for_another() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let mine = delivered(&h, 1, "901");
    record(&h, &mine, Completed);
    let mut foreign = proposal(2, "902");
    foreign.intake_run_id = "run-intake-older".into();
    let foreign_id = queued(h.enqueue_discord_candidate(foreign, 10).unwrap());
    assert_eq!(reserved_id(reserve(&h, LEAD_A, CORE)), foreign_id);
    deliver(&h, &foreign_id, LEAD_RUN, CORE);
    let mut say_foreign = say(&foreign_id, Completed);
    say_foreign.intake_run_id = "run-intake-older".into();
    assert_eq!(
        h.record_discord_candidate_outcome(say_foreign, 31).unwrap(),
        DiscordOutcomeRecorded::Recorded
    );
    let waiting = waiting_outcomes(&h);
    assert_eq!(
        waiting
            .iter()
            .map(|o| o.candidate_id.clone())
            .collect::<Vec<_>>(),
        vec![mine.clone()],
        "the other run's word does not take a place of this run's"
    );
    assert_eq!(
        h.pending_discord_candidate_outcomes(INTAKE.into(), 10)
            .unwrap()
            .outcomes
            .len(),
        2,
        "it still waits for its own run"
    );
    assert_eq!(waiting_outcomes(&h).len(), 1);
    assert_eq!(state_of(&h, &mine), DiscordCandidateState::Delivered);
}

// Given: one candidate waiting for its lead, one delivered and answered `Accepted`, one delivered
//        and finished, and one that was answered `Accepted` and then `Completed` (two outcomes of
//        one candidate), none of the outcomes taken by the intake yet
// When: the owner's screen asks for the overview
// Then: the four live candidates are listed newest first with their post and outcome; the one
//       that waits for its lead has no outcome waiting, each of the others has one (a candidate,
//       not a count of its outcomes); asking writes nothing, and another intake sees none of it
#[test]
fn the_owners_screen_reads_the_live_candidates_and_what_waits_without_writing() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    route(&h, Some(LEAD_A));
    let accepted = delivered(&h, 1, "901");
    assert_eq!(
        record(&h, &accepted, Accepted),
        DiscordOutcomeRecorded::Recorded
    );
    let finished = delivered(&h, 2, "902");
    assert_eq!(
        record(&h, &finished, Completed),
        DiscordOutcomeRecorded::Recorded
    );
    let both = delivered(&h, 4, "904");
    assert_eq!(
        record(&h, &both, Accepted),
        DiscordOutcomeRecorded::Recorded
    );
    assert_eq!(
        record(&h, &both, Completed),
        DiscordOutcomeRecorded::Recorded
    );
    let waiting = queued(enqueue(&h, 3, "903"));
    let before = (
        db.count("SELECT COUNT(*) FROM discord_candidates"),
        db.count("SELECT COALESCE(SUM(seq),0) FROM discord_candidates"),
    );

    let listed = h
        .discord_candidate_overview(PROJECT.into(), INTAKE.into(), 10)
        .unwrap();
    let ids: Vec<_> = listed.iter().map(|row| row.candidate_id.as_str()).collect();
    assert_eq!(
        ids,
        [
            waiting.as_str(),
            both.as_str(),
            finished.as_str(),
            accepted.as_str()
        ]
    );
    assert_eq!(listed[0].outcome, None);
    assert_eq!(listed[1].outcome, Some(Completed));
    assert_eq!(listed[2].outcome, Some(Completed));
    assert_eq!(listed[3].outcome, Some(Accepted));
    assert_eq!(listed[0].post.message_id, "903");
    let waits: Vec<_> = listed.iter().map(|row| row.outcome_waiting).collect();
    assert_eq!(waits, [false, true, true, true]);

    assert_eq!(
        h.discord_candidate_overview(PROJECT.into(), INTAKE.into(), 2)
            .unwrap()
            .len(),
        2,
        "bounded"
    );
    assert!(
        h.discord_candidate_overview(PROJECT.into(), "thread-other".into(), 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        before,
        (
            db.count("SELECT COUNT(*) FROM discord_candidates"),
            db.count("SELECT COALESCE(SUM(seq),0) FROM discord_candidates"),
        ),
        "reading changes nothing"
    );
}
