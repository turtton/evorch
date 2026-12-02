use super::{Observation, RunSpans, Wall, fold, needs_observation, wall_of};
use event_bus::AgentRunPhase::{self, Done, Error, Pending, Running, Stopped, Waiting};
use std::collections::BTreeSet;
use storage::{RunStateHistory, StateTransition};

const SECOND: i64 = 1_000_000_000;

fn history(run: &str, steps: &[(i64, AgentRunPhase, AgentRunPhase)]) -> RunStateHistory {
    RunStateHistory {
        run_id: run.to_owned(),
        transitions: steps
            .iter()
            .enumerate()
            .map(|(index, &(secs, from, to))| StateTransition {
                id: i64::try_from(index).unwrap() + 1,
                wall_clock_ns: secs * SECOND,
                from,
                to,
                gap_before: false,
            })
            .collect(),
        gap_after: false,
    }
}

fn closed(history: &RunStateHistory) -> Vec<(i64, i64)> {
    fold(history)
        .closed
        .into_iter()
        .map(|(start, end)| (start / SECOND, end / SECOND))
        .collect()
}

fn wall_ms(runs: &[RunSpans]) -> u64 {
    wall_of(runs, None).wall_ms
}

fn observation(now_secs: i64, event_clock_secs: i64, running: &[&str]) -> Observation {
    Observation {
        now_ns: now_secs * SECOND,
        event_clock_ns: event_clock_secs * SECOND,
        running: running
            .iter()
            .map(|run| (*run).to_owned())
            .collect::<BTreeSet<_>>(),
    }
}

#[test]
fn a_run_without_a_start_or_only_pending_has_no_time() {
    assert_eq!(wall_ms(&[fold(&history("a", &[]))]), 0);
    assert_eq!(wall_ms(&[fold(&history("a", &[(5, Pending, Pending)]))]), 0);
}

#[test]
fn running_until_each_way_out_counts_and_waiting_is_excluded_whatever_it_waits_for() {
    for out in [Waiting, Stopped, Done, Error] {
        let run = history("a", &[(1, Pending, Running), (4, Running, out)]);
        assert_eq!(closed(&run), [(1, 4)], "{out:?}");
    }
    // Running, waiting, running again: only the two running stretches count.
    let run = history(
        "a",
        &[
            (0, Pending, Running),
            (3, Running, Waiting),
            (10, Waiting, Running),
            (12, Running, Done),
        ],
    );
    assert_eq!(wall_ms(&[fold(&run)]), 5_000);
}

#[test]
fn a_repeated_running_keeps_the_first_start() {
    let run = history(
        "a",
        &[
            (0, Pending, Running),
            (5, Waiting, Running),
            (8, Running, Done),
        ],
    );
    assert_eq!(closed(&run), [(0, 8)]);
}

#[test]
fn a_clock_that_ran_backwards_never_makes_negative_or_empty_time() {
    let run = history(
        "a",
        &[
            (10, Pending, Running),
            (4, Running, Done),
            (4, Pending, Running),
            (4, Running, Done),
        ],
    );
    assert_eq!(closed(&run), []);
    assert_eq!(wall_ms(&[fold(&run)]), 0);
}

#[test]
fn a_re_registration_discards_the_interval_it_finds_open_but_keeps_finished_ones() {
    let run = history(
        "a",
        &[
            (0, Pending, Running),
            (2, Running, Done),
            (5, Done, Running),
            // The core stopped here; the next one registers the run again.
            (50, Pending, Pending),
            (60, Pending, Running),
        ],
    );
    let spans = fold(&run);
    assert_eq!(closed(&run), [(0, 2)]);
    assert_eq!(spans.open_since_ns, Some(60 * SECOND));
}

#[test]
fn an_end_that_does_not_leave_running_adds_nothing_to_an_interval_an_earlier_core_left_open() {
    // A previous core's Running that nothing closed, then a rejection of the replay that was
    // recorded without a registration; and, separately, a stop of a run that was waiting.
    let rejected = history("a", &[(0, Pending, Running), (500, Pending, Error)]);
    assert_eq!(closed(&rejected), []);
    assert_eq!(fold(&rejected).open_since_ns, None);
    let stopped = history("b", &[(0, Pending, Running), (500, Waiting, Stopped)]);
    assert_eq!(closed(&stopped), []);
    assert_eq!(fold(&stopped).open_since_ns, None);
    assert_eq!(wall_ms(&[fold(&rejected), fold(&stopped)]), 0);
}

#[test]
fn an_end_without_a_start_adds_nothing() {
    let run = history("a", &[(7, Running, Done)]);
    assert_eq!(wall_ms(&[fold(&run)]), 0);
}

#[test]
fn an_unidentifiable_row_discards_the_interval_that_spans_it() {
    // Given: the second transition follows an unconverted row, and the other run's last
    // transition is followed by one.
    let mut spanning = history(
        "a",
        &[
            (0, Pending, Running),
            (10, Running, Waiting),
            (20, Waiting, Running),
            (30, Running, Done),
        ],
    );
    spanning.transitions[1].gap_before = true;
    let mut dangling = history("b", &[(0, Pending, Running)]);
    dangling.gap_after = true;

    // Then: the interval across the gap is dropped, the one after it counts, and an open one
    // followed by an unknown row is not open.
    assert_eq!(closed(&spanning), [(20, 30)]);
    assert_eq!(fold(&dangling).open_since_ns, None);
}

#[test]
fn threads_count_overlap_once_and_runs_count_alone() {
    // Given: a parent running [0, 10) and a child [4, 14).
    let parent = fold(&history("p", &[(0, Pending, Running), (10, Running, Done)]));
    let child = fold(&history("c", &[(4, Pending, Running), (14, Running, Done)]));

    // Then: the cards show 10 s each and the thread 14 s.
    assert_eq!(wall_ms(std::slice::from_ref(&parent)), 10_000);
    assert_eq!(wall_ms(std::slice::from_ref(&child)), 10_000);
    assert_eq!(wall_ms(&[parent, child]), 14_000);
}

#[test]
fn separate_stretches_of_runs_add_up_and_a_child_alone_still_counts() {
    let a = fold(&history("a", &[(0, Pending, Running), (2, Running, Done)]));
    let b = fold(&history("b", &[(5, Pending, Running), (9, Running, Done)]));
    let c = fold(&history("c", &[(6, Pending, Running), (7, Running, Done)]));
    assert_eq!(wall_ms(&[a, b, c]), 6_000);
}

#[test]
fn time_is_cut_to_milliseconds_once_at_the_end() {
    let stretch = |start: i64, end: i64| RunSpans {
        run_id: "a".into(),
        closed: vec![(start, end)],
        open_since_ns: None,
    };
    // Two stretches of 0.6 ms count 1 ms together, not 0.
    let runs = [stretch(0, 600_000), stretch(1_000_000, 1_600_000)];
    assert_eq!(wall_ms(&runs), 1);
}

#[test]
fn an_open_interval_runs_to_now_only_when_the_same_run_runs_in_this_process() {
    let open = fold(&history("a", &[(100, Pending, Running)]));
    assert!(needs_observation(std::slice::from_ref(&open)));
    let runs = [open];
    // Without a look at the runtime, only finished time counts.
    assert_eq!(wall_of(&runs, None), Wall::default());
    // The runtime holds the run Running and the start is within this process's clock.
    assert_eq!(
        wall_of(&runs, Some(&observation(130, 60, &["a"]))),
        Wall {
            wall_ms: 30_000,
            running: true
        }
    );
    // The runtime does not hold it running (absent, pending, waiting, finished).
    assert_eq!(
        wall_of(&runs, Some(&observation(130, 60, &["b"]))),
        Wall::default()
    );
    // The start predates this process's event clock: an earlier core's Running.
    assert_eq!(
        wall_of(&runs, Some(&observation(130, 20, &["a"]))),
        Wall::default()
    );
    // A start in the future of the wall clock is not trusted either.
    assert_eq!(
        wall_of(&runs, Some(&observation(90, 60, &["a"]))),
        Wall::default()
    );
}

#[test]
fn a_live_open_interval_of_a_child_joins_the_union_of_the_thread() {
    let parent = fold(&history("p", &[(0, Pending, Running), (10, Running, Done)]));
    let child = fold(&history("c", &[(4, Pending, Running)]));
    let now = observation(20, 60, &["c"]);
    assert_eq!(
        wall_of(&[parent, child], Some(&now)),
        Wall {
            wall_ms: 20_000,
            running: true
        }
    );
}
