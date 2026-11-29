use super::*;
use egui_kittest::{Harness, kittest::NodeT, kittest::Queryable};

fn input(limit: u32, used: u32, limit_reached: bool) -> AutoFixInput<'static> {
    AutoFixInput {
        thread: "t1",
        link_revision: 4,
        open: true,
        failing: true,
        checks_pending: false,
        enabled: !limit_reached,
        destination: Some("t1"),
        policy_link_revision: Some(4),
        policy_revision: 9,
        used,
        reserved: 0,
        limit,
        limit_reached,
        global_enabled: true,
        cooldown_until_ns: None,
        stop_reason: None,
        head_notice: None,
        this_stopped: false,
        suppressed: false,
        head_from_agent: true,
        head_sha: Some("abc"),
    }
}

fn chip_texts(controls: &AutoFixControls) -> Vec<&str> {
    controls
        .chips
        .iter()
        .map(|chip| chip.text.as_str())
        .collect()
}

#[test]
fn the_count_is_told_against_the_limit_the_owner_gives() {
    let controls = auto_fix_controls_of(&input(5, 2, false), 0);
    assert!(controls.on_here);
    assert_eq!(chip_texts(&controls), ["3 left"]);
    assert_eq!(
        controls.chips[0].hover.as_deref(),
        Some("2 of 5 automatic sends used")
    );
    assert!(controls.reset.is_none());
    assert!(controls.send.enabled);
}

#[test]
fn the_limit_stop_is_what_the_owner_says_not_a_count_reached() {
    let stopped = auto_fix_controls_of(&input(5, 2, true), 0);
    assert_eq!(chip_texts(&stopped), ["Limit reached 2/5"]);
    assert!(!stopped.toggle.enabled);
    assert!(stopped.reset.as_ref().is_some_and(|reset| reset.enabled));
    let mut running = input(5, 5, false);
    running.enabled = true;
    let running = auto_fix_controls_of(&running, 0);
    assert!(running.reset.is_none());
    assert_eq!(chip_texts(&running), ["0 left"]);
}

#[test]
fn a_failure_expands_the_bar_once_and_a_repoll_of_it_never_again() {
    let mut memory = BarMemory::default();
    assert!(
        !memory.observe(Some(1), Some(PrGlyph::Failing)),
        "the first view is a baseline"
    );
    assert!(!memory.observe(Some(1), Some(PrGlyph::Pending)));
    assert!(memory.observe(Some(1), Some(PrGlyph::Failing)));
    assert!(!memory.observe(Some(1), Some(PrGlyph::Failing)));
    assert!(!memory.observe(Some(1), Some(PrGlyph::Unknown)));
    assert!(
        !memory.observe(Some(1), Some(PrGlyph::Failing)),
        "recovering into the same failure is no move"
    );
    assert!(
        !memory.observe(Some(2), Some(PrGlyph::Failing)),
        "a new link starts a new baseline"
    );
}

#[test]
fn a_check_label_nobody_knows_is_shown_as_it_is() {
    assert_eq!(conclusion_word(Some("timed_out")), "timed out");
    assert_eq!(conclusion_word(Some("other")), "unfinished");
    assert_eq!(conclusion_word(None), "unfinished");
    assert_eq!(conclusion_word(Some("brand_new")), "brand_new");
    let unknown = CheckRow {
        name: "x",
        status: "waiting",
        conclusion: None,
    };
    assert_eq!(verdict_of_labels(&[unknown], true), Verdict::Pending);
}

// Given: check lists mixing the finished and unfinished, every conclusion the facts carry, and
// complete and partial lists
// When: the verdict is taken over their labels
// Then: a finished failure fails the list whether or not it is complete or others still run;
// otherwise an unfinished check keeps it pending; otherwise an empty or partial list is unknown
// (a partial list never passes); otherwise it passes only if every check passed
#[test]
fn the_verdict_over_labels_combines_completion_conclusion_and_the_lists_completeness() {
    fn row<'a>(status: &'a str, conclusion: Option<&'a str>) -> CheckRow<'a> {
        CheckRow {
            name: "check",
            status,
            conclusion,
        }
    }
    let done = |conclusion| row("completed", Some(conclusion));
    let cases: Vec<(Vec<CheckRow<'_>>, bool, Verdict)> = vec![
        (vec![], true, Verdict::Unknown),
        (vec![], false, Verdict::Unknown),
        (vec![done("success")], true, Verdict::Passing),
        (vec![done("success")], false, Verdict::Unknown),
        (
            vec![done("success"), done("neutral"), done("skipped")],
            true,
            Verdict::Passing,
        ),
        (vec![done("failure")], true, Verdict::Failing),
        (vec![done("failure")], false, Verdict::Failing),
        (vec![done("timed_out")], true, Verdict::Failing),
        (vec![done("startup_failure")], true, Verdict::Failing),
        (
            vec![row("in_progress", None), done("failure")],
            false,
            Verdict::Failing,
        ),
        (vec![row("in_progress", None)], true, Verdict::Pending),
        (vec![row("queued", None)], false, Verdict::Pending),
        (
            vec![done("success"), row("in_progress", None)],
            true,
            Verdict::Pending,
        ),
        (
            vec![row("in_progress", Some("failure"))],
            true,
            Verdict::Pending,
        ),
        (vec![done("cancelled")], true, Verdict::Unsettled),
        (vec![row("completed", None)], true, Verdict::Unsettled),
        (
            vec![done("success"), done("action_required")],
            true,
            Verdict::Unsettled,
        ),
        (vec![done("cancelled")], false, Verdict::Unknown),
    ];
    for (checks, complete, expected) in cases {
        assert_eq!(
            verdict_of_labels(&checks, complete),
            expected,
            "{checks:?} complete={complete}"
        );
    }
}

// The check labels the facts carry: every status, and every conclusion or none.
const STATUSES: [&str; 3] = ["queued", "in_progress", "completed"];
const CONCLUSIONS: [Option<&str>; 11] = [
    None,
    Some("success"),
    Some("failure"),
    Some("neutral"),
    Some("cancelled"),
    Some("skipped"),
    Some("timed_out"),
    Some("action_required"),
    Some("stale"),
    Some("startup_failure"),
    Some("other"),
];

type Labels = (&'static str, Option<&'static str>);

fn check_lists() -> Vec<Vec<Labels>> {
    let singles: Vec<Labels> = STATUSES
        .iter()
        .flat_map(|status| {
            CONCLUSIONS
                .iter()
                .map(move |conclusion| (*status, *conclusion))
        })
        .collect();
    let mut lists = vec![Vec::new()];
    for a in &singles {
        lists.push(vec![*a]);
        for b in &singles {
            lists.push(vec![*a, *b]);
        }
    }
    for a in &singles {
        for b in singles.iter().step_by(3) {
            for c in singles.iter().step_by(5) {
                lists.push(vec![*a, *b, *c]);
            }
        }
    }
    lists
}

// Given: every combination of check status, conclusion (stale and other included) and a
// complete or partial list, as the facts carry them
// When: the runtime decides the verdict over the stored facts and the GUI over their labels
// Then: both give the same verdict for each of them, so the bar never says what the core does not
//
// The rows are built from the parsed facts the way the host does it (`as_str()` of the status and
// the conclusion), not from the strings the facts were written with. This test uses the existing
// `runtime` dependency of the GUI; when B2 removes it, move the test to a place that can depend on
// both, such as core-client-e2e.
#[test]
fn the_verdict_over_labels_is_the_runtimes_verdict_for_every_state_conclusion_and_completeness() {
    use runtime::pull_requests::diff::{ChecksVerdict, checks_verdict};
    for checks in check_lists() {
        for complete in [true, false] {
            let facts = serde_json::json!({
                "state": "open",
                "base_branch": "main",
                "head_repository": null,
                "head_branch": "feature",
                "head_sha": "abc",
                "checks": checks.iter().map(|(status, conclusion)| serde_json::json!({
                    "provider_id": "c",
                    "kind": "check_run",
                    "name": "c",
                    "status": status,
                    "conclusion": conclusion,
                    "head_sha": "abc",
                })).collect::<Vec<_>>(),
                "checks_complete": complete,
                "review_decision": "none",
            });
            let facts = serde_json::from_value(facts).unwrap();
            let expected = match checks_verdict(&facts) {
                ChecksVerdict::Unknown => Verdict::Unknown,
                ChecksVerdict::Pending => Verdict::Pending,
                ChecksVerdict::Failing => Verdict::Failing,
                ChecksVerdict::Passing => Verdict::Passing,
                ChecksVerdict::Unsettled => Verdict::Unsettled,
            };
            let rows: Vec<CheckRow<'_>> = facts
                .checks
                .iter()
                .map(|check| CheckRow {
                    name: &check.name,
                    status: check.status.as_str(),
                    conclusion: check.conclusion.map(|conclusion| conclusion.as_str()),
                })
                .collect();
            assert_eq!(
                verdict_of_labels(&rows, complete),
                expected,
                "{checks:?} complete={complete}"
            );
        }
    }
}

fn link_button_disabled(input: &str, ready: bool) -> bool {
    let reading = Reading::unchecked(input);
    let mut text = input.to_owned();
    let harness = Harness::builder().build_ui(move |ui| {
        link_dialog_view(ui.ctx(), &mut text, &reading, ready, None);
    });
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Link")
        .accesskit_node()
        .is_disabled()
}

#[test]
fn text_the_core_reads_enables_link_only_when_the_thread_is_ready() {
    assert_eq!(Reading::unchecked("  "), Reading::Empty);
    assert_eq!(Reading::unchecked("o/r#7"), Reading::Unchecked);
    assert!(!link_button_disabled("o/r#7", true));
    assert!(link_button_disabled("o/r#7", false));
    assert!(link_button_disabled("", true));
}

// Given: an open pull request without a failure, a closed one, and an opted-out failing one
// When: the controls are computed
// Then: a closed pull request offers neither switch nor send, one without a failed check
// offers the switch and says there is nothing to send, and an opted-out failing one offers both
#[test]
fn the_switch_and_the_send_follow_the_state_of_the_pull_request() {
    let mut closed = input(5, 0, false);
    closed.open = false;
    closed.failing = false;
    let controls = auto_fix_controls_of(&closed, 0);
    assert!(!controls.toggle.enabled);
    assert_eq!(controls.toggle.hover, "The pull request is not open");
    assert!(!controls.send.enabled);

    let mut passing = input(5, 0, false);
    passing.failing = false;
    passing.enabled = false;
    passing.destination = None;
    let controls = auto_fix_controls_of(&passing, 0);
    assert!(controls.toggle.enabled);
    assert!(!controls.send.enabled);
    assert_eq!(controls.send.hover, "No failed check to send");

    let mut opted_out = input(5, 0, false);
    opted_out.enabled = false;
    opted_out.destination = None;
    let controls = auto_fix_controls_of(&opted_out, 0);
    assert!(!controls.on_here);
    assert!(controls.toggle.enabled && controls.send.enabled);
    assert!(controls.chips.is_empty());
}

// Given: auto fix on in another thread
// Then: this thread says so, turning it on here is offered as a move that names the thread it
// moves from, and the owner's sends are not counted as this thread's
#[test]
fn auto_fix_on_in_another_thread_is_said_and_turning_it_on_here_names_the_move() {
    let mut elsewhere = input(5, 2, false);
    elsewhere.destination = Some("t2");
    let controls = auto_fix_controls_of(&elsewhere, 0);
    assert!(!controls.on_here);
    assert_eq!(chip_texts(&controls), ["On in another thread"]);
    assert_eq!(controls.moves_from.as_deref(), Some("t2"));
    assert!(controls.toggle.enabled);
    assert!(controls.toggle.hover.contains("instead of"));
}

// Given: sends used and sends reserved for notices not taken yet
// Then: both count against what is left, and the hover gives the sum against the limit
#[test]
fn reserved_sends_count_against_what_is_left() {
    let mut reserving = input(3, 1, false);
    reserving.reserved = 1;
    let controls = auto_fix_controls_of(&reserving, 0);
    assert_eq!(chip_texts(&controls), ["1 left"]);
    assert_eq!(
        controls.chips[0].hover.as_deref(),
        Some("2 of 3 automatic sends used")
    );
    reserving.reserved = 2;
    assert_eq!(
        auto_fix_controls_of(&reserving, 0).chips[0].tone,
        ChipTone::Warning
    );
}

// Given: a failing head that is not confirmed as the agent's push, a failure whose checks are
// still running, and the global switch off
// Then: each is its own chip, none of them stops the person's send, and a head the agent
// pushed with finished checks has none
#[test]
fn what_makes_auto_fix_wait_is_said_and_never_stops_the_person() {
    let mut external = input(5, 0, false);
    external.head_from_agent = false;
    let controls = auto_fix_controls_of(&external, 0);
    assert!(chip_texts(&controls).contains(&"External commit"));
    assert!(controls.send.enabled);

    let mut running = input(5, 0, false);
    running.checks_pending = true;
    let controls = auto_fix_controls_of(&running, 0);
    assert!(chip_texts(&controls).contains(&"Waiting for checks"));
    assert!(!chip_texts(&controls).contains(&"External commit"));
    assert!(controls.send.enabled);

    let mut off = input(5, 0, false);
    off.global_enabled = false;
    let controls = auto_fix_controls_of(&off, 0);
    assert!(chip_texts(&controls).contains(&"Off by settings"));
    assert!(controls.send.enabled);

    let ready = auto_fix_controls_of(&input(5, 0, false), 0);
    assert_eq!(chip_texts(&ready), ["5 left"]);
}
