//! The output of shell jobs on the cards of a transcript: which cards show it, when it is asked
//! for, and that it neither moves the view nor widens a card.
use egui_kittest::{Harness, kittest::Queryable};
use workbench_protocol::namespaces::execution::shell::{ShellJobState, ShellJobView, ShellOutput};

use super::super::tests::{State, committed, history, inline, tool_row};
use super::super::*;
use crate::core_client::transcript_shell_output::{TailKey, key_of};

fn open(cache: Cache) -> Harness<'static, State> {
    open_wide(cache, 700.0)
}

fn open_wide(cache: Cache, width: f32) -> Harness<'static, State> {
    let state = State {
        cache,
        requested: BTreeSet::new(),
        effects: Vec::new(),
    };
    Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(width, 1000.0))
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
                        branch: None,
                        find: None,
                        inline: None,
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

/// Saves what is drawn when `EVORCH_GUI_CAPTURE_DIR` names a directory (for review).
fn capture(harness: &mut Harness<'static, State>, name: &str) {
    if let Ok(dir) = std::env::var("EVORCH_GUI_CAPTURE_DIR") {
        let path = std::path::Path::new(&dir).join(format!("{name}.png"));
        harness.render().unwrap().save(path).unwrap();
    }
}

fn job(uid: &str, handle: &str, call: Option<&str>, state: ShellJobState) -> ShellJobView {
    job_in("s", uid, handle, call, state)
}

fn job_in(
    run: &str,
    uid: &str,
    handle: &str,
    call: Option<&str>,
    state: ShellJobState,
) -> ShellJobView {
    ShellJobView {
        thread: ThreadId::new("thr").unwrap(),
        run: RunId::new(run).unwrap(),
        job_uid: uid.into(),
        handle: handle.into(),
        source_call_id: call.map(Into::into),
        command: Some("make".into()),
        state,
        exit_code: None,
        observed_seq: 0,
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
    serve_by(harness, |_| text.to_owned())
}

fn serve_by(harness: &mut Harness<'static, State>, text: impl Fn(&TailKey) -> String) -> usize {
    let mut sent = 0;
    for effect in std::mem::take(&mut harness.state_mut().effects) {
        if let Effect::ShellOutput(key) = effect {
            let cache = &mut harness.state_mut().cache;
            if cache.shell_output_begin(&key) {
                sent += 1;
                cache.shell_tails.read(answer(&key, 0, &text(&key)));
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

fn stream_in(harness: &mut Harness<'static, State>, run: &str, uid: &str, offset: u64, text: &str) {
    let key = key_of(&job_in(run, uid, "", None, ShellJobState::Running));
    harness
        .state_mut()
        .cache
        .shell_tails
        .append(&key, offset, text);
}

fn previews(harness: &Harness<'static, State>) -> usize {
    harness.query_all_by_label_contains("Shell output").count()
}

fn poll(cache: &mut Cache, call: u64, handle: Option<&str>) {
    poll_as(cache, call, handle, "poll");
}

fn poll_as(cache: &mut Cache, call: u64, handle: Option<&str>, summary: &str) {
    poll_in(cache, "s", call, handle, summary, 0);
}

fn poll_in(
    cache: &mut Cache,
    run: &str,
    call: u64,
    handle: Option<&str>,
    summary: &str,
    elapsed_ms: u64,
) {
    let mut tool = serde_json::json!({
        "thread": "thr", "run": run, "call_id": format!("call-{call}"),
        "tool_name": "shell", "input_summary": summary, "elapsed_ms": elapsed_ms,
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
//       beside the call's own result and follows the stream through the wait (which never
//       shows it); once a poll names the job, the output moves to the poll and the started call
//       closes; when the poll ends the started call shows it again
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
    capture(&mut harness, "start_and_poll_of_one_job");
    assert_eq!(previews(&harness), 1, "the poll alone shows the output");
    assert_eq!(harness.query_all_by_label_contains("A\nB\nC").count(), 1);
    assert!(
        harness
            .query_by_label_contains("Process running: job-1")
            .is_none(),
        "the started call is closed while the poll runs"
    );
    let poll_card = harness.get_by_label("poll").rect();
    let output = harness.get_by_label_contains("Shell output").rect();
    let after = harness.get_by_label("after the cards").rect();
    assert!(
        poll_card.max.y <= output.min.y && output.max.y <= after.min.y,
        "the output is on the poll's card, the last one"
    );
    assert_eq!(
        serve(&mut harness, "unused"),
        0,
        "no read for the card that took over"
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
        "the job still runs: the started call shows it again, the ended poll does not"
    );
    harness.get_by_label_contains("Process running: job-1");
    assert_eq!(serve(&mut harness, "unused"), 0);
}

// Given: a job still running whose started call is committed and open, and then a poll of the
//        job and a second poll of it, the first one first
// Then: the output is on the newest poll alone; the older poll and the started call are
//       closed; a press on the started call opens it (what the person set wins) and shows the
//       output there too
#[test]
fn the_newest_running_poll_of_a_job_is_the_card_that_opens() {
    let rows = vec![started(0), committed("s", 1, "assistant", "building")];
    let running = job("uid", "job-1", Some("call-0"), ShellJobState::Running);
    let mut harness = open(shell_cache(rows, vec![running]));
    harness.run_steps(3);
    serve(&mut harness, "A\n");
    harness.run_steps(3);
    assert_eq!(previews(&harness), 1, "the started call, before any poll");

    poll_as(
        &mut harness.state_mut().cache,
        3,
        Some("job-1"),
        "older poll",
    );
    poll_as(
        &mut harness.state_mut().cache,
        4,
        Some("job-1"),
        "newer poll",
    );
    harness.run_steps(3);
    assert_eq!(previews(&harness), 1);
    let older = harness.get_by_label("older poll").rect();
    let newer = harness.get_by_label("newer poll").rect();
    let output = harness.get_by_label_contains("Shell output").rect();
    assert!(
        older.max.y <= newer.min.y && newer.max.y <= output.min.y,
        "the output is on the newer poll: {older:?} {newer:?} {output:?}"
    );
    assert_eq!(serve(&mut harness, "unused"), 0);

    harness.get_by_label_contains("1 tool call").click();
    harness.run_steps(3);
    harness.get_by_label("make all").click();
    harness.run_steps(3);
    assert_eq!(previews(&harness), 2, "pressed by hand: open");
    harness.get_by_label("make all").click();
    harness.run_steps(3);
    assert_eq!(previews(&harness), 1, "pressed by hand: closed");
}

// Given: a job still running whose started call is committed, the call's card closed and
//        opened again by the person, and then a poll of the job
// Then: the group stays open and the call's card stays as the person left it (open), the poll's
//       card opens too; a group the person closed stays closed whatever the card says
#[test]
fn a_card_the_person_opened_keeps_its_group_open_when_a_poll_takes_over() {
    let rows = vec![started(0), committed("s", 1, "assistant", "building")];
    let running = job("uid", "job-1", Some("call-0"), ShellJobState::Running);
    let mut harness = open(shell_cache(rows, vec![running]));
    harness.run_steps(3);
    serve(&mut harness, "A\n");
    harness.run_steps(3);
    harness.get_by_label("make all").click();
    harness.run_steps(3);
    assert_eq!(previews(&harness), 0, "the card closed by hand");
    harness.get_by_label("make all").click();
    harness.run_steps(3);
    assert_eq!(previews(&harness), 1, "opened again by hand");

    poll(&mut harness.state_mut().cache, 3, Some("job-1"));
    harness.run_steps(3);
    harness.get_by_label("make all");
    harness.get_by_label_contains("Process running: job-1");
    assert_eq!(previews(&harness), 2, "the opened card and the poll");

    harness.get_by_label_contains("1 tool call").click();
    harness.run_steps(3);
    assert!(harness.query_by_label("make all").is_none());
    assert_eq!(
        previews(&harness),
        1,
        "the group closed by hand stays closed"
    );
}

// Given: a view whose top is on the card of a running job's started call, inside its group
// When: a poll of the job starts, which closes the group and takes the output over
// Then: the group's header takes the card's place on the screen: the view is not left with the
//       group above its top
#[test]
fn a_group_closing_over_the_card_the_view_is_on_takes_its_place() {
    let mut rows: Vec<_> = (0..15)
        .map(|n| committed("s", n, "user", &format!("Early {n}")))
        .collect();
    rows.push(started(15));
    rows.push(committed("s", 16, "assistant", "building"));
    rows.extend((0..60).map(|n| committed("s", 17 + n, "user", &format!("Question {n}"))));
    let running = job("uid", "job-1", Some("call-15"), ShellJobState::Running);
    let mut harness = open(shell_cache(rows, vec![running]));
    harness.set_size(egui::vec2(700.0, 400.0));
    harness.run_steps(3);
    serve(&mut harness, "A\n");
    harness.run_steps(3);
    harness.get_by_label("make all").scroll_to_me();
    harness.run_steps(4);
    harness.hover_at(egui::pos2(300.0, 200.0));
    harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, -160.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
        modifiers: egui::Modifiers::NONE,
    });
    harness.run_steps(15);
    let card = harness.get_by_label("make all").rect();
    let header = harness.get_by_label_contains("tool call").rect();
    assert!(
        header.min.y < card.min.y - 20.0,
        "the group's header is above the card, out of the view: {header:?} {card:?}"
    );

    poll(&mut harness.state_mut().cache, 100, Some("job-1"));
    harness.run_steps(4);
    assert!(
        harness.query_by_label("make all").is_none(),
        "the group is closed"
    );
    let header = harness.get_by_label_contains("tool call").rect();
    assert!(
        (header.min.y - card.min.y).abs() < 15.0,
        "the header is at {} where the card was at {}",
        header.min.y,
        card.min.y
    );
}

// Given: two running polls of one job that were received in the opposite order to the one
//        they began in (a reconnect lists calls by id): the one begun last was received first
// Then: the output is on the one that has run the shorter time, not on the one received last
#[test]
fn the_poll_begun_last_is_the_newest_whatever_the_order_it_was_received_in() {
    let rows = vec![started(0), committed("s", 1, "assistant", "building")];
    let running = job("uid", "job-1", Some("call-0"), ShellJobState::Running);
    let mut cache = shell_cache(rows, vec![running]);
    poll_in(&mut cache, "s", 4, Some("job-1"), "begun last", 100);
    poll_in(&mut cache, "s", 3, Some("job-1"), "begun first", 5_000);
    let mut harness = open(cache);
    harness.run_steps(3);
    serve(&mut harness, "A\n");
    harness.run_steps(3);
    assert_eq!(previews(&harness), 1);
    let last = harness.get_by_label("begun last").rect();
    let first = harness.get_by_label("begun first").rect();
    let output = harness.get_by_label_contains("Shell output").rect();
    assert!(
        last.max.y <= output.min.y && output.max.y <= first.min.y,
        "the output is on the poll begun last: {last:?} {output:?} {first:?}"
    );
}

// Given: a poll of a job in another run, one whose handle two jobs of its run carry, and one
//        that names no job, each while the call that started the job is committed and open
// Then: none of them takes the output from the started call
#[test]
fn a_poll_that_does_not_name_exactly_this_job_leaves_the_started_call_open() {
    let cases: [(&str, Option<&str>); 3] = [
        ("elsewhere", Some("job-1")),
        ("s", Some("job-2")),
        ("s", None),
    ];
    for (run, handle) in cases {
        let rows = vec![started(0), committed("s", 1, "assistant", "building")];
        let jobs = vec![
            job("uid", "job-1", Some("call-0"), ShellJobState::Running),
            job("twin", "job-2", None, ShellJobState::Running),
            job("twin-2", "job-2", None, ShellJobState::Running),
        ];
        let mut cache = shell_cache(rows, jobs);
        poll_in(&mut cache, run, 3, handle, "stray poll", 0);
        let mut harness = open(cache);
        harness.run_steps(3);
        serve(&mut harness, "A\n");
        harness.run_steps(3);
        assert_eq!(previews(&harness), 1, "{run} {handle:?}");
        harness.get_by_label_contains("Process running: job-1");
    }
}

// Given: a long thread whose view is on a message below a running job's committed call, and the
//        job's output open on that call
// When: a poll of the job starts, which closes the call and opens the poll
// Then: the message in view stays where it was on screen, and nothing is read for it
#[test]
fn a_poll_taking_over_the_output_keeps_the_view_in_place() {
    let mut rows = vec![started(0), committed("s", 1, "assistant", "building")];
    rows.extend((0..60).map(|n| committed("s", 2 + n, "user", &format!("Question {n}"))));
    let running = job("uid", "job-1", Some("call-0"), ShellJobState::Running);
    let mut harness = open(shell_cache(rows, vec![running]));
    harness.set_size(egui::vec2(700.0, 400.0));
    harness.run_steps(3);
    serve(&mut harness, "A\n");
    harness.get_by_label("You: Question 20").scroll_to_me();
    harness.run_steps(4);
    let before = harness.get_by_label("You: Question 20").rect().min.y;

    poll(&mut harness.state_mut().cache, 100, Some("job-1"));
    harness.run_steps(4);
    let after = harness.get_by_label("You: Question 20").rect().min.y;
    assert!(
        (after - before).abs() < 1.0,
        "the message moved from {before} to {after}"
    );
    assert_eq!(serve(&mut harness, "unused"), 0);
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
    assert_eq!(previews(&harness), 1);
    assert_eq!(
        sent, 1,
        "the poll's card is the one open, and it is read once"
    );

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

// Given: output in every state a block can have: waiting for the read, empty, far taller than
//        the block, with a gap, refused; at a wide width and at widths where the title and
//        the note cannot both fit
// Then: the card is as tall in each, so nothing below it moves
#[test]
fn the_output_block_keeps_its_height_in_every_state_and_at_any_width() {
    for width in [700.0, 260.0, 130.0] {
        let rows = vec![started(0), committed("s", 1, "assistant", "building")];
        let running = job("uid", "job-1", Some("call-0"), ShellJobState::Running);
        let mut harness = open_wide(shell_cache(rows, vec![running]), width);
        harness.run_steps(3);
        let below = |harness: &Harness<'static, State>| {
            let title = harness.get_by_label_contains("Shell output").rect().min.y;
            harness.get_by_label("after the cards").rect().min.y - title
        };
        let waiting = below(&harness);
        let key = key_of(&job("uid", "job-1", None, ShellJobState::Running));
        harness.state_mut().cache.shell_output_begin(&key);
        harness.run_steps(3);
        assert_eq!(below(&harness), waiting, "asked at {width}");
        harness
            .state_mut()
            .cache
            .shell_tails
            .read(answer(&key, 0, ""));
        harness.run_steps(3);
        assert_eq!(below(&harness), waiting, "empty at {width}");
        let long = (0..400).map(|n| format!("line {n}\n")).collect::<String>();
        harness
            .state_mut()
            .cache
            .shell_tails
            .read(answer(&key, 0, &long));
        harness.run_steps(3);
        assert_eq!(
            below(&harness),
            waiting,
            "far taller than the block at {width}"
        );
        harness
            .state_mut()
            .cache
            .shell_tails
            .append(&key, 5000, "gap\n");
        harness.run_steps(3);
        assert_eq!(below(&harness), waiting, "with a gap at {width}");
        if width > 600.0 {
            harness.get_by_label("earlier output omitted");
        }
        harness
            .state_mut()
            .cache
            .shell_tails
            .failed(&key, "refused".into());
        harness.run_steps(3);
        assert_eq!(below(&harness), waiting, "refused at {width}");
        if width > 600.0 {
            harness.get_by_label("could not be read · earlier output omitted");
        }
    }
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

fn run_summary(id: &str, parent: Option<&str>) -> RunSummary {
    serde_json::from_value(serde_json::json!({
        "id": id, "thread": "thr", "role": "worker", "phase": "running",
        "revision": "1", "parent_run": parent,
    }))
    .unwrap()
}

// Given: the thread view and the tabs of two runs, each with a call that started a job, all
//        in one window over one cache
// Then: each job is read once however many views show it, and a tab shows its own run's
//       output and no other's
#[test]
fn run_tabs_share_one_tail_per_job_and_never_show_another_runs_output() {
    let rows_s = vec![started(0), committed("s", 1, "assistant", "building")];
    let rows_t = vec![
        tool_row(
            "t",
            0,
            serde_json::json!({"tool_name": "shell", "input_summary": "make t"}),
            inline("t started"),
        ),
        committed("t", 1, "assistant", "building t"),
    ];
    let mut cache = shell_cache(
        rows_s.clone(),
        vec![
            job_in("s", "uid", "job-1", Some("call-0"), ShellJobState::Running),
            job_in("t", "ut", "job-1", Some("call-0"), ShellJobState::Running),
        ],
    );
    cache.runs.insert("s".into(), run_summary("s", None));
    cache.runs.insert("t".into(), run_summary("t", Some("s")));
    cache.run_history.insert("s".into(), rows_s);
    cache.run_history.insert("t".into(), rows_t);
    let state = State {
        cache,
        requested: BTreeSet::new(),
        effects: Vec::new(),
    };
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(1500.0, 1000.0))
        .build_ui_state(
            |ui, state: &mut State| {
                let thread = ThreadId::new("thr").unwrap();
                let (s, t) = (RunId::new("s").unwrap(), RunId::new("t").unwrap());
                ui.columns(3, |columns| {
                    for (at, ui) in columns.iter_mut().enumerate() {
                        let scope = match at {
                            0 => Scope::Thread(&thread),
                            1 => Scope::Run {
                                thread: &thread,
                                run: &s,
                            },
                            _ => Scope::Run {
                                thread: &thread,
                                run: &t,
                            },
                        };
                        transcript(
                            ui,
                            &mut state.requested,
                            TranscriptView {
                                cache: &state.cache,
                                scope,
                                base: None,
                                chips: None,
                                branch: None,
                                find: None,
                                inline: None,
                            },
                            |_| {},
                            |_, _| {},
                            &mut state.effects,
                        );
                    }
                });
            },
            state,
        );
    let mut sent = 0;
    for _ in 0..4 {
        harness.run_steps(2);
        sent += serve_by(&mut harness, |key| {
            if key.2 == "uid" { "S-OUT" } else { "T-OUT" }.to_owned()
        });
    }
    harness.run_steps(3);
    assert_eq!(sent, 2, "one read per job, not per view");
    // The columns are the thread view, the tab of s and the tab of t, each a third of the width.
    let columns_of = |harness: &Harness<'static, State>, text: &str| -> Vec<usize> {
        let mut at: Vec<usize> = harness
            .query_all_by_label_contains(text)
            .map(|node| (node.rect().center().x / 500.0) as usize)
            .collect();
        at.sort_unstable();
        at
    };
    assert_eq!(columns_of(&harness, "Shell output"), [0, 1, 2]);
    assert_eq!(
        columns_of(&harness, "S-OUT"),
        [0, 1],
        "the thread view and the tab of s show the output of s, the tab of t does not"
    );
    assert_eq!(
        columns_of(&harness, "T-OUT"),
        [2],
        "only the tab of t shows the output of t"
    );
    stream(&mut harness, "uid", 5, "+more");
    harness.run_steps(3);
    assert_eq!(
        columns_of(&harness, "S-OUT+more"),
        [0, 1],
        "the stream of s reaches the views of s"
    );
    assert_eq!(columns_of(&harness, "T-OUT+more"), [] as [usize; 0]);
    assert_eq!(
        columns_of(&harness, "T-OUT"),
        [2],
        "and leaves the tab of t as it was"
    );
    stream_in(&mut harness, "t", "ut", 5, "+t");
    harness.run_steps(3);
    assert_eq!(
        columns_of(&harness, "T-OUT+t"),
        [2],
        "the stream of t reaches the tab of t only"
    );
    assert_eq!(columns_of(&harness, "S-OUT+more+t"), [] as [usize; 0]);
    assert_eq!(columns_of(&harness, "S-OUT+more"), [0, 1]);
}

// Given: a call that started a job while it still runs, then is committed and followed by
//        a reply, and a poll of the job that ends and is committed
// Then: the output stays on the started call across the commit with no new read, and the
//       finished poll shows its own result and none of the output
#[test]
fn a_started_call_keeps_its_output_when_committed_and_a_finished_poll_shows_its_result() {
    let mut cache = shell_cache(
        vec![],
        vec![job("uid", "job-1", Some("call-0"), ShellJobState::Running)],
    );
    cache.live_tools.start(
        serde_json::from_value(serde_json::json!({
            "thread": "thr", "run": "s", "call_id": "call-0", "tool_name": "shell",
            "input_summary": "make all", "elapsed_ms": 0,
        }))
        .unwrap(),
    );
    let mut harness = open(cache);
    harness.run_steps(3);
    assert_eq!(serve(&mut harness, "A\n"), 1);
    harness.run_steps(3);
    assert_eq!(previews(&harness), 1, "the live card of the started call");
    harness.get_by_label_contains("A");

    harness
        .state_mut()
        .cache
        .history
        .insert("thr".into(), vec![started(0)]);
    harness.run_steps(3);
    assert_eq!(previews(&harness), 1, "its committed card");
    harness.get_by_label_contains("Process running: job-1");
    assert_eq!(
        serve(&mut harness, "unused"),
        0,
        "committing asks for nothing"
    );

    harness.state_mut().cache.history.insert(
        "thr".into(),
        vec![started(0), committed("s", 1, "assistant", "building")],
    );
    harness.run_steps(3);
    assert_eq!(
        previews(&harness),
        1,
        "its group folds with the reply and stays open"
    );

    poll(&mut harness.state_mut().cache, 3, Some("job-1"));
    stream(&mut harness, "uid", 2, "C\n");
    harness.run_steps(3);
    assert_eq!(previews(&harness), 1, "the poll's card alone");
    let state = harness.state_mut();
    state.cache.live_tools.finish(
        "s",
        "call-3",
        workbench_protocol::namespaces::execution::ToolActivityStatus::Succeeded,
        Some(10),
    );
    let poll_result = tool_row(
        "s",
        3,
        serde_json::json!({"tool_name": "shell", "input_summary": "poll"}),
        inline("POLL RESULT: still running"),
    );
    state.cache.history.insert(
        "thr".into(),
        vec![
            started(0),
            committed("s", 1, "assistant", "building"),
            poll_result,
            committed("s", 4, "assistant", "still building"),
        ],
    );
    harness.run_steps(3);
    assert_eq!(
        previews(&harness),
        1,
        "the poll shows no output once it ended"
    );
    let groups: Vec<_> = harness.get_all_by_label_contains("1 tool call").collect();
    assert_eq!(groups.len(), 2);
    groups[1].click();
    harness.run_steps(3);
    harness.get_by_label("poll").click();
    harness.run_steps(3);
    harness.get_by_label_contains("POLL RESULT: still running");
    assert_eq!(
        previews(&harness),
        1,
        "the poll's result is not the job's output"
    );
}

// Given: a group and a card the person opened, with their job unknown at first
// When: the job's metadata arrives, so output appears in a card whose state did not change,
//       and then the job retires from the catalog, so it disappears
// Then: the message below stays where it was on the screen both times
#[test]
fn output_appearing_and_retiring_in_cards_opened_by_hand_does_not_move_the_view() {
    let mut rows = vec![started(0), committed("s", 1, "assistant", "building")];
    rows.extend((0..60).map(|n| committed("r", 100 + n, "user", &format!("Question {n}"))));
    let mut harness = open(shell_cache(rows, vec![]));
    harness.run_steps(3);
    harness.get_by_label_contains("1 tool call").scroll_to_me();
    harness.run_steps(3);
    harness.get_by_label_contains("1 tool call").click();
    harness.run_steps(3);
    harness.get_by_label("make all").click();
    harness.run_steps(3);
    assert_eq!(previews(&harness), 0, "no job yet");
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
    assert_eq!(previews(&harness), 1, "the metadata arrived");
    let arrived = harness.get_by_label("You: Question 30").rect();
    assert!(
        (arrived.min.y - before.min.y).abs() < 1.0,
        "the message moved from {before:?} to {arrived:?} when the output appeared"
    );

    set_state(
        &mut harness.state_mut().cache,
        "uid",
        ShellJobState::Completed,
    );
    for n in 0..32 {
        let other = job("n", &format!("job-{n}"), None, ShellJobState::Completed);
        harness
            .state_mut()
            .cache
            .snapshot(workbench_protocol::events::SnapshotItem::ShellJob(
                ShellJobView {
                    job_uid: format!("n{n}"),
                    ..other
                },
            ));
    }
    harness.run_steps(4);
    assert_eq!(previews(&harness), 0, "the job retired");
    let retired = harness.get_by_label("You: Question 30").rect();
    assert!(
        (retired.min.y - before.min.y).abs() < 1.0,
        "the message moved from {before:?} to {retired:?} when the output disappeared"
    );
}

// Given: a running job's call followed by the person's next message in the same run
// Then: the group folds under that message and still opens by itself
#[test]
fn a_group_folded_by_a_user_row_opens_for_a_running_job() {
    let rows = vec![started(0), committed("s", 1, "user", "and then?")];
    let running = job("uid", "job-1", Some("call-0"), ShellJobState::Running);
    let mut harness = open(shell_cache(rows, vec![running]));
    harness.run_steps(3);
    assert_eq!(serve(&mut harness, "x"), 1);
    harness.run_steps(3);
    assert_eq!(previews(&harness), 1);
}

#[test]
fn reading_older_shell_output_survives_the_card_being_committed_and_grouped() {
    for starts_live in [false, true] {
        let rows = if starts_live {
            vec![]
        } else {
            vec![started(0)]
        };
        let running = job("uid", "job-1", Some("call-0"), ShellJobState::Running);
        let mut cache = shell_cache(rows, vec![running]);
        if starts_live {
            poll_as(&mut cache, 0, None, "make all");
        }
        let mut harness = open(cache);
        let text: String = (0..80).map(|n| format!("Job log line {n:03}\n")).collect();
        harness.run_steps(3);
        assert_eq!(serve(&mut harness, &text), 1);
        harness.run_steps(4);
        let title = |h: &Harness<'static, State>| h.get_by_label_contains("Shell output ·").rect();
        let offset = |h: &Harness<'static, State>| {
            title(h).bottom() - h.get_by_label_contains("Job log line 000").rect().top()
        };
        let end = offset(&harness);
        let pointer = title(&harness).center_bottom() + egui::vec2(0.0, 60.0);
        harness.hover_at(pointer);
        harness.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, 300.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run_steps(24);
        let reading = offset(&harness);
        assert!(
            reading < end - 200.0,
            "must actually scroll away from the end"
        );
        harness.event(egui::Event::PointerGone);

        let assert_still_reading = |h: &Harness<'static, State>, when: &str| {
            let now = offset(h);
            assert!(
                (now - reading).abs() < 1.0,
                "{when}: shell output jumped from {reading}pt to {now}pt (end was {end}pt)"
            );
        };
        if starts_live {
            harness
                .state_mut()
                .cache
                .history
                .insert("thr".into(), vec![started(0)]);
            harness.run_steps(4);
            assert_still_reading(&harness, "tool call committed");
        }
        harness.state_mut().cache.history.insert(
            "thr".into(),
            vec![
                started(0),
                committed("s", 1, "assistant", "The job is still running"),
            ],
        );
        harness.run_steps(4);
        harness.get_by_label_contains("1 tool call");
        assert_still_reading(&harness, "assistant reply folded the group");

        let more: String = (80..90).map(|n| format!("Job log line {n:03}\n")).collect();
        stream(&mut harness, "uid", text.len() as u64, &more);
        harness.run_steps(4);
        harness.get_by_label_contains("Job log line 089");
        assert_still_reading(&harness, "more output arrived");
        assert_eq!(serve(&mut harness, "unused"), 0, "the same tail was reused");
    }
}

/// One frame of the transcript of `thr` (the same one every frame, so the area is the same)
/// on a native screen: for each pass, the shell output reads it asked for, and whether the
/// row after the cards is in view in the last one.
struct Drawn {
    reads: Vec<usize>,
    end_in_view: bool,
    repaint_now: bool,
}

fn draw_followed(ctx: &egui::Context, cache: &Cache, requested: &mut BTreeSet<String>) -> Drawn {
    let thread = ThreadId::new("thr").unwrap();
    let mut reads = Vec::new();
    let mut end_in_view = false;
    let mut output = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(700.0, 300.0),
            )),
            ..Default::default()
        },
        |ui| {
            let mut effects = Vec::new();
            transcript(
                ui,
                requested,
                TranscriptView {
                    cache,
                    scope: Scope::Thread(&thread),
                    base: None,
                    chips: None,
                    branch: None,
                    find: None,
                    inline: None,
                },
                |_| {},
                |ui, _| {
                    let end = ui.label("after the cards");
                    end_in_view = ui.is_rect_visible(end.rect);
                },
                &mut effects,
            );
            reads.push(
                effects
                    .iter()
                    .filter(|effect| matches!(effect, Effect::ShellOutput(_)))
                    .count(),
            );
        },
    );
    output.textures_delta.clear();
    Drawn {
        reads,
        end_in_view,
        repaint_now: output.viewport_output[&egui::ViewportId::ROOT]
            .repaint_delay
            .is_zero(),
    }
}

fn followed_cache(job: Option<ShellJobView>) -> Cache {
    let rows = (0..6)
        .map(|n| committed("s", n, "assistant", &format!("Row {n}")))
        .chain(job.as_ref().map(|_| started(6)))
        .collect();
    let mut cache = shell_cache(rows, job.into_iter().collect());
    let run = serde_json::from_value(serde_json::json!({
        "id": "s", "thread": "thr", "role": "worker", "phase": "running", "revision": "1",
    }))
    .unwrap();
    cache.runs.insert("s".into(), run);
    cache
}

/// What the model is writing: `lines` lines, or nothing.
fn writing(cache: &mut Cache, lines: usize) {
    let preview = (lines > 0).then(|| workbench_protocol::conversation::ComposingPreview {
        text: Some(
            (0..lines)
                .map(|n| format!("line {n}"))
                .collect::<Vec<_>>()
                .join("\n\n"),
        ),
        ..Default::default()
    });
    cache.replace_composing(
        ThreadId::new("thr").unwrap(),
        RunId::new("s").unwrap(),
        preview,
    );
}

/// Frames until the area follows the end without a second pass.
fn settle_followed(ctx: &egui::Context, cache: &Cache, requested: &mut BTreeSet<String>) {
    let mut quiet = 0;
    for _ in 0..12 {
        let drawn = draw_followed(ctx, cache, requested);
        quiet = if drawn.reads.len() == 1 { quiet + 1 } else { 0 };
        if quiet == 2 {
            return;
        }
    }
    panic!("the transcript never settled to one pass");
}

// Given: a transcript of a native screen that follows its end, for each pixel ratio
// When: what the model is writing grows, shrinks or goes in a frame
// Then: the last row is in view in that frame, which takes a second pass for it
#[test]
fn a_followed_transcript_shows_its_end_in_the_frame_the_preview_changed() {
    for ppp in [1.0, 1.25] {
        for (from, to) in [(2, 9), (9, 2), (9, 0)] {
            let ctx = egui::Context::default();
            ctx.set_pixels_per_point(ppp);
            let mut cache = followed_cache(None);
            let mut requested = BTreeSet::new();
            writing(&mut cache, from);
            settle_followed(&ctx, &cache, &mut requested);
            let steady = draw_followed(&ctx, &cache, &mut requested);
            assert!(steady.end_in_view, "ppp {ppp}: {from} lines at rest");

            writing(&mut cache, to);
            let changed = draw_followed(&ctx, &cache, &mut requested);

            assert_eq!(changed.reads.len(), 2, "ppp {ppp}: {from} -> {to} lines");
            assert!(changed.end_in_view, "ppp {ppp}: {from} -> {to} lines");
        }
    }
}

// Given: a running job's card in view, which has not read its output yet, and a frame in
//        which the model's text grows below it
// When: the frame is laid out again to follow the end
// Then: the pass that is thrown away asks for no read, and the pass that is shown asks once
#[test]
fn the_read_of_a_pass_that_is_laid_out_again_is_asked_by_the_one_that_is_shown() {
    let running = job("uid", "job-1", Some("call-6"), ShellJobState::Running);
    let ctx = egui::Context::default();
    let mut cache = followed_cache(Some(running));
    let mut requested = BTreeSet::new();
    writing(&mut cache, 1);
    settle_followed(&ctx, &cache, &mut requested);
    let steady = draw_followed(&ctx, &cache, &mut requested);
    assert_eq!(steady.reads, [1], "the card is in view and unread");

    writing(&mut cache, 3);
    let drawn = draw_followed(&ctx, &cache, &mut requested);

    assert_eq!(drawn.reads, [0, 1]);
}

// Given: the same frame when egui can draw one pass only
// Then: that pass is shown with its read, and the next frame is asked for at once
#[test]
fn a_pass_that_cannot_be_laid_out_again_keeps_its_read_and_asks_for_the_next_frame() {
    let running = job("uid", "job-1", Some("call-6"), ShellJobState::Running);
    let ctx = egui::Context::default();
    ctx.options_mut(|options| options.max_passes = std::num::NonZeroUsize::new(1).unwrap());
    let mut cache = followed_cache(Some(running));
    let mut requested = BTreeSet::new();
    writing(&mut cache, 1);
    for _ in 0..6 {
        draw_followed(&ctx, &cache, &mut requested);
    }

    writing(&mut cache, 3);
    let drawn = draw_followed(&ctx, &cache, &mut requested);

    assert_eq!(drawn.reads, [1]);
    assert!(drawn.repaint_now);
}
