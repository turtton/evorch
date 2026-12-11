//! The window of a trial's conversation, without a screen: what is read next, what the window
//! keeps and drops, and what is never shown twice.
use super::transcript::{Ask, Caps, Kind, Move, Transcript, Unreadable};
use workbench_protocol::{
    ids::{EvaluationGroupId, EvaluationMemberId, OperationId},
    management::ArtifactPresence,
    namespaces::evaluation::{
        EvaluationAnswerRef, EvaluationTranscriptCursor, EvaluationTranscriptEntry,
        EvaluationTranscriptKind, EvaluationTranscriptPage, EvaluationTrialRef,
        GetEvaluationTranscript,
    },
};

fn cursor(text: &str) -> EvaluationTranscriptCursor {
    EvaluationTranscriptCursor::new(text).unwrap()
}

fn entry(row: u64, offset: u32, text: &str) -> EvaluationTranscriptEntry {
    EvaluationTranscriptEntry {
        row,
        offset,
        kind: EvaluationTranscriptKind::Assistant,
        final_result: false,
        tool: None,
        text: text.into(),
        continues: false,
        cut_bytes: 0,
        answer_to: None,
    }
}

fn answer(row: u64, question: &str) -> EvaluationTranscriptEntry {
    EvaluationTranscriptEntry {
        kind: EvaluationTranscriptKind::User,
        answer_to: Some(EvaluationAnswerRef {
            question: question.into(),
            heading: format!("Heading of {question}"),
        }),
        ..entry(row, 0, "yes")
    }
}

fn page(
    entries: Vec<EvaluationTranscriptEntry>,
    next: &str,
    more: bool,
) -> EvaluationTranscriptPage {
    EvaluationTranscriptPage {
        presence: ArtifactPresence::Present,
        problem: None,
        entries,
        next: cursor(next),
        more,
    }
}

fn rows_of(page_rows: &[u64]) -> Vec<EvaluationTranscriptEntry> {
    page_rows.iter().map(|row| entry(*row, 0, "x")).collect()
}

fn small(entries: usize) -> Transcript {
    Transcript::with_caps(Caps {
        entries,
        bytes: usize::MAX / 4,
    })
}

fn request(ask: &Ask) -> GetEvaluationTranscript {
    GetEvaluationTranscript {
        operation_id: OperationId::new("op").unwrap(),
        group: EvaluationGroupId::new("g").unwrap(),
        member: EvaluationMemberId::new("m").unwrap(),
        trial: EvaluationTrialRef {
            label: "baseline".into(),
            index: 1,
        },
        after: ask.after.clone(),
    }
}

/// Asks what the window wants next (the poll interval has passed) and answers it.
fn step(transcript: &mut Transcript, live: bool, answer: EvaluationTranscriptPage) -> Ask {
    let ask = transcript
        .next_ask(live, true)
        .expect("the window wants a read");
    transcript.set_request(request(&ask), ask.clone());
    transcript.accept(&ask, answer, live);
    ask
}

fn shown(transcript: &mut Transcript) -> Vec<u64> {
    transcript.rows().iter().map(|row| row.row).collect()
}

// Given: a trial that runs, and a page that said nothing more could be read yet
// When: the window is asked what to read next, with and without the poll interval passed
// Then: it waits for the interval and then reads from the same cursor again; a trial that has
//       ended is not read again once the reader has caught up
#[test]
fn a_page_that_caught_up_is_only_a_pause_while_the_trial_runs() {
    let mut transcript = small(100);
    let first = step(&mut transcript, true, page(rows_of(&[1, 2]), "c1", false));
    assert_eq!(first.after, None);
    assert!(transcript.caught_up);
    assert_eq!(transcript.next_ask(true, false), None);
    let again = transcript.next_ask(true, true).unwrap();
    assert_eq!(
        again,
        Ask {
            kind: Kind::Forward,
            after: Some(cursor("c1"))
        }
    );
    transcript.set_request(request(&again), again.clone());
    assert_eq!(transcript.next_ask(true, true), None, "one read at a time");
    // An empty answer moves nothing but the cursor it came back with.
    transcript.accept(&again, page(vec![], "c1", false), true);
    assert_eq!(shown(&mut transcript), [1, 2]);
    assert_eq!(transcript.next_ask(false, true), None);
}

// Given: a page that says more can be read right now
// When: it is accepted
// Then: the next read is asked for at once, with no interval
#[test]
fn a_page_with_more_is_followed_at_once() {
    let mut transcript = small(100);
    step(&mut transcript, true, page(rows_of(&[1]), "c1", true));
    let next = transcript.next_ask(true, false).expect("read on at once");
    assert_eq!(next.after, Some(cursor("c1")));
}

// Given: a followed conversation with a window of four lines
// When: pages arrive while the reader is at the end, then while they are above it
// Then: at the end the oldest lines are dropped; above it, no line is dropped or moved, the
//       window grows up to twice its size and then waits, and reading to the end drops the lines
//       read and goes on
#[test]
fn the_oldest_lines_are_dropped_only_while_the_reader_is_at_the_end() {
    let mut transcript = small(4);
    step(&mut transcript, true, page(rows_of(&[1, 2]), "c1", true));
    step(&mut transcript, true, page(rows_of(&[3, 4]), "c2", true));
    step(&mut transcript, true, page(rows_of(&[5, 6]), "c3", false));
    assert_eq!(shown(&mut transcript), [3, 4, 5, 6]);
    assert!(transcript.has_earlier());

    transcript.scroll.at_bottom = false;
    step(&mut transcript, true, page(rows_of(&[7, 8]), "c4", false));
    assert_eq!(
        shown(&mut transcript),
        [3, 4, 5, 6, 7, 8],
        "nothing dropped"
    );
    step(&mut transcript, true, page(rows_of(&[9, 10]), "c5", false));
    assert_eq!(shown(&mut transcript), [3, 4, 5, 6, 7, 8, 9, 10]);
    assert!(transcript.paused(true));
    assert_eq!(
        transcript.next_ask(true, true),
        None,
        "twice the window: it waits"
    );

    transcript.scroll.at_bottom = true;
    assert!(!transcript.paused(true));
    let ask = step(&mut transcript, true, page(rows_of(&[11, 12]), "c6", false));
    assert_eq!(ask.after, Some(cursor("c5")));
    assert_eq!(shown(&mut transcript), [9, 10, 11, 12]);
}

// Given: a conversation of an ended trial, read from its start into a window of four lines
// When: the window is full, then later lines are asked for, then earlier ones, then the latest
// Then: reading stops at a full window; Show later moves the window on by a page; Show earlier
//       brings back the page before it without repeating a line even when the core's page now
//       reaches further; Back to latest reads the newest page again
#[test]
fn a_window_is_moved_a_page_at_a_time_without_repeating_a_line() {
    let mut transcript = small(4);
    step(&mut transcript, false, page(rows_of(&[1, 2]), "c1", true));
    step(&mut transcript, false, page(rows_of(&[3, 4]), "c2", true));
    assert_eq!(transcript.next_ask(false, true), None, "the window is full");
    assert!(transcript.has_later(false));

    transcript.wanted = Some(Move::Later);
    step(&mut transcript, false, page(rows_of(&[5, 6]), "c3", false));
    assert_eq!(shown(&mut transcript), [3, 4, 5, 6]);
    assert_eq!(transcript.scroll.to_row, Some((5, true)));
    assert!(!transcript.has_later(false));

    transcript.wanted = Some(Move::Earlier);
    let earlier = transcript.next_ask(false, true).unwrap();
    assert_eq!((earlier.kind, earlier.after.clone()), (Kind::Earlier, None));
    transcript.set_request(request(&earlier), earlier.clone());
    // The page read again from its start now holds a line that the next page began with.
    transcript.accept(&earlier, page(rows_of(&[1, 2, 3]), "c2", false), false);
    assert_eq!(shown(&mut transcript), [1, 2, 3, 4], "no line twice");
    assert!(transcript.has_later(false));

    transcript.wanted = Some(Move::Latest);
    let latest = transcript.next_ask(false, true).unwrap();
    assert_eq!(
        (latest.kind, latest.after.clone()),
        (Kind::Latest, Some(cursor("c2")))
    );
    transcript.set_request(request(&latest), latest.clone());
    transcript.accept(&latest, page(rows_of(&[5, 6, 7]), "c4", false), false);
    assert_eq!(shown(&mut transcript), [5, 6, 7]);
    assert!(transcript.at_newest() && transcript.scroll.bottom_once);
}

// Given: three pages of a conversation, the window two lines wide, and a page read again that
//        now reaches further than it did
// When: the window moves back a page and forward again
// Then: a page that is not the newest is cut where the next page begins, so no line is shown
//       twice or lost, and the newest page, read again, takes the lines it has grown by
#[test]
fn a_page_read_again_is_cut_where_the_next_page_begins() {
    let mut transcript = small(2);
    step(&mut transcript, false, page(rows_of(&[1, 2]), "c1", true));
    transcript.wanted = Some(Move::Later);
    step(&mut transcript, false, page(rows_of(&[3, 4]), "c2", true));
    transcript.wanted = Some(Move::Later);
    step(&mut transcript, false, page(rows_of(&[5, 6]), "c3", false));
    assert_eq!(shown(&mut transcript), [5, 6]);

    for (read, expected) in [
        (rows_of(&[3, 4, 5]), vec![3, 4]),
        (rows_of(&[1, 2, 3]), vec![1, 2]),
    ] {
        transcript.wanted = Some(Move::Earlier);
        let ask = transcript.next_ask(false, true).unwrap();
        assert_eq!(ask.kind, Kind::Earlier);
        transcript.set_request(request(&ask), ask.clone());
        transcript.accept(&ask, page(read, "c9", false), false);
        assert_eq!(shown(&mut transcript), expected);
    }

    transcript.wanted = Some(Move::Later);
    let later = transcript.next_ask(false, true).unwrap();
    assert_eq!(
        (later.kind, later.after.clone()),
        (Kind::Later, Some(cursor("c1")))
    );
    transcript.set_request(request(&later), later.clone());
    transcript.accept(&later, page(rows_of(&[3, 4, 5]), "c9", false), false);
    assert_eq!(shown(&mut transcript), [3, 4], "cut where page 2 began");

    transcript.wanted = Some(Move::Later);
    let newest = transcript.next_ask(false, true).unwrap();
    assert_eq!(
        (newest.kind, newest.after.clone()),
        (Kind::Later, Some(cursor("c2")))
    );
    transcript.set_request(request(&newest), newest.clone());
    transcript.accept(&newest, page(rows_of(&[5, 6, 7]), "c4", false), false);
    assert_eq!(shown(&mut transcript), [5, 6, 7]);
    assert_eq!(
        transcript.next_ask(true, true).unwrap().after,
        Some(cursor("c4")),
        "the newest page, read again, moved where the next read goes on from"
    );
}

// Given: a question whose answer arrives as an update twice, the first page of which the window
//        then drops
// When: the rows are made
// Then: the answer is shown once, as its first row, and the later update stays hidden for good
#[test]
fn an_answer_updated_twice_is_one_row_even_after_its_first_page_is_dropped() {
    let mut transcript = small(3);
    step(
        &mut transcript,
        true,
        page(vec![answer(10, "q1"), entry(11, 0, "after")], "c1", true),
    );
    step(
        &mut transcript,
        true,
        page(vec![answer(20, "q1")], "c2", true),
    );
    let rows: Vec<_> = transcript
        .rows()
        .iter()
        .map(|row| (row.row, row.answer_heading.clone()))
        .collect();
    assert_eq!(
        rows,
        [(10, Some("Heading of q1".to_owned())), (11, None)],
        "the update of q1 at row 20 is not shown"
    );
    step(
        &mut transcript,
        true,
        page(vec![entry(30, 0, "more"), entry(31, 0, "more")], "c3", true),
    );
    assert_eq!(
        shown(&mut transcript),
        [30, 31],
        "the first answer page is gone"
    );
    step(
        &mut transcript,
        true,
        page(vec![answer(40, "q1"), answer(41, "q2")], "c4", true),
    );
    assert_eq!(
        shown(&mut transcript),
        [41],
        "q1 was shown before the window dropped it, so its update is still hidden"
    );
}

// Given: one message of a long row split over entries and pages
// When: the rows are made, with a window that begins inside the message
// Then: the entries of one row are joined, the cut count is kept from its last entry, and a window
//       that begins inside a message says so
#[test]
fn a_row_split_over_entries_is_joined() {
    let mut transcript = small(100);
    let mut head = entry(5, 0, "aa");
    head.continues = true;
    let mut tail = entry(5, 2, "bb");
    tail.cut_bytes = 77;
    step(&mut transcript, true, page(vec![head], "c1", true));
    step(
        &mut transcript,
        true,
        page(vec![tail, entry(6, 0, "next")], "c2", false),
    );
    let rows = transcript.rows().to_vec();
    assert_eq!(rows.len(), 2);
    assert_eq!((rows[0].text.as_str(), rows[0].cut_bytes), ("aabb", 77));
    assert!(!rows[0].begins_earlier);

    let mut inside = small(100);
    step(
        &mut inside,
        true,
        page(vec![entry(5, 2, "bb")], "c1", false),
    );
    assert!(inside.rows()[0].begins_earlier);
}

// Given: a read of the conversation that finds its database missing, then one that finds it
// When: both are accepted
// Then: what was read stays, the cursor is the one it was, and the next read is made from it
#[test]
fn an_unreadable_page_keeps_what_was_read_and_is_read_again_from_the_same_cursor() {
    let mut transcript = small(100);
    step(&mut transcript, true, page(rows_of(&[1]), "c1", false));
    let ask = transcript.next_ask(true, true).unwrap();
    transcript.set_request(request(&ask), ask.clone());
    transcript.accept(
        &ask,
        EvaluationTranscriptPage {
            presence: ArtifactPresence::Missing,
            problem: None,
            entries: vec![],
            next: cursor("c0"),
            more: false,
        },
        true,
    );
    assert_eq!(transcript.unreadable, Some(Unreadable::Missing));
    assert_eq!(shown(&mut transcript), [1]);
    let again = transcript.next_ask(true, true).unwrap();
    assert_eq!(again.after, Some(cursor("c1")));
    transcript.set_request(request(&again), again.clone());
    transcript.accept(&again, page(rows_of(&[2]), "c2", false), true);
    assert_eq!(transcript.unreadable, None);
    assert_eq!(shown(&mut transcript), [1, 2]);
}

// Given: a window that was read, then read again from its start (Refresh)
// When: the window is restarted
// Then: it is read forward from where it began, and what the answers map held stays
#[test]
fn refresh_reads_the_window_again_from_where_it_began() {
    let mut transcript = small(4);
    step(&mut transcript, true, page(rows_of(&[1, 2]), "c1", true));
    step(&mut transcript, true, page(rows_of(&[3, 4]), "c2", true));
    step(&mut transcript, true, page(rows_of(&[5, 6]), "c3", false));
    assert_eq!(shown(&mut transcript), [3, 4, 5, 6]);
    transcript.restart_window();
    assert!(transcript.is_empty());
    let ask = transcript.next_ask(true, false).unwrap();
    assert_eq!(
        ask.after,
        Some(cursor("c1")),
        "the window began at the second page"
    );
}
