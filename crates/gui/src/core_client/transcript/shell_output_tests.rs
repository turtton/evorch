//! The output of shell jobs on the cards of a transcript: which cards show it, when it is asked
//! for, and that it neither moves the view nor widens a card.
use egui_kittest::{Harness, kittest::Queryable};
use workbench_protocol::namespaces::execution::shell::{ShellJobState, ShellJobView, ShellOutput};

use super::super::tests::{State, committed, history, inline, tool_row};
use super::super::*;
use crate::core_client::transcript_shell_output::{TailKey, key_of};

fn open(cache: Cache) -> Harness<'static, State> {
    let state = State {
        cache,
        requested: BTreeSet::new(),
        effects: Vec::new(),
    };
    Harness::builder()
        .with_size(egui::vec2(700.0, 1000.0))
        .build_ui_state(
            |ui, state: &mut State| {
                let thread = ThreadId::new("thr").unwrap();
                transcript(
                    ui,
                    &mut state.requested,
                    TranscriptView {
                        cache: &state.cache,
                        scope: Scope::Thread(&thread),
                        base: None,
                        chips: None,
                    },
                    |_| {},
                    |ui, _| {
                        ui.label("after the cards");
                    },
                    &mut state.effects,
                );
            },
            state,
        )
}

fn job(uid: &str, handle: &str, call: Option<&str>, state: ShellJobState) -> ShellJobView {
    ShellJobView {
        thread: ThreadId::new("thr").unwrap(),
        run: RunId::new("s").unwrap(),
        job_uid: uid.into(),
        handle: handle.into(),
        source_call_id: call.map(Into::into),
        command: Some("make".into()),
        state,
        exit_code: None,
    }
}

fn set_state(cache: &mut Cache, uid: &str, state: ShellJobState) {
    let mut changed = cache
        .shell_jobs
        .jobs
        .get(&(RunId::new("s").unwrap(), uid.to_owned()))
        .unwrap()
        .clone();
    changed.state = state;
    cache.snapshot(workbench_protocol::events::SnapshotItem::ShellJob(changed));
}

fn started(index: u64) -> CommittedMessage {
    tool_row(
        "s",
        index,
        serde_json::json!({"tool_name": "shell", "input_summary": "make all"}),
        inline("Process running: job-1"),
    )
}

fn waited(index: u64) -> CommittedMessage {
    tool_row(
        "s",
        index,
        serde_json::json!({"tool_name": "wait", "input_summary": "wait"}),
        inline("woken"),
    )
}

fn answer(key: &TailKey, offset: u64, text: &str) -> ShellOutput {
    ShellOutput {
        thread: key.0.clone(),
        run: key.1.clone(),
        job_uid: key.2.clone(),
        available_from: 0,
        offset,
        chunk: text.into(),
        output_end: offset + text.len() as u64,
    }
}

/// What the client does with the reads a frame asked for: it begins each (once per job and
/// projection) and the core answers with `text`. Returns how many reads it sent.
fn serve(harness: &mut Harness<'static, State>, text: &str) -> usize {
    let mut sent = 0;
    for effect in std::mem::take(&mut harness.state_mut().effects) {
        if let Effect::ShellOutput(key) = effect {
            let cache = &mut harness.state_mut().cache;
            if cache.shell_output_begin(&key) {
                sent += 1;
                cache.shell_tails.read(answer(&key, 0, text));
            }
        }
    }
    sent
}

fn stream(harness: &mut Harness<'static, State>, uid: &str, offset: u64, text: &str) {
    harness.state_mut().cache.shell_tails.append(
        &key_of(&job(uid, "", None, ShellJobState::Running)),
        offset,
        text,
    );
}

fn previews(harness: &Harness<'static, State>) -> usize {
    harness.query_all_by_label_contains("Shell output").count()
}

fn poll(cache: &mut Cache, call: u64, handle: Option<&str>) {
    let mut tool = serde_json::json!({
        "thread": "thr", "run": "s", "call_id": format!("call-{call}"),
        "tool_name": "shell", "input_summary": "poll", "elapsed_ms": 0,
    });
    if let Some(handle) = handle {
        tool["shell_poll_handle"] = handle.into();
    }
    cache
        .live_tools
        .start(serde_json::from_value(tool).unwrap());
}

fn wait_card(cache: &mut Cache, call: u64) {
    cache.live_tools.start(
        serde_json::from_value(serde_json::json!({
            "thread": "thr", "run": "s", "call_id": format!("call-{call}"),
            "tool_name": "wait", "input_summary": "waiting", "elapsed_ms": 0,
        }))
        .unwrap(),
    );
}

fn shell_cache(rows: Vec<CommittedMessage>, jobs: Vec<ShellJobView>) -> Cache {
    let mut cache = history(rows);
    for job in jobs {
        cache.snapshot(workbench_protocol::events::SnapshotItem::ShellJob(job));
    }
    cache
}

// Given: a shell call committed after its job went on running, a later assistant row that
//        folds the call's group, then a wait, and a poll that names the job
// Then: with nothing pressed the group and the card are open, the job's output shows
//       beside the call's own result, it follows the stream through the wait, both the
//       started call and the poll show it while the poll runs, and the wait never does
#[test]
fn a_running_jobs_output_shows_on_its_call_through_a_wait_and_a_poll() {
    let rows = vec![
        started(0),
        committed("s", 1, "assistant", "Waiting for the build"),
    ];
    let running = job("uid", "job-1", Some("call-0"), ShellJobState::Running);
    let mut harness = open(shell_cache(rows, vec![running]));
    harness.run_steps(3);
    assert_eq!(serve(&mut harness, "A\n"), 1);
    harness.run_steps(3);
    harness.get_by_label("Shell output · job-1 · Running");
    harness.get_by_label_contains("Process running: job-1");
    harness.get_by_label_contains("A");

    wait_card(&mut harness.state_mut().cache, 2);
    stream(&mut harness, "uid", 2, "B\n");
    harness.run_steps(3);
    assert_eq!(previews(&harness), 1, "a wait shows no output of its own");
    harness.get_by_label_contains("B");

    poll(&mut harness.state_mut().cache, 3, Some("job-1"));
    stream(&mut harness, "uid", 4, "C\n");
    harness.run_steps(3);
    assert_eq!(previews(&harness), 2, "the started call and the poll");
    assert_eq!(
        harness.query_all_by_label_contains("A\nB\nC").count(),
        2,
        "both show the one output"
    );
    assert_eq!(
        serve(&mut harness, "unused"),
        0,
        "no read for the second card"
    );

    harness.state_mut().cache.live_tools.finish(
        "s",
        "call-3",
        workbench_protocol::namespaces::execution::ToolActivityStatus::Succeeded,
        Some(10),
    );
    harness.run_steps(3);
    assert_eq!(
        previews(&harness),
        1,
        "a poll that ended shows its own result"
    );
}

// Given: calls that name no job, a job in another run, one claimed by two calls, and a poll
//        with a handle two jobs carry
// Then: none of them shows output
#[test]
fn a_call_that_does_not_name_exactly_one_job_of_its_run_shows_no_output() {
    let rows = vec![started(0), committed("s", 1, "assistant", "done")];
    let mut other_run = job("other", "job-9", Some("call-0"), ShellJobState::Running);
    other_run.run = RunId::new("elsewhere").unwrap();
    let mut harness = open(shell_cache(rows, vec![other_run]));
    harness.run_steps(3);
    assert_eq!(previews(&harness), 0, "the job of another run");

    let rows = vec![started(0), committed("s", 1, "assistant", "done")];
    let two = vec![
        job("a", "job-1", Some("call-0"), ShellJobState::Running),
        job("b", "job-2", Some("call-0"), ShellJobState::Running),
    ];
    let mut cache = shell_cache(rows, two);
    poll(&mut cache, 5, Some("job-1"));
    let same_handle = job("c", "job-1", None, ShellJobState::Running);
    cache.snapshot(workbench_protocol::events::SnapshotItem::ShellJob(
        same_handle,
    ));
    let mut harness = open(cache);
    harness.run_steps(3);
    assert_eq!(previews(&harness), 0, "ambiguous call and ambiguous handle");

    let mut cache = shell_cache(
        vec![waited(0), committed("s", 1, "assistant", "done")],
        vec![job("d", "job-1", None, ShellJobState::Running)],
    );
    poll(&mut cache, 6, None);
    poll(&mut cache, 7, Some("job-77"));
    let mut harness = open(cache);
    harness.run_steps(3);
    assert_eq!(
        previews(&harness),
        0,
        "no handle, an unknown handle, a wait"
    );
}

// Given: a running job's group, open by default
// When: the person closes the group, then reopens it and closes the card, and the output and
//       the job's state change
// Then: what was closed by hand stays closed; an opened card keeps its output after the job ends
#[test]
fn what_the_person_closed_stays_closed_and_what_was_opened_outlives_the_job() {
    let rows = vec![started(0), committed("s", 1, "assistant", "building")];
    let running = job("uid", "job-1", Some("call-0"), ShellJobState::Running);
    let mut harness = open(shell_cache(rows, vec![running]));
    harness.run_steps(3);
    serve(&mut harness, "first\n");
    harness.run_steps(3);
    assert_eq!(previews(&harness), 1);

    harness.get_by_label_contains("1 tool call").click();
    harness.run_steps(3);
    assert_eq!(previews(&harness), 0, "closed by hand");
    stream(&mut harness, "uid", 6, "second\n");
    harness.run_steps(3);
    assert_eq!(previews(&harness), 0, "an update does not reopen it");

    harness.get_by_label_contains("1 tool call").click();
    harness.run_steps(3);
    assert_eq!(previews(&harness), 1);
    harness.get_by_label("make all").click();
    harness.run_steps(3);
    assert_eq!(previews(&harness), 0, "the card closed by hand");
    stream(&mut harness, "uid", 13, "third\n");
    harness.run_steps(3);
    assert_eq!(previews(&harness), 0);

    harness.get_by_label("make all").click();
    harness.run_steps(3);
    set_state(
        &mut harness.state_mut().cache,
        "uid",
        ShellJobState::Completed,
    );
    stream(&mut harness, "uid", 19, "last\n");
    harness.run_steps(3);
    harness.get_by_label("Shell output · job-1 · Completed");
    harness.get_by_label_contains("last");
    harness.get_by_label_contains("Process running: job-1");
}

// Given: a job that ends while nothing was pressed
// Then: its group closes by itself, and a screen that changes no more asks for no repaint
#[test]
fn an_unpressed_group_closes_when_the_job_ends_and_the_screen_then_rests() {
    let rows = vec![started(0), committed("s", 1, "assistant", "building")];
    let running = job("uid", "job-1", Some("call-0"), ShellJobState::Running);
    let mut harness = open(shell_cache(rows, vec![running]));
    harness.run_steps(3);
    serve(&mut harness, "x");
    harness.run_steps(3);
    assert_eq!(previews(&harness), 1);
    harness
        .try_run()
        .expect("a running job alone does not keep redrawing");

    set_state(
        &mut harness.state_mut().cache,
        "uid",
        ShellJobState::Completed,
    );
    harness.run_steps(3);
    assert_eq!(previews(&harness), 0);
    harness
        .try_run()
        .expect("a finished job does not keep redrawing");
}

// Given: a card scrolled far out of view, the same job on two cards in view, and the job of
//        a closed group
// Then: only what is in view is read, each job once
#[test]
fn only_the_output_in_view_is_read_and_once_per_job() {
    let mut rows = vec![started(0), committed("s", 1, "assistant", "above the view")];
    rows.extend((0..60).map(|n| committed("r", 100 + n, "user", &format!("Question {n}"))));
    let running = job("uid", "job-1", Some("call-0"), ShellJobState::Running);
    let mut harness = open(shell_cache(rows, vec![running]));
    let mut sent = 0;
    for _ in 0..4 {
        harness.run_steps(2);
        sent += serve(&mut harness, "x");
    }
    assert_eq!(sent, 0, "the card is far above the view");

    let rows = vec![started(0), committed("s", 1, "assistant", "building")];
    let running = job("uid", "job-1", Some("call-0"), ShellJobState::Running);
    let mut cache = shell_cache(rows, vec![running]);
    poll(&mut cache, 3, Some("job-1"));
    let mut harness = open(cache);
    let mut sent = 0;
    for _ in 0..4 {
        harness.run_steps(2);
        sent += serve(&mut harness, "x");
    }
    assert_eq!(previews(&harness), 2);
    assert_eq!(sent, 1, "two cards in view, one read");

    let rows = vec![started(0), committed("s", 1, "assistant", "building")];
    let ended = job("uid", "job-1", Some("call-0"), ShellJobState::Completed);
    let mut harness = open(shell_cache(rows, vec![ended]));
    let mut sent = 0;
    for _ in 0..4 {
        harness.run_steps(2);
        sent += serve(&mut harness, "x");
    }
    assert_eq!(previews(&harness), 0);
    assert_eq!(
        sent, 0,
        "a group that is closed draws nothing and reads nothing"
    );
}

// Given: output in every state a block can have: waiting for the read, empty, refused, short,
//        far taller than the block, with a gap
// Then: the card is as tall in each, so nothing below it moves
#[test]
fn the_output_block_keeps_its_height_in_every_state() {
    let rows = vec![started(0), committed("s", 1, "assistant", "building")];
    let running = job("uid", "job-1", Some("call-0"), ShellJobState::Running);
    let mut harness = open(shell_cache(rows, vec![running]));
    harness.run_steps(3);
    let below = |harness: &Harness<'static, State>| {
        let title = harness.get_by_label_contains("Shell output").rect().min.y;
        harness.get_by_label("after the cards").rect().min.y - title
    };
    let waiting = below(&harness);
    let key = key_of(&job("uid", "job-1", None, ShellJobState::Running));
    harness.state_mut().cache.shell_output_begin(&key);
    harness.run_steps(3);
    assert_eq!(below(&harness), waiting, "asked");
    harness
        .state_mut()
        .cache
        .shell_tails
        .read(answer(&key, 0, ""));
    harness.run_steps(3);
    assert_eq!(below(&harness), waiting, "empty");
    let long = (0..400).map(|n| format!("line {n}\n")).collect::<String>();
    harness
        .state_mut()
        .cache
        .shell_tails
        .read(answer(&key, 0, &long));
    harness.run_steps(3);
    assert_eq!(below(&harness), waiting, "far taller than the block");
    harness
        .state_mut()
        .cache
        .shell_tails
        .append(&key, 5000, "gap\n");
    harness.run_steps(3);
    assert_eq!(below(&harness), waiting, "with a gap");
}

// Given: a view anchored on a message below a folded group
// When: its job appears, so the group opens and the output shows, and then the job ends, so
//       the group closes again, with nothing else changed above
// Then: the message stays where it was on the screen both times
#[test]
fn the_view_keeps_its_place_when_output_appears_and_disappears_above_it() {
    let mut rows = vec![started(0), committed("s", 1, "assistant", "building")];
    rows.extend((0..60).map(|n| committed("r", 100 + n, "user", &format!("Question {n}"))));
    let mut harness = open(shell_cache(rows, vec![]));
    harness.run_steps(3);
    harness.get_by_label("You: Question 30").scroll_to_me();
    harness.run_steps(3);
    let before = harness.get_by_label("You: Question 30").rect();

    harness
        .state_mut()
        .cache
        .snapshot(workbench_protocol::events::SnapshotItem::ShellJob(job(
            "uid",
            "job-1",
            Some("call-0"),
            ShellJobState::Running,
        )));
    harness.run_steps(4);
    let opened = harness.get_by_label("You: Question 30").rect();
    assert!(
        (opened.min.y - before.min.y).abs() < 1.0,
        "the message moved from {before:?} to {opened:?} when the group opened"
    );

    set_state(
        &mut harness.state_mut().cache,
        "uid",
        ShellJobState::Completed,
    );
    harness.run_steps(4);
    let closed = harness.get_by_label("You: Question 30").rect();
    assert!(
        (closed.min.y - before.min.y).abs() < 1.0,
        "the message moved from {before:?} to {closed:?} when the group closed"
    );
}
