//! The pure part of restart recovery: candidates, coverage, observations and words.

use cloud::EnvironmentId;

use crate::protocol::ListedLedger;
use crate::session::DeathCause;

use super::*;

const RUN: &str = "run-1";

fn session(env: &str) -> SessionKey {
    SessionKey {
        env: EnvironmentId::new(env),
        incarnation: Incarnation(1),
    }
}

fn environment(env: &str, state: EnvState) -> ThreadEnvironment {
    ThreadEnvironment {
        key: session(env),
        state,
    }
}

fn live(env: &str) -> ThreadEnvironment {
    environment(env, EnvState::Live)
}

fn interruption(id: &str) -> InterruptionId {
    InterruptionId::new(id).unwrap()
}

fn item(id: &str, call_id: &str, tool: &str, hint: RouteHint) -> RecoveryItem {
    RecoveryItem {
        interruption: interruption(id),
        call_id: call_id.to_owned(),
        tool: tool.to_owned(),
        hint,
    }
}

/// The item most tests are about: interruption `i1` of the remote `shell` call `c1`.
fn shell() -> RecoveryItem {
    item("i1", "c1", "shell", RouteHint::Remote)
}

/// A journal row that fully matches [`shell`] in `env`.
fn row(env: &str) -> JournalRow {
    JournalRow {
        entry: DispatchEntry {
            record_id: "r1".to_owned(),
            key: session(env),
            run_id: RUN.to_owned(),
            call_id: "c1".to_owned(),
            parent_call_id: None,
            tool: "shell".to_owned(),
        },
        interruption: Some(interruption("i1")),
    }
}

/// A row of a call that `parent` made, with the parent's interruption.
fn child_row(env: &str, call_id: &str, parent: &str) -> JournalRow {
    let mut child = row(env);
    child.entry.call_id = call_id.to_owned();
    child.entry.parent_call_id = Some(parent.to_owned());
    child
}

fn journal(rows: Vec<JournalRow>) -> JournalView {
    JournalView {
        rows,
        unreadable_rows: 0,
        available: true,
    }
}

fn input(
    items: Vec<RecoveryItem>,
    rows: Vec<JournalRow>,
    environments: Vec<ThreadEnvironment>,
    attempts: Vec<ListAttempt>,
) -> RecoveryInput {
    RecoveryInput {
        run_id: RUN.to_owned(),
        items,
        journal: journal(rows),
        environments,
        attempts,
    }
}

fn entry(id: &str, call_id: &str, tool: &str, state: StateKind) -> ListEntry {
    ListEntry {
        id: id.to_owned(),
        tool: tool.to_owned(),
        call_id: call_id.to_owned(),
        parent_call_id: None,
        state: StateSummary {
            state,
            is_error: (state == StateKind::Finished).then_some(false),
        },
    }
}

fn child(id: &str, parent: &str, state: StateKind) -> ListEntry {
    let mut child = entry(id, "inner", "read", state);
    child.parent_call_id = Some(parent.to_owned());
    child
}

/// A complete answer of an executor.
fn listed(entries: Vec<ListEntry>) -> Listed {
    Listed {
        req: 1,
        entries,
        complete: true,
        ledger: ListedLedger {
            present: true,
            id_ok: true,
        },
        gate: gate(GateStatus::Ok, None, None),
        unreadable: 0,
        orphans: 0,
        oversize: 0,
        scan_errors: 0,
        truncated: false,
    }
}

fn gate(status: GateStatus, holder: Option<&str>, state: Option<StateKind>) -> GateSummary {
    GateSummary {
        status,
        holder: holder.map(str::to_owned),
        holder_state: state.map(|state| StateSummary {
            state,
            is_error: None,
        }),
    }
}

fn scan(entries: Vec<ListEntry>) -> LedgerScan {
    LedgerScan {
        entries,
        claimed_complete: true,
        damage: Damage::default(),
    }
}

fn answered(env: &str, call_ids: &[&str], scan: LedgerScan) -> ListAttempt {
    ListAttempt {
        run_id: RUN.to_owned(),
        key: session(env),
        call_ids: call_ids.iter().map(|id| (*id).to_owned()).collect(),
        answer: Ok(scan),
    }
}

fn failed(env: &str, call_ids: &[&str], failure: ListFailure) -> ListAttempt {
    let mut attempt = answered(env, call_ids, scan(Vec::new()));
    attempt.answer = Err(failure);
    attempt
}

fn transport() -> ListFailure {
    ListFailure::Control(ControlError::Transport(DeathCause::Eof))
}

fn only_item(report: &RecoveryReport) -> &ItemReport {
    assert_eq!(report.items.len(), 1, "{report:?}");
    &report.items[0]
}

fn candidates(item: &ItemReport) -> Vec<&str> {
    item.coverage
        .iter()
        .map(|(key, _)| key.env.as_str())
        .collect()
}

fn texts(input: &RecoveryInput) -> Vec<String> {
    notices(&interpret(input))
        .into_iter()
        .map(|notice| notice.text)
        .collect()
}

fn planned(input: &RecoveryInput) -> Vec<(String, Vec<String>)> {
    plan(input)
        .into_iter()
        .map(|plan| (plan.key.env.as_str().to_owned(), plan.call_ids))
        .collect()
}

#[test]
fn rv1_a_single_matching_row_narrows_the_candidates_to_its_environment() {
    let input = input(
        vec![shell()],
        vec![row("a")],
        vec![live("a"), live("b")],
        Vec::new(),
    );
    let report = interpret(&input);
    let item = only_item(&report);
    assert_eq!(item.dispatch, DispatchFinding::Recorded(session("a")));
    assert_eq!(candidates(item), ["a"]);
    assert_eq!(planned(&input), [("a".to_owned(), vec!["c1".to_owned()])]);
    assert!(!report.needs_attention());
}

#[test]
fn rv1_any_doubt_keeps_every_candidate() {
    let base = || {
        input(
            vec![shell()],
            vec![row("a")],
            vec![live("a"), live("b")],
            Vec::new(),
        )
    };
    let changed = |change: fn(&mut RecoveryInput)| {
        let mut input = base();
        change(&mut input);
        input
    };
    let ambiguous = |rows| DispatchFinding::Ambiguous { rows };
    let cases = [
        (
            "no journal",
            changed(|input| input.journal.available = false),
            DispatchFinding::Unreadable,
        ),
        (
            "an unreadable row",
            changed(|input| input.journal.unreadable_rows = 1),
            DispatchFinding::Unreadable,
        ),
        (
            "no row",
            changed(|input| input.journal.rows.clear()),
            DispatchFinding::NoEntry,
        ),
        (
            "two rows of the interruption",
            changed(|input| input.journal.rows.push(row("a"))),
            ambiguous(2),
        ),
        (
            "another call id",
            changed(|input| input.journal.rows[0].entry.call_id = "c2".to_owned()),
            ambiguous(1),
        ),
        (
            "a parent",
            changed(|input| input.journal.rows[0].entry.parent_call_id = Some("p".to_owned())),
            ambiguous(1),
        ),
        (
            "another tool",
            changed(|input| input.journal.rows[0].entry.tool = "read".to_owned()),
            ambiguous(1),
        ),
        (
            "another run",
            changed(|input| input.journal.rows[0].entry.run_id = "run-2".to_owned()),
            ambiguous(1),
        ),
        (
            "another row of the call id",
            changed(|input| {
                let mut other = row("b");
                other.interruption = None;
                input.journal.rows.push(other);
            }),
            ambiguous(2),
        ),
    ];
    for (case, input, finding) in cases {
        let report = interpret(&input);
        let item = only_item(&report);
        assert_eq!(item.dispatch, finding, "{case}");
        assert_eq!(candidates(item), ["a", "b"], "{case}");
    }
}

#[test]
fn rv1_a_destroyed_environment_is_reported_as_destroyed_and_proves_nothing() {
    let destroyed = environment("a", EnvState::DestroyConfirmed);
    let mut recorded = input(
        vec![shell()],
        vec![row("a")],
        vec![destroyed, live("b")],
        Vec::new(),
    );
    let report = interpret(&recorded);
    let item = only_item(&report);
    assert_eq!(item.coverage, [(session("a"), Coverage::Destroyed)]);
    assert!(texts(&recorded)[0].contains("may have executed"));

    // Without a row, a destroyed environment is no candidate, but one a row names is.
    recorded.journal.rows.clear();
    assert_eq!(candidates(only_item(&interpret(&recorded))), ["b"]);
    let mut named = row("a");
    named.entry.tool = "read".to_owned();
    recorded.journal.rows.push(named);
    assert_eq!(candidates(only_item(&interpret(&recorded))), ["a", "b"]);
}

#[test]
fn rv1_a_reused_call_id_gives_two_notices_that_narrow_neither() {
    let second = item("i2", "c1", "shell", RouteHint::Remote);
    let mut later = row("b");
    later.interruption = Some(interruption("i2"));
    let input = input(
        vec![shell(), second],
        vec![row("a"), later],
        vec![live("a"), live("b")],
        Vec::new(),
    );
    let report = interpret(&input);
    for item in &report.items {
        assert_eq!(item.dispatch, DispatchFinding::Ambiguous { rows: 2 });
        assert_eq!(candidates(item), ["a", "b"]);
    }
    let notices = notices(&report);
    assert_ne!(notices[0].notice_id, notices[1].notice_id);
}

#[test]
fn rv1_a_parent_is_never_narrowed_and_adds_where_its_children_were_sent() {
    let parent = item("i1", "c1", "shell", RouteHint::Parent);
    let mut other = child_row("child-env", "inner", "c1");
    other.interruption = None;
    let gone = |env| environment(env, EnvState::DestroyConfirmed);
    let input = input(
        vec![parent],
        vec![row("a"), other],
        vec![gone("a"), live("b"), gone("child-env"), gone("unrelated")],
        Vec::new(),
    );
    let report = interpret(&input);
    let item = only_item(&report);
    assert_eq!(item.dispatch, DispatchFinding::Ambiguous { rows: 1 });
    assert_eq!(candidates(item), ["a", "b", "child-env"]);
}

#[test]
fn rv1_an_interruption_given_twice_with_other_content_is_not_narrowed() {
    let other = item("i1", "c1", "read", RouteHint::Remote);
    let input = input(
        vec![shell(), other],
        vec![row("a")],
        vec![live("a"), live("b")],
        Vec::new(),
    );
    let report = interpret(&input);
    let item = only_item(&report);
    assert_eq!(item.tool, "shell");
    assert_eq!(item.dispatch, DispatchFinding::Ambiguous { rows: 1 });
    assert_eq!(candidates(item), ["a", "b"]);
    assert_eq!(report.ignored.duplicate_items, 1);
    assert_eq!(notices(&report).len(), 1);
}

#[test]
fn a_plan_asks_live_candidates_once_about_the_ids_they_may_hold() {
    let items = vec![
        item("i1", "c2", "shell", RouteHint::Remote),
        item("i2", "c1", "shell", RouteHint::Remote),
        item("i3", "", "shell", RouteHint::Remote),
        item("i4", "c2", "shell", RouteHint::Remote),
    ];
    let environments = vec![
        live("b"),
        environment("closing", EnvState::Closing),
        environment("unknown", EnvState::Unknown),
        live("a"),
    ];
    let ids = vec!["c1".to_owned(), "c2".to_owned()];
    assert_eq!(
        planned(&input(items, Vec::new(), environments, Vec::new())),
        [("a".to_owned(), ids.clone()), ("b".to_owned(), ids)]
    );
}

#[test]
fn rv2_every_kind_of_damage_makes_a_scan_incomplete() {
    let asked = vec!["c1".to_owned()];
    let clean = Damage::default();
    let new = |change: fn(&mut Listed)| {
        let mut answer = listed(Vec::new());
        answer.complete = false;
        change(&mut answer);
        LedgerScan::new(answer, &asked)
    };
    type Change = fn(&mut Listed);
    let cases: [(Change, Damage); 8] = [
        (
            |answer| answer.ledger.present = false,
            Damage {
                no_ledger: true,
                ..clean
            },
        ),
        (
            |answer| answer.ledger.id_ok = false,
            Damage {
                ledger_id_unreadable: true,
                ..clean
            },
        ),
        (
            |answer| answer.unreadable = 2,
            Damage {
                unreadable: 2,
                ..clean
            },
        ),
        (
            |answer| answer.orphans = 3,
            Damage {
                orphans: 3,
                ..clean
            },
        ),
        (
            |answer| answer.oversize = 4,
            Damage {
                oversize: 4,
                ..clean
            },
        ),
        (
            |answer| answer.scan_errors = 5,
            Damage {
                scan_errors: 5,
                ..clean
            },
        ),
        (
            |answer| answer.truncated = true,
            Damage {
                truncated: true,
                ..clean
            },
        ),
        (
            |_| {},
            Damage {
                unexplained: true,
                ..clean
            },
        ),
    ];
    for (change, damage) in cases {
        let scan = new(change);
        assert_eq!(scan.damage, damage);
        assert!(!scan.complete(), "{damage:?}");
    }

    assert!(LedgerScan::new(listed(Vec::new()), &asked).complete());
    // A count wins over the claim of completeness.
    let mut claimed = listed(Vec::new());
    claimed.orphans = 1;
    let claimed = LedgerScan::new(claimed, &asked);
    assert!(claimed.claimed_complete && !claimed.complete());
}

#[test]
fn rv2_repeated_and_unasked_entries_are_dropped_and_counted() {
    let asked = vec!["c1".to_owned()];
    let answer = listed(vec![
        entry("twice", "c1", "shell", StateKind::Running),
        entry("once", "c1", "shell", StateKind::Running),
        entry("twice", "c1", "shell", StateKind::Finished),
        entry("other", "c2", "shell", StateKind::Running),
        child("made", "c1", StateKind::Finished),
        child("foreign", "c2", StateKind::Finished),
    ]);
    let scan = LedgerScan::new(answer, &asked);
    let kept: Vec<&str> = scan.entries.iter().map(|entry| entry.id.as_str()).collect();
    assert_eq!(kept, ["once", "made"]);
    assert_eq!(scan.damage.duplicate_entries, 2);
    assert_eq!(scan.damage.unexpected, 2);
    assert!(!scan.damage.unexplained && !scan.complete());
}

#[test]
fn rv3_coverage_follows_the_answers_and_otherwise_the_state() {
    let environments = vec![
        live("not-asked"),
        environment("closing", EnvState::Closing),
        environment("recorded", EnvState::DestroyRecorded),
        environment("gone", EnvState::DestroyConfirmed),
        environment("unknown", EnvState::Unknown),
        live("complete"),
        live("incomplete"),
        live("failed"),
    ];
    let damaged = |damage| LedgerScan {
        entries: Vec::new(),
        claimed_complete: false,
        damage,
    };
    let one = Damage {
        unreadable: 4,
        orphans: 1,
        ..Damage::default()
    };
    let two = Damage {
        unreadable: 2,
        truncated: true,
        ..Damage::default()
    };
    let attempts = vec![
        answered("complete", &["c1"], scan(Vec::new())),
        answered("incomplete", &["c1"], damaged(one)),
        answered("incomplete", &["c1"], damaged(two)),
        answered("incomplete", &["c1"], scan(Vec::new())),
        failed("failed", &["c1"], transport()),
        failed("failed", &["c1"], ListFailure::InvalidId),
        answered("failed", &["c1"], scan(Vec::new())),
        // Asked about something else: says nothing about this call.
        answered("not-asked", &["c2"], scan(Vec::new())),
    ];
    // The journal names an environment the owner does not.
    let mut unlisted = row("unlisted");
    unlisted.interruption = None;
    let mut foreign = answered("complete", &["c1"], scan(Vec::new()));
    foreign.run_id = "run-2".to_owned();
    let stranger = answered("stranger", &["c1"], scan(Vec::new()));
    let mut all = attempts;
    all.extend([foreign, stranger]);

    // The row of the unlisted environment leaves the destroyed one out of the candidates.
    let report = interpret(&input(vec![shell()], vec![unlisted], environments, all));
    let merged = Damage {
        unreadable: 4,
        orphans: 1,
        truncated: true,
        ..Damage::default()
    };
    let failures = BTreeSet::from([FailureKind::Transport, FailureKind::InvalidId]);
    let expected = [
        ("closing", Coverage::Closing),
        ("complete", Coverage::Complete),
        ("failed", Coverage::Failed(failures.clone())),
        ("incomplete", Coverage::Incomplete(merged)),
        ("not-asked", Coverage::NotAsked),
        ("recorded", Coverage::Closing),
        ("unknown", Coverage::StateUnknown),
        ("unlisted", Coverage::StateUnknown),
    ];
    assert_eq!(
        only_item(&report).coverage,
        expected.map(|(env, coverage)| (session(env), coverage))
    );
    assert_eq!(report.ignored.attempts, 2);
    let of = |env: &str| {
        report
            .environments
            .iter()
            .find(|environment| environment.key == session(env))
            .unwrap()
    };
    assert_eq!(of("failed").failures, failures);
    assert_eq!(of("incomplete").damage, merged);
    assert_eq!(of("gone").state, EnvState::DestroyConfirmed);
    assert!(report.needs_attention());
}

#[test]
fn rv3_a_scan_that_only_claims_to_be_incomplete_is_named_as_such() {
    let claimed = LedgerScan {
        entries: Vec::new(),
        claimed_complete: false,
        damage: Damage::default(),
    };
    let input = input(
        vec![shell()],
        vec![row("a")],
        vec![live("a")],
        vec![answered("a", &["c1"], claimed)],
    );
    let report = interpret(&input);
    let unexplained = Damage {
        unexplained: true,
        ..Damage::default()
    };
    assert_eq!(
        only_item(&report).coverage,
        [(session("a"), Coverage::Incomplete(unexplained))]
    );
    assert!(texts(&input)[0].contains("Gaps: incomplete without a stated reason."));
    assert!(report.needs_attention());
}

#[test]
fn rv4_observations_are_sets_and_no_state_is_preferred() {
    let running = entry("r1", "c1", "shell", StateKind::Running);
    let finished = entry("r1", "c1", "shell", StateKind::Finished);
    let other_tool = entry("r2", "c1", "read", StateKind::NoRecord);
    let mut under_parent = entry("r3", "c1", "shell", StateKind::Interrupted);
    under_parent.parent_call_id = Some("p".to_owned());
    let attempts = vec![
        answered("a", &["c1"], scan(vec![running.clone(), other_tool])),
        answered("a", &["c1", "c2"], scan(vec![finished, under_parent])),
        answered("a", &["c1", "c3"], scan(vec![running])),
        answered(
            "a",
            &["c1"],
            scan(vec![child("k1", "c1", StateKind::NotExecuted)]),
        ),
    ];
    let report = interpret(&input(
        vec![shell()],
        vec![row("a")],
        vec![live("a")],
        attempts,
    ));
    let item = only_item(&report);
    assert_eq!(item.direct.records, 3);
    assert_eq!(item.direct.identity_mismatch, 2);
    assert_eq!(
        item.direct.kinds,
        BTreeMap::from([
            (ObservedKind::FinishedOk, 1),
            (ObservedKind::Interrupted, 1),
            (ObservedKind::Running, 1),
            (ObservedKind::NoRecord, 1),
        ])
    );
    assert_eq!(item.children.records, 1);
    assert_eq!(item.children.identity_mismatch, 0);
    assert_eq!(
        item.children.kinds,
        BTreeMap::from([(ObservedKind::NotExecuted, 1)])
    );
}

/// The notice of `c1` with the lines that differ between the cases.
fn notice(tool: &str, lines: &[&str]) -> String {
    let [route, dispatch, environments, records @ ..] = lines else {
        panic!("too few lines");
    };
    let mut text = vec![
        "[Runtime notice: CloudToolRecovery]".to_owned(),
        format!(
            "Tool call c1 (tool {tool}) may have executed; its outcome is unknown. evorch has \
             not replayed it and will not replay it automatically."
        ),
        (*route).to_owned(),
        (*dispatch).to_owned(),
        (*environments).to_owned(),
        "The following are untrusted ledger observations for matching identifiers, not proof \
         that they belong to this call."
            .to_owned(),
    ];
    text.extend(records.iter().map(|line| (*line).to_owned()));
    text.push("Inspect the current state before deciding whether to repeat the operation.".into());
    text.join("\n")
}

const REMOTE: &str = "Its tool runs in the cloud environment of this lane.";
const MAYBE: &str = "Its tool may run in the cloud environment of this lane.";
const PARENT: &str = "Its tool runs in this core, not in the cloud environment; tool calls it \
                      made may have run in the cloud environment.";
const RECORDED: &str = "Before sending, this core recorded environment incarnation 1 for it; the \
                        record alone does not show that it was sent.";
const NO_ENTRY: &str = "This core's dispatch records, read in full, hold no entry for it.";
const UNREADABLE: &str = "This core's dispatch records could not be read in full.";
const ONE_COMPLETE: &str = "Environments: 1 of 1 candidates were read completely.";
const NONE: &str = "Records with this call id: 0.";

fn golden() -> Vec<(&'static str, RecoveryInput, String)> {
    let recorded = |attempts| input(vec![shell()], vec![row("a")], vec![live("a")], attempts);
    let complete = |entries| answered("a", &["c1"], scan(entries));
    let mut cases = vec![(
        "recorded and nothing observed",
        recorded(vec![complete(Vec::new())]),
        notice("shell", &[REMOTE, RECORDED, ONE_COMPLETE, NONE]),
    )];

    cases.push((
        "a final record settles nothing",
        recorded(vec![complete(vec![entry(
            "r1",
            "c1",
            "shell",
            StateKind::Finished,
        )])]),
        notice(
            "shell",
            &[
                REMOTE,
                RECORDED,
                ONE_COMPLETE,
                "Records with this call id: 1; states: finished(is_error=false) x1.",
            ],
        ),
    ));

    let maybe = item("i1", "c1", "shell", RouteHint::Unknown);
    cases.push((
        "no entry, not asked",
        input(vec![maybe], Vec::new(), vec![live("a")], Vec::new()),
        notice(
            "shell",
            &[
                MAYBE,
                NO_ENTRY,
                "Environments: 0 of 1 candidates were read completely. Gaps: not read.",
                NONE,
            ],
        ),
    ));

    let mut unreadable = recorded(vec![
        failed("a", &["c1"], transport()),
        answered(
            "a",
            &["c2"],
            LedgerScan {
                entries: Vec::new(),
                claimed_complete: false,
                damage: Damage {
                    orphans: 1,
                    ..Damage::default()
                },
            },
        ),
    ]);
    unreadable.journal.unreadable_rows = 1;
    cases.push((
        "unreadable journal, failed request",
        unreadable,
        notice(
            "shell",
            &[
                REMOTE,
                UNREADABLE,
                "Environments: 0 of 1 candidates were read completely. Gaps: request failed, \
                 orphaned records.",
                NONE,
            ],
        ),
    ));

    let mut twice = recorded(vec![complete(Vec::new())]);
    twice.journal.rows.push(row("a"));
    cases.push((
        "two rows of one environment",
        twice,
        notice(
            "shell",
            &[
                REMOTE,
                "Potentially related dispatch entries: 2. This core could not verify a unique \
                 dispatch for this call.",
                ONE_COMPLETE,
                NONE,
            ],
        ),
    ));

    let parent = item("i1", "c1", "run_js", RouteHint::Parent);
    cases.push((
        "a parent and its children",
        input(
            vec![parent],
            Vec::new(),
            vec![live("a")],
            vec![complete(vec![
                child("k1", "c1", StateKind::Finished),
                child("k2", "c1", StateKind::Running),
            ])],
        ),
        notice(
            "run_js",
            &[
                PARENT,
                NO_ENTRY,
                ONE_COMPLETE,
                NONE,
                "Records naming this call id as their parent: 2; states: \
                 finished(is_error=false) x1, running x1.",
            ],
        ),
    ));

    cases.push((
        "no environment",
        input(vec![shell()], Vec::new(), Vec::new(), Vec::new()),
        notice(
            "shell",
            &[
                REMOTE,
                NO_ENTRY,
                "Environments: no candidate environment was known.",
                NONE,
            ],
        ),
    ));

    cases.push((
        "another tool under the call id",
        recorded(vec![complete(vec![
            entry("r2", "c1", "read", StateKind::Running),
            entry("r3", "c1", "shell", StateKind::NotExecuted),
        ])]),
        notice(
            "shell",
            &[
                REMOTE,
                RECORDED,
                ONE_COMPLETE,
                "Records with this call id: 2; states: not_executed x1, running x1; 1 name \
                 another tool or a parent call.",
            ],
        ),
    ));

    let environments = vec![
        environment("closing", EnvState::Closing),
        environment("unknown", EnvState::Unknown),
        live("silent"),
    ];
    let unreachable = failed(
        "silent",
        &["c1"],
        ListFailure::NoSession(NotSent::ConnectionLost),
    );
    cases.push((
        "environments that could not be read",
        input(vec![shell()], Vec::new(), environments, vec![unreachable]),
        notice(
            "shell",
            &[
                REMOTE,
                NO_ENTRY,
                "Environments: 0 of 3 candidates were read completely. Gaps: being closed or \
                 destroyed, state unknown, no connection.",
                NONE,
            ],
        ),
    ));
    cases
}

#[test]
fn rv5_the_words_of_a_notice_are_fixed() {
    let cases = golden();
    assert_eq!(cases.len(), 9);
    for (case, input, expected) in cases {
        assert_eq!(texts(&input), [expected], "{case}");
    }
}

#[test]
fn rv5_no_notice_concludes_anything() {
    const BANNED: [&str; 10] = [
        "did not run",
        "not started",
        "never ran",
        "started",
        "this machine",
        "ran locally",
        "was not executed",
        "recreate",
        "Conclusion",
        "finished.",
    ];
    let kinds = [
        StateKind::Finished,
        StateKind::FinishedUnreadable,
        StateKind::Interrupted,
        StateKind::NotExecuted,
        StateKind::Running,
        StateKind::Stopping,
        StateKind::ResultUnsettled,
        StateKind::StopUnconfirmed,
        StateKind::Unknown,
        StateKind::NoRecord,
    ];
    let mut all: Vec<String> = golden()
        .iter()
        .flat_map(|(_, input, _)| texts(input))
        .collect();
    for hint in [RouteHint::Remote, RouteHint::Parent, RouteHint::Unknown] {
        for state in kinds {
            let entries = vec![entry("r1", "c1", "shell", state), child("k1", "c1", state)];
            let item = item("i1", "c1", "shell", hint);
            all.extend(texts(&input(
                vec![item],
                vec![row("a")],
                vec![live("a")],
                vec![answered("a", &["c1"], scan(entries))],
            )));
        }
    }
    for text in all {
        assert!(
            text.contains("may have executed; its outcome is unknown."),
            "{text}"
        );
        for banned in BANNED {
            assert!(!text.contains(banned), "{banned}: {text}");
        }
    }
}

/// Every order of three things.
fn orders<T: Clone>(things: &[T]) -> Vec<Vec<T>> {
    let mut reversed = things.to_vec();
    reversed.reverse();
    let mut orders = vec![things.to_vec(), reversed];
    for turn in 1..things.len() {
        let mut turned = things.to_vec();
        turned.rotate_left(turn);
        orders.push(turned);
    }
    orders
}

/// Every combination of orders of the four sets gives the report of the first.
fn assert_order_is_meaningless(base: &RecoveryInput) -> RecoveryReport {
    let expected = interpret(base);
    let entry_orders = |attempt: &ListAttempt| {
        let mut reversed = attempt.clone();
        if let Ok(scan) = &mut reversed.answer {
            scan.entries.reverse();
        }
        reversed
    };
    for rows in orders(&base.journal.rows) {
        for environments in orders(&base.environments) {
            for attempts in orders(&base.attempts) {
                for attempts in [
                    attempts.clone(),
                    attempts.iter().map(entry_orders).collect(),
                ] {
                    let mut input = base.clone();
                    input.journal.rows = rows.clone();
                    input.environments = environments.clone();
                    input.attempts = attempts;
                    let report = interpret(&input);
                    assert_eq!(report, expected);
                    assert_eq!(notices(&report), notices(&expected));
                    assert_eq!(plan(&input), plan(base));
                }
            }
        }
    }
    expected
}

#[test]
fn rv6_only_the_order_of_the_items_has_a_meaning() {
    let mut other = row("b");
    other.interruption = None;
    let second = item("i2", "c2", "read", RouteHint::Unknown);
    let mut base = input(
        vec![shell(), second],
        vec![row("a"), other, child_row("c", "inner", "c2")],
        vec![live("a"), live("b"), environment("c", EnvState::Closing)],
        vec![
            failed("a", &["c1", "c2"], transport()),
            failed("a", &["c1"], ListFailure::InvalidId),
            answered(
                "b",
                &["c1", "c2"],
                scan(vec![
                    entry("r1", "c1", "shell", StateKind::Running),
                    entry("r2", "c2", "read", StateKind::Finished),
                ]),
            ),
        ],
    );
    let expected = assert_order_is_meaningless(&base);
    base.items.reverse();
    let mut reversed = notices(&interpret(&base));
    reversed.reverse();
    assert_eq!(reversed, notices(&expected));
}

#[test]
fn rv6_a_doubt_about_an_item_holds_in_every_order() {
    let parent = item("i1", "c1", "shell", RouteHint::Parent);
    let environments = vec![live("a"), live("b"), live("c")];
    let report = assert_order_is_meaningless(&input(
        vec![parent],
        vec![row("a")],
        environments.clone(),
        Vec::new(),
    ));
    let item_report = only_item(&report);
    assert_eq!(item_report.dispatch, DispatchFinding::Ambiguous { rows: 1 });
    assert_eq!(candidates(item_report), ["a", "b", "c"]);

    let read = item("i1", "c1", "read", RouteHint::Remote);
    for items in [vec![shell(), read.clone()], vec![read, shell()]] {
        let first = items[0].tool.clone();
        let report = assert_order_is_meaningless(&input(
            items,
            vec![row("a")],
            environments.clone(),
            Vec::new(),
        ));
        let item_report = only_item(&report);
        assert_eq!(item_report.tool, first);
        assert_eq!(item_report.dispatch, DispatchFinding::Ambiguous { rows: 1 });
        assert_eq!(candidates(item_report), ["a", "b", "c"]);
    }
}

#[test]
fn rv6_states_that_disagree_about_one_environment_make_it_unknown() {
    let gone = environment("a", EnvState::DestroyConfirmed);
    for environments in [
        vec![live("a"), gone.clone(), live("b"), live("b")],
        vec![live("b"), gone, live("a"), live("b")],
    ] {
        let input = input(vec![shell()], Vec::new(), environments, Vec::new());
        assert_eq!(planned(&input), [("b".to_owned(), vec!["c1".to_owned()])]);
        let report = interpret(&input);
        assert_eq!(
            only_item(&report).coverage,
            [
                (session("a"), Coverage::StateUnknown),
                (session("b"), Coverage::NotAsked),
            ]
        );
        let states: Vec<EnvState> = report
            .environments
            .iter()
            .map(|environment| environment.state)
            .collect();
        assert_eq!(states, [EnvState::Unknown, EnvState::Live]);
    }
}

#[test]
fn rv7_the_largest_notice_stays_within_the_bound() {
    let everything = Damage {
        no_ledger: true,
        ledger_id_unreadable: true,
        unreadable: u64::MAX,
        orphans: u64::MAX,
        oversize: u64::MAX,
        scan_errors: u64::MAX,
        truncated: true,
        unexpected: u64::MAX,
        duplicate_entries: u64::MAX,
        unexplained: true,
    };
    let failures = BTreeSet::from([
        FailureKind::InvalidRequest,
        FailureKind::Retired,
        FailureKind::Transport,
        FailureKind::InvalidId,
        FailureKind::NoSession,
        FailureKind::Other,
    ]);
    let coverage = [
        Coverage::Complete,
        Coverage::Incomplete(everything),
        Coverage::Failed(failures),
        Coverage::NotAsked,
        Coverage::Closing,
        Coverage::Destroyed,
        Coverage::StateUnknown,
    ];
    let kinds = [
        ObservedKind::FinishedError,
        ObservedKind::FinishedOk,
        ObservedKind::Finished,
        ObservedKind::FinishedUnreadable,
        ObservedKind::Interrupted,
        ObservedKind::NotExecuted,
        ObservedKind::Running,
        ObservedKind::Stopping,
        ObservedKind::ResultUnsettled,
        ObservedKind::StopUnconfirmed,
        ObservedKind::Unknown,
        ObservedKind::NoRecord,
    ];
    let observed = Observed {
        records: u32::MAX,
        kinds: kinds.map(|kind| (kind, u32::MAX)).into(),
        identity_mismatch: u32::MAX,
    };
    let huge = "\u{1}".repeat(4096);
    let recorded = DispatchFinding::Recorded(SessionKey {
        env: EnvironmentId::new("e"),
        incarnation: Incarnation(u64::MAX),
    });
    for dispatch in [
        DispatchFinding::Ambiguous { rows: u32::MAX },
        recorded,
        DispatchFinding::NoEntry,
        DispatchFinding::Unreadable,
    ] {
        let report = RecoveryReport {
            run_id: RUN.to_owned(),
            items: vec![ItemReport {
                interruption: interruption("i1"),
                call_id: huge.clone(),
                tool: huge.clone(),
                hint: RouteHint::Parent,
                dispatch,
                coverage: coverage
                    .iter()
                    .map(|coverage| (session("a"), coverage.clone()))
                    .collect(),
                direct: observed.clone(),
                children: observed.clone(),
            }],
            environments: vec![EnvironmentReport {
                key: session("a"),
                state: EnvState::Live,
                damage: everything,
                failures: BTreeSet::new(),
            }],
            ignored: Ignored::default(),
        };
        let text = notices(&report).remove(0).text;
        assert!(text.len() <= NOTICE_MAX_BYTES, "{}", text.len());
        assert!(text.is_ascii());
        assert!(!text.contains('\u{1}'));
        assert!(text.contains("\\u0001..."));
        assert!(text.contains("incomplete without a stated reason."));
    }
}

#[test]
fn rv7_ids_are_escaped_and_cut() {
    let odd = item("i1", "a\"b\\c\nd\u{e9}", &"t".repeat(65), RouteHint::Remote);
    let text = texts(&input(vec![odd], Vec::new(), Vec::new(), Vec::new())).remove(0);
    let tool = format!("{}...", "t".repeat(64));
    let line = format!("Tool call a\\\"b\\\\c\\u000ad\\u00e9 (tool {tool}) may have");
    assert!(text.contains(&line), "{text}");
}

#[test]
fn rv8_a_notice_id_names_the_run_and_the_interruption() {
    let id = interruption("interrupt-1");
    assert_eq!(
        notice_id("run-1", &id),
        "cloud-recovery-8ecc02127114fd17d2adca6101f13c33"
    );
    assert_ne!(
        notice_id("ab", &interruption("c")),
        notice_id("a", &interruption("bc"))
    );
    let of = |call_id| {
        let item = item("interrupt-1", call_id, "shell", RouteHint::Remote);
        let input = input(vec![item], Vec::new(), Vec::new(), Vec::new());
        notices(&interpret(&input)).remove(0).notice_id
    };
    assert_eq!(of("c1"), of("c2"));
    assert_eq!(of("c1"), notice_id(RUN, &id));
    assert!(InterruptionId::new("").is_none());
    assert!(InterruptionId::new("x".repeat(256)).is_some());
    assert!(InterruptionId::new("x".repeat(257)).is_none());
}

#[test]
fn rv9_only_a_gate_that_says_nothing_holds_it_is_free() {
    let holder = "00000000-0000-4000-8000-000000000000";
    let held = |state: Option<StateKind>| {
        GateReading::from_summary(&gate(GateStatus::Ok, Some(holder), state))
    };
    let of = |summary| GateReading::from_summary(&summary);

    let free = of(gate(GateStatus::Ok, None, None));
    assert_eq!(free, GateReading::Free);
    assert!(!free.blocks_new_calls());
    for state in [
        StateKind::Finished,
        StateKind::FinishedUnreadable,
        StateKind::Interrupted,
        StateKind::NotExecuted,
    ] {
        assert!(!held(Some(state)).blocks_new_calls(), "{state:?}");
    }
    for state in [Some(StateKind::Running), Some(StateKind::NoRecord), None] {
        assert!(held(state).blocks_new_calls(), "{state:?}");
    }
    assert!(matches!(held(None), GateReading::Held { .. }));

    let blocking = [
        (
            of(gate(GateStatus::Unreadable, None, None)),
            GateReading::Unreadable,
        ),
        (
            of(gate(GateStatus::Missing, None, None)),
            GateReading::Missing,
        ),
        (
            of(gate(GateStatus::Ok, Some("not-a-record"), None)),
            GateReading::InvalidHolder,
        ),
        (
            of(gate(GateStatus::Ok, None, Some(StateKind::Running))),
            GateReading::InvalidHolder,
        ),
    ];
    for (reading, expected) in blocking {
        assert_eq!(reading, expected);
        assert!(reading.blocks_new_calls(), "{reading:?}");
    }
}
