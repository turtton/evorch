//! A trial's database and conversation, read while its replay may still be writing and after.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use event_bus::{Event, LifecycleEvent, MessageEvent, ToolEvent, UserQuestion};
use storage::{HostInputReceipt, HostInputStatus, HostInputTransition, Storage, StorageConfig};

use super::*;
use crate::inspection::trial::{Access, OpenMode, Writer};

const MEMBER: &str = "member-1";

fn key() -> TrialKey<'static> {
    TrialKey {
        group: GROUP,
        member: MEMBER,
        label: "baseline",
        index: 1,
    }
}

fn plain(text: &str) -> String {
    text.to_owned()
}

/// A launched group whose only trial is running: its inspector, the group the monitor
/// watches and the trial's directory.
fn running(fixture: &Fixture) -> (EvaluationInspector, Arc<Mutex<GroupRecord>>, PathBuf) {
    let record = fixture.group(GROUP, &[("thread-1", MEMBER, None)]);
    let member = fixture.member_dir(MEMBER);
    std::fs::create_dir_all(member.join("runs/baseline-1")).unwrap();
    output::write_json(
        &member.join(output::MANIFEST_FILE),
        &manifest(&["baseline"], 1, vec![run("baseline", 1, None)], false),
    )
    .unwrap();
    let (monitor, live) = fixture.launched(record);
    (
        fixture.inspector().with_monitor(monitor),
        live,
        member.join("runs/baseline-1"),
    )
}

/// The replay's database writer. It does nothing on its own, so a file that changed was
/// changed by a reader.
fn writer(trial: &Path) -> Storage {
    Storage::open(StorageConfig {
        db_path: trial.join(output::DATABASE_FILE),
        flush_interval: Duration::from_secs(3600),
        checkpoint_interval: Duration::from_secs(3600),
        ..StorageConfig::default()
    })
    .unwrap()
}

fn append(storage: &Storage, events: &[Event]) {
    let handle = storage.handle();
    for event in events {
        handle.append_event(Some("eval"), event).unwrap();
    }
    handle.barrier().unwrap();
}

fn files(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (
                path.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read(&path).unwrap_or_default(),
            )
        })
        .collect();
    files.sort();
    files
}

fn started(run: &str, parent: Option<&str>) -> Event {
    Event::new(LifecycleEvent::AgentRunStarted {
        run_id: run.into(),
        parent_run_id: parent.map(str::to_owned),
        agent_name: "agent".into(),
        role: "worker".into(),
    })
}

fn prompt(run: &str, text: &str) -> Event {
    Event::new(LifecycleEvent::TaskPromptPublished {
        run_id: run.into(),
        parent_run_id: None,
        agent_name: "agent".into(),
        role: "worker".into(),
        prompt: text.into(),
        user_text: None,
        skills: Vec::new(),
    })
}

fn message(run: &str, text: &str) -> Event {
    Event::new(MessageEvent::MessageCompleted {
        run_id: run.into(),
        text: text.into(),
    })
}

fn part(run: &str, response: &str, index: usize, total: usize, text: &str) -> Event {
    Event::new(MessageEvent::MessagePart {
        run_id: run.into(),
        response_id: response.into(),
        text: text.into(),
        index,
        total,
    })
}

fn hidden(run: &str) -> Event {
    Event::new(LifecycleEvent::TurnCompleted {
        run_id: run.into(),
        context_len: 0,
    })
}

fn delivered(run: &str, prompt_id: &str) -> Event {
    Event::new(LifecycleEvent::HostInputDelivered {
        run_id: run.into(),
        prompt_id: prompt_id.into(),
    })
}

fn receive(storage: &Storage, run: &str, prompt_id: &str, text: &str, at_ns: i64) {
    let handle = storage.handle();
    handle
        .append_host_input_accepted(
            &[],
            &[],
            None,
            &HostInputReceipt {
                provenance: storage::HostInputProvenance::User,
                prompt_id: prompt_id.into(),
                run_id: run.into(),
                root_run_id: run.into(),
                text: text.into(),
                status: HostInputStatus::Accepted,
                reason: None,
                accepted_at_ns: at_ns,
                status_at_ns: at_ns,
                evidence_id: None,
            },
        )
        .unwrap();
    handle
        .transition_host_inputs(&[HostInputTransition::new(
            prompt_id,
            HostInputStatus::Delivered,
            None,
        )])
        .unwrap();
}

fn question(id: &str, run: &str, responder: Option<event_bus::lane::QuestionResponder>) -> Event {
    Event::new(ToolEvent::UserQuestionUpdated {
        question: UserQuestion {
            id: id.into(),
            run_id: run.into(),
            root_run_id: "root".into(),
            root_name: "root".into(),
            recipient_run_ids: Vec::new(),
            group_id: format!("group-{id}"),
            group_title: "title".into(),
            group_index: 0,
            group_size: 1,
            created_at_ns: 1,
            heading: format!("heading {id}"),
            body: "body".into(),
            options: Vec::new(),
            blocking: true,
            answer: Some(format!("answer {id}")),
            answer_origin: None,
            cancelled: false,
            responder,
            routing_revision: 0,
            management_revision: None,
        },
    })
}

fn page(
    inspector: &EvaluationInspector,
    cursor: &TranscriptCursor,
    limits: &TranscriptLimits,
) -> TranscriptPage {
    match inspector.trial_transcript(&key(), cursor, limits, &plain) {
        Artifact::Present(page) => page,
        other => panic!("no page: {other:?}"),
    }
}

fn next(page: &TranscriptPage) -> TranscriptCursor {
    TranscriptCursor {
        after: page.next_after,
        skip: page.next_skip,
        root: page.root.clone(),
    }
}

/// Read pages until one says nothing more is there, returning every entry.
fn read_all(inspector: &EvaluationInspector, limits: &TranscriptLimits) -> Vec<TranscriptEntry> {
    let mut cursor = TranscriptCursor::default();
    let mut entries = Vec::new();
    for _ in 0..10_000 {
        let page = page(inspector, &cursor, limits);
        entries.extend(page.entries.clone());
        if !page.more {
            return entries;
        }
        let moved = next(&page);
        assert!(
            (moved.after, moved.skip) != (cursor.after, cursor.skip),
            "a page that says more did not move the cursor"
        );
        cursor = moved;
    }
    panic!("the pages did not end");
}

fn texts(entries: &[TranscriptEntry]) -> Vec<String> {
    entries.iter().map(|entry| entry.text.clone()).collect()
}

#[test]
fn a_running_trial_is_read_through_its_side_files_without_changing_any_file() {
    // Given: a trial whose replay holds its database open with rows still in the WAL.
    let fixture = Fixture::new();
    let (inspector, _live, trial) = running(&fixture);
    let storage = writer(&trial);
    append(
        &storage,
        &[
            started("root", None),
            prompt("root", "go"),
            message("root", "hi"),
        ],
    );
    let before = files(&trial);

    // When: the conversation is read.
    let first = page(
        &inspector,
        &TranscriptCursor::default(),
        &TranscriptLimits::default(),
    );

    // Then: it is there, and every file is as the writer left it.
    assert_eq!(texts(&first.entries), ["go", "hi"]);
    assert_eq!(files(&trial), before);

    // And: what the replay writes next is read from the same cursor.
    append(&storage, &[message("root", "more")]);
    let second = page(&inspector, &next(&first), &TranscriptLimits::default());
    assert_eq!(texts(&second.entries), ["more"]);
}

#[test]
fn a_database_the_replay_closed_while_it_verifies_is_read_as_a_snapshot() {
    // Given: a replay that closed its database, left its marker and is now running the verify
    // command: no outcome.json, no side file, and its process still running.
    let fixture = Fixture::new();
    let (inspector, _live, trial) = running(&fixture);
    let storage = writer(&trial);
    append(
        &storage,
        &[
            started("root", None),
            prompt("root", "go"),
            message("root", "done"),
        ],
    );
    storage
        .handle()
        .record_usage_requests(vec![usage("r1", "main", "gpt-test", "agent", 7)])
        .unwrap();
    drop(storage);
    assert!(!trial.join("evorch.db-wal").exists());

    // When / Then: without the marker nothing proves the writer gone, so nothing is read.
    assert!(
        inspector
            .trial_transcript(
                &key(),
                &TranscriptCursor::default(),
                &TranscriptLimits::default(),
                &plain
            )
            .is_missing()
    );
    assert!(inspector.trial_tokens(&key()).is_missing());

    // And: with it, a screen opened now reads the finished conversation and the tokens, and
    // so does one that was already following.
    output::mark_database_closed(&trial);
    let fresh = fixture
        .inspector()
        .with_monitor(inspector.monitor.clone().unwrap());
    for reader in [&inspector, &fresh] {
        assert_eq!(
            texts(&read_all(reader, &TranscriptLimits::default())),
            ["go", "done"]
        );
        assert_eq!(reader.trial_tokens(&key()).into_present(), Some(7));
    }
}

#[test]
fn only_a_process_end_that_was_seen_proves_the_writer_gone() {
    // Given: a trial whose database is closed and whose process is known only through its exit.
    let fixture = Fixture::new();
    let (inspector, live, trial) = running(&fixture);
    let storage = writer(&trial);
    append(&storage, &[started("root", None), prompt("root", "go")]);
    drop(storage);
    let wait_failed = exit(None, None, Some("cannot wait for it: boom"));
    lock(&live).members[0].exit = Some(wait_failed);

    // When / Then: a failed wait proves nothing, so the closed file is not read as a snapshot.
    assert!(inspector.trial_tokens(&key()).is_missing());

    // And: an exit that was seen does.
    lock(&live).members[0].exit = Some(exit(Some(0), None, None));
    assert_eq!(
        texts(&read_all(&inspector, &TranscriptLimits::default())),
        ["go"]
    );
}

#[test]
fn a_finished_trial_with_its_wal_content_but_no_shm_is_not_read_and_nothing_is_created() {
    // Given: a finished trial whose database lost its -shm but kept a -wal with content.
    let fixture = Fixture::new();
    let (inspector, _live, trial) = running(&fixture);
    let storage = writer(&trial);
    append(&storage, &[started("root", None), prompt("root", "go")]);
    drop(storage);
    std::fs::write(trial.join("evorch.db-wal"), b"not empty").unwrap();
    output::write_json(
        &trial.join(output::OUTCOME_FILE),
        &outcome(Status::Completed),
    )
    .unwrap();
    let before = files(&trial);

    // When / Then: it is a problem, not a guess, and no file appeared or changed.
    let read = inspector.trial_transcript(
        &key(),
        &TranscriptCursor::default(),
        &TranscriptLimits::default(),
        &plain,
    );
    assert!(matches!(read, Artifact::Problem(ref p) if p.kind == ProblemKind::Io));
    assert_eq!(files(&trial), before);
}

#[test]
fn a_finished_trial_without_side_files_opens_as_an_immutable_snapshot() {
    // Given: a finished trial whose replay left no side file.
    let fixture = Fixture::new();
    let (inspector, _live, trial) = running(&fixture);
    let storage = writer(&trial);
    append(&storage, &[started("root", None), prompt("root", "go")]);
    drop(storage);
    output::write_json(
        &trial.join(output::OUTCOME_FILE),
        &outcome(Status::Completed),
    )
    .unwrap();
    let before = files(&trial);

    // When: it is opened and read.
    let dir = Dir::open_root(&trial).into_present().unwrap();
    let opened = match inspector.open_database(&dir, Writer::Gone) {
        Artifact::Present(Access::Open(database)) => database.mode,
        _ => panic!("the database was not opened"),
    };

    // Then: it is a fixed snapshot, and nothing changed.
    assert_eq!(opened, OpenMode::Immutable);
    assert_eq!(files(&trial), before);
}

#[test]
fn a_writer_that_closes_between_the_check_and_the_open_leaves_no_file_behind() {
    // Given: a running trial whose writer closes after the side files were seen and before
    // the database is opened.
    let fixture = Fixture::new();
    let (inspector, _live, trial) = running(&fixture);
    let storage = Rc::new(RefCell::new(Some(writer(&trial))));
    append(
        storage.borrow().as_ref().unwrap(),
        &[started("root", None), prompt("root", "go")],
    );
    let held = Rc::clone(&storage);
    let _hook = on_open("opened_trial_database", "evorch.db", move |_| {
        drop(held.borrow_mut().take());
    });
    let dir = Dir::open_root(&trial).into_present().unwrap();

    // When: the open comes after the close.
    let read = inspector.open_database(&dir, Writer::Unknown);

    // Then: it fails without creating a side file.
    assert!(matches!(read, Artifact::Problem(_)));
    assert!(!trial.join("evorch.db-wal").exists());
    assert!(!trial.join("evorch.db-shm").exists());
}

#[test]
fn a_symbolic_link_or_a_journal_in_place_of_a_side_file_is_a_problem() {
    // Given: a trial database with a link where its -shm would be.
    let fixture = Fixture::new();
    let (inspector, _live, trial) = running(&fixture);
    let storage = writer(&trial);
    append(&storage, &[started("root", None)]);
    drop(storage);
    std::os::unix::fs::symlink(&fixture.outside, trial.join("evorch.db-shm")).unwrap();
    let dir = Dir::open_root(&trial).into_present().unwrap();

    // When / Then: it is refused as unsafe.
    assert!(matches!(
        inspector.open_database(&dir, Writer::Gone),
        Artifact::Problem(ref p) if p.kind == ProblemKind::UnsafePath
    ));

    // And: so is a rollback journal with content.
    std::fs::remove_file(trial.join("evorch.db-shm")).unwrap();
    std::fs::write(trial.join("evorch.db-journal"), b"x").unwrap();
    assert!(matches!(
        inspector.open_database(&dir, Writer::Gone),
        Artifact::Problem(ref p) if p.kind == ProblemKind::Io
    ));
}

#[test]
fn live_tokens_count_the_agent_and_not_the_user_simulator() {
    // Given: a running trial whose ledger holds a request of the agent and one of the simulator.
    let fixture = Fixture::new();
    let (inspector, _live, trial) = running(&fixture);
    let storage = writer(&trial);
    append(&storage, &[started("root", None)]);
    let handle = storage.handle();
    handle
        .record_usage_requests(vec![
            usage("a", "main", "gpt-test", "agent_turn", 100),
            usage("s", "main", "gpt-test", "user_simulation", 5_000),
        ])
        .unwrap();
    handle.barrier().unwrap();

    // When / Then: only the agent's tokens are counted.
    assert_eq!(inspector.trial_tokens(&key()).into_present(), Some(100));

    // And: a request committed later shows at the next read.
    handle
        .record_usage_requests(vec![usage("b", "main", "gpt-test", "agent_turn", 20)])
        .unwrap();
    handle.barrier().unwrap();
    assert_eq!(inspector.trial_tokens(&key()).into_present(), Some(120));
}

#[test]
fn a_page_that_shows_nothing_still_moves_the_cursor() {
    // Given: a root and 1100 events that show nothing, then a message.
    let fixture = Fixture::new();
    let (inspector, _live, trial) = running(&fixture);
    let storage = writer(&trial);
    let mut events = vec![started("root", None)];
    events.extend((0..1100).map(|_| hidden("root")));
    events.push(message("root", "late"));
    append(&storage, &events);

    // When: the first page is read.
    let first = page(
        &inspector,
        &TranscriptCursor::default(),
        &TranscriptLimits::default(),
    );

    // Then: it holds nothing and says there is more, and the next page has the message.
    assert!(first.entries.is_empty() && first.more);
    let second = page(&inspector, &next(&first), &TranscriptLimits::default());
    assert_eq!(texts(&second.entries), ["late"]);
}

#[test]
fn a_response_in_slices_is_returned_whole_even_when_the_scan_limit_falls_inside_it() {
    // Given: a response whose first slice is the fifth event scanned and whose other slices
    // follow, then another message.
    let fixture = Fixture::new();
    let (inspector, _live, trial) = running(&fixture);
    let storage = writer(&trial);
    let mut events = vec![started("root", None)];
    events.extend((0..3).map(|_| hidden("root")));
    events.extend([
        part("root", "r1", 0, 3, "aa"),
        part("root", "r1", 1, 3, "bb"),
        part("root", "r1", 2, 3, "cc"),
        message("root", "after"),
    ]);
    append(&storage, &events);
    let limits = TranscriptLimits {
        scan_events: 5,
        ..TranscriptLimits::default()
    };

    // When: the pages are read until none is left.
    let entries = read_all(&inspector, &limits);

    // Then: the response and the message after it are each returned once.
    assert_eq!(texts(&entries), ["aabbcc", "after"]);
}

#[test]
fn a_response_with_slices_still_missing_waits_and_then_arrives_whole() {
    // Given: a response of three slices of which one is stored.
    let fixture = Fixture::new();
    let (inspector, _live, trial) = running(&fixture);
    let storage = writer(&trial);
    append(
        &storage,
        &[
            started("root", None),
            message("root", "before"),
            part("root", "r1", 0, 3, "aa"),
        ],
    );

    // When: it is read.
    let first = page(
        &inspector,
        &TranscriptCursor::default(),
        &TranscriptLimits::default(),
    );

    // Then: only what is in front of it is returned, and nothing more is promised yet.
    assert_eq!(texts(&first.entries), ["before"]);
    assert!(!first.more);

    // And: the rest of the slices arrive, and the same cursor now returns the whole response.
    append(
        &storage,
        &[
            part("root", "r1", 1, 3, "bb"),
            part("root", "r1", 2, 3, "cc"),
        ],
    );
    let second = page(&inspector, &next(&first), &TranscriptLimits::default());
    assert_eq!(texts(&second.entries), ["aabbcc"]);
}

#[test]
fn an_oversized_row_shows_its_start_says_what_was_cut_and_the_next_page_goes_on() {
    // Given: a response bigger than a row may show, then another message.
    let fixture = Fixture::new();
    let (inspector, _live, trial) = running(&fixture);
    let storage = writer(&trial);
    append(
        &storage,
        &[
            started("root", None),
            part("root", "big", 0, 2, &"x".repeat(60)),
            part("root", "big", 1, 2, &"y".repeat(60)),
            message("root", "next"),
        ],
    );
    let limits = TranscriptLimits {
        row_bytes: 100,
        chunk_bytes: 40,
        ..TranscriptLimits::default()
    };

    // When: the pages are read.
    let entries = read_all(&inspector, &limits);

    // Then: the row shows 100 bytes in chunks, the last one saying 20 were cut, and the message follows.
    let big: Vec<_> = entries.iter().filter(|e| e.text != "next").collect();
    assert_eq!(big.iter().map(|e| e.text.len()).sum::<usize>(), 100);
    assert_eq!(big.last().unwrap().cut_bytes, 20);
    assert!(
        big.iter()
            .rev()
            .skip(1)
            .all(|e| e.continues && e.cut_bytes == 0)
    );
    assert_eq!(entries.last().unwrap().text, "next");
}

#[test]
fn a_row_cut_across_pages_by_the_entry_budget_continues_from_where_it_stopped() {
    // Given: a long message and a limit of two entries a page with small chunks.
    let fixture = Fixture::new();
    let (inspector, _live, trial) = running(&fixture);
    let storage = writer(&trial);
    let text: String = ('a'..='j').cycle().take(100).collect();
    append(
        &storage,
        &[
            started("root", None),
            message("root", &text),
            message("root", "end"),
        ],
    );
    let limits = TranscriptLimits {
        entries: 2,
        chunk_bytes: 10,
        ..TranscriptLimits::default()
    };

    // When / Then: reading to the end gives the whole text once, then the next message.
    let entries = read_all(&inspector, &limits);
    let joined: String = entries.iter().take(10).map(|e| e.text.as_str()).collect();
    assert_eq!(joined, text);
    assert_eq!(entries.len(), 11);
    assert_eq!(entries[10].text, "end");
    assert!(
        entries[..10]
            .iter()
            .enumerate()
            .all(|(n, e)| e.offset == 10 * n as u64)
    );
}

#[test]
fn follow_ups_and_answers_are_shown_once_and_only_the_users_own() {
    // Given: a root with its first input (also a receipt), an answer to the user from a child,
    // an answer meant for the lead, and a follow-up input.
    let fixture = Fixture::new();
    let (inspector, _live, trial) = running(&fixture);
    let storage = writer(&trial);
    let first = prompt("root", "first");
    let at = first
        .meta
        .wall_clock
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64;
    append(
        &storage,
        &[started("root", None), started("child", Some("root")), first],
    );
    receive(&storage, "root", "p1", "first", at - 1);
    receive(&storage, "root", "p2", "follow-up", at + 1_000);
    append(
        &storage,
        &[
            delivered("root", "p1"),
            message("root", "hello"),
            question(
                "q-user",
                "child",
                Some(event_bus::lane::QuestionResponder::User),
            ),
            question(
                "q-lead",
                "child",
                Some(event_bus::lane::QuestionResponder::Lead {
                    thread_id: "t".into(),
                }),
            ),
            delivered("root", "p2"),
        ],
    );

    // When: the conversation is read.
    let entries = read_all(&inspector, &TranscriptLimits::default());

    // Then: the first input is not repeated, the user's answer and the follow-up are there,
    // and the answer meant for the lead is not.
    assert_eq!(
        texts(&entries),
        ["first", "hello", "answer q-user", "follow-up"]
    );
    let answer = &entries[2];
    assert_eq!(answer.kind, RowKind::User);
    assert_eq!(
        answer.answer_to,
        Some(AnswerTo {
            question: "q-user".into(),
            heading: "heading q-user".into()
        })
    );
}

#[test]
fn what_the_runtime_stored_is_masked_before_it_is_cut() {
    // Given: a message whose secret would straddle the cut between two chunks.
    let fixture = Fixture::new();
    let (inspector, _live, trial) = running(&fixture);
    let storage = writer(&trial);
    append(
        &storage,
        &[started("root", None), message("root", "aaaa SECRET bbbb")],
    );
    let limits = TranscriptLimits {
        chunk_bytes: 6,
        ..TranscriptLimits::default()
    };
    let mask = |text: &str| text.replace("SECRET", "[hidden]");

    // When: it is read.
    let page = inspector
        .trial_transcript(&key(), &TranscriptCursor::default(), &limits, &mask)
        .into_present()
        .unwrap();

    // Then: no entry shows any of it.
    assert!(
        page.entries
            .iter()
            .all(|entry| !entry.text.contains("SECRE"))
    );
    let joined: String = page.entries.iter().map(|e| e.text.as_str()).collect();
    assert_eq!(joined, "aaaa [hidden] bbbb");
}

#[test]
fn a_secret_that_straddles_the_row_limit_is_masked_before_the_row_is_cut() {
    // Given: a row whose secret begins before the row limit and ends after it.
    let fixture = Fixture::new();
    let (inspector, _live, trial) = running(&fixture);
    let storage = writer(&trial);
    append(
        &storage,
        &[
            started("root", None),
            message("root", "aaaaaaaaaa SECRET-1234567890 bbbbbbbbbb"),
        ],
    );
    let limits = TranscriptLimits {
        row_bytes: 20,
        ..TranscriptLimits::default()
    };
    let mask = |text: &str| text.replace("SECRET-1234567890", "[hidden]");

    // When: it is read.
    let page = inspector
        .trial_transcript(&key(), &TranscriptCursor::default(), &limits, &mask)
        .into_present()
        .unwrap();

    // Then: no part of the secret is shown, and the cut counts the masked text.
    let shown: String = page.entries.iter().map(|e| e.text.as_str()).collect();
    assert!(!shown.contains("SECRET"), "{shown}");
    assert_eq!(shown, "aaaaaaaaaa [hidden] ");
    assert_eq!(page.entries.last().unwrap().cut_bytes, 10);
}
