//! The evaluation feature drawn headless: a group that is missing, one that is
//! unusable and one that is there are three different rows, a member's report is
//! present, missing or unavailable, the pages follow the legacy panel's breadcrumb,
//! and the screen only ever sends queries.
use super::*;
use crate::core_client::features::FeatureAction;
use crate::core_client::features::FeatureError;
use crate::core_client::features::execution::tests::{
    Screen, answer, asked, come_back, query_of, screen,
};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use std::time::Duration;
use workbench_protocol::{
    ids::OperationId,
    management::EvaluationArtifactKind,
    namespaces::{
        diagnostics::{BoundedText, ReadOutcome},
        evaluation::{
            EvaluationList, EvaluationMemberCounts, EvaluationMemberSummary, EvaluationTrialCounts,
        },
    },
    operation::{OperationState, OperationView},
    views::Page,
    wire::Revision,
};

/// A screen the width of one column: the tab pages from the groups to a thread.
pub(super) const NARROW: egui::Vec2 = egui::vec2(700.0, 600.0);

/// A screen wide enough for the groups to sit beside what is opened.
pub(super) const WIDE: egui::Vec2 = egui::vec2(1000.0, 600.0);

/// `feature` on a screen `size` wide, as the dock draws a tab.
pub(super) fn screen_of(
    feature: EvaluationFeature,
    thread: Option<&str>,
    size: egui::Vec2,
) -> Harness<'static, Screen> {
    let mut screen = screen(Box::new(feature), thread);
    screen.set_size(size);
    screen
}

pub(super) fn view(id: &OperationId, state: OperationState) -> OperationView {
    OperationView {
        operation_id: id.clone(),
        state,
        revision: Revision(1),
        result: None,
    }
}

pub(super) fn group_id(id: &str) -> EvaluationGroupId {
    EvaluationGroupId::new(id).unwrap()
}

pub(super) fn row(id: &str, presence: ArtifactPresence) -> EvaluationGroupSummary {
    let present = presence == ArtifactPresence::Present;
    EvaluationGroupSummary {
        group: group_id(id),
        presence,
        problem: (presence == ArtifactPresence::Problem)
            .then_some(EvaluationProblemKind::Malformed),
        phase: present.then_some(EvaluationGroupPhase::Finished),
        started_at: present.then(|| "2026-10-20".to_owned()),
        finished_at: None,
        members_total: present.then_some(1),
        member_counts: None,
        trial_counts: None,
        revision: Revision(1),
    }
}

pub(super) fn artifact(
    group: &str,
    member: &str,
    kind: EvaluationArtifactKind,
    presence: ArtifactPresence,
) -> EvaluationArtifactRef {
    EvaluationArtifactRef {
        group: group_id(group),
        member: EvaluationMemberId::new(member).unwrap(),
        kind,
        presence,
    }
}

pub(super) fn member(group: &str, name: &str, report: ArtifactPresence) -> EvaluationMemberSummary {
    EvaluationMemberSummary {
        member: EvaluationMemberId::new(name).unwrap(),
        index: 0,
        thread_id: "thread-1".into(),
        phase: EvaluationMemberPhase::Finished,
        trials: EvaluationTrialCounts {
            planned: 2,
            queued: 0,
            running: 0,
            finished: 2,
            failed: 0,
            interrupted: 0,
            unavailable: 0,
            unverified: 0,
        },
        report: artifact(group, name, EvaluationArtifactKind::Report, report),
        replay: artifact(
            group,
            name,
            EvaluationArtifactKind::Replay,
            ArtifactPresence::Missing,
        ),
        failure: None,
        problems: 0,
    }
}

pub(super) fn list_answer(id: &OperationId, items: Vec<EvaluationGroupSummary>) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Evaluation(EvaluationReply::List(Box::new(
        ReadOutcome {
            operation: view(id, OperationState::Ready),
            data: Some(EvaluationList {
                groups: Page {
                    items,
                    next_cursor: None,
                    snapshot_revision: Revision(1),
                },
                omitted: 0,
                scan_truncated: false,
                problem: None,
            }),
        },
    )))))
}

pub(super) fn group_answer(id: &OperationId, detail: EvaluationGroupDetail) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Evaluation(EvaluationReply::Group(
        Box::new(ReadOutcome {
            operation: view(id, OperationState::Ready),
            data: Some(detail),
        }),
    ))))
}

pub(super) fn detail(
    phase: EvaluationGroupPhase,
    members: Vec<EvaluationMemberSummary>,
) -> EvaluationGroupDetail {
    EvaluationGroupDetail {
        group: group_id("g-ok"),
        phase,
        started_at: "2026-10-20".into(),
        finished_at: None,
        notice: None,
        notice_pending: false,
        candidate: None,
        members_omitted: 0,
        members_total: members.len() as u32,
        members,
        revision: Revision(1),
    }
}

/// A screen listing `g-ok`, with `g-ok` clicked: returns the group ask.
fn screen_with_group_asked() -> (Harness<'static, Screen>, u64, GetEvaluation) {
    let mut screen = screen_of(EvaluationFeature::manual(), None, NARROW);
    let first = asked(&mut screen);
    let Query::Evaluation(EvaluationQuery::ListEvaluations(list)) = query_of(&first[0]) else {
        panic!("a list was expected");
    };
    answer(
        &mut screen,
        first[0].tag,
        list_answer(
            &list.operation_id,
            vec![row("g-ok", ArtifactPresence::Present)],
        ),
    );
    screen.get_by_label("g-ok: Finished").click();
    let group_ask = asked(&mut screen);
    let Query::Evaluation(EvaluationQuery::GetEvaluation(get)) = query_of(&group_ask[0]) else {
        panic!("a group was expected");
    };
    let get = get.clone();
    (screen, group_ask[0].tag, get)
}

#[test]
fn three_kinds_of_group_three_kinds_of_report_and_no_command() {
    let mut screen = screen_of(EvaluationFeature::manual(), None, NARROW);
    let first = asked(&mut screen);
    assert_eq!(first.len(), 1);
    let Query::Evaluation(EvaluationQuery::ListEvaluations(list)) = query_of(&first[0]) else {
        panic!("a list was expected");
    };
    answer(
        &mut screen,
        first[0].tag,
        list_answer(
            &list.operation_id,
            vec![
                row("g-ok", ArtifactPresence::Present),
                row("g-gone", ArtifactPresence::Missing),
                row("g-bad", ArtifactPresence::Problem),
            ],
        ),
    );
    screen.get_by_label("g-ok: Finished");
    screen.get_by_label("Finished");
    screen.get_by_label("2026-10-20");
    screen.get_by_label("g-gone: record missing");
    screen.get_by_label("record missing");
    screen.get_by_label("g-bad: artifact problem");
    screen.get_by_label("Artifact problem: malformed");

    screen.get_by_label("g-ok: Finished").click();
    let group_ask = asked(&mut screen);
    let Query::Evaluation(EvaluationQuery::GetEvaluation(get)) = query_of(&group_ask[0]) else {
        panic!("a group was expected");
    };
    assert_eq!(get.group.as_str(), "g-ok");
    answer(
        &mut screen,
        group_ask[0].tag,
        group_answer(
            &get.operation_id,
            detail(
                EvaluationGroupPhase::Incomplete,
                vec![
                    member("g-ok", "member-a", ArtifactPresence::Present),
                    EvaluationMemberSummary {
                        thread_id: "thread-2".into(),
                        ..member("g-ok", "member-b", ArtifactPresence::Problem)
                    },
                ],
            ),
        ),
    );
    // The group page replaces the list, as in the legacy panel.
    assert!(screen.query_by_label("g-gone").is_none());
    screen.get_by_label("Incomplete");
    screen.get_by_label("Threads");
    screen.get_by_label("thread-1: Finished");
    screen.get_by_label("thread-2: Finished");
    assert_eq!(screen.query_all_by_label("Finished").count(), 2);
    assert_eq!(
        screen
            .query_all_by_label_contains("2 of 2 trials finished")
            .count(),
        2
    );
    assert_eq!(
        screen
            .query_all_by_label_contains("Report: available")
            .count(),
        1
    );
    assert_eq!(
        screen
            .query_all_by_label_contains("Report: unusable")
            .count(),
        1
    );

    screen.get_by_label("thread-2: Finished").click();
    let report_ask = asked(&mut screen);
    let Query::Evaluation(EvaluationQuery::GetEvaluationReport(report)) = query_of(&report_ask[0])
    else {
        panic!("a report was expected");
    };
    assert_eq!(report.member.as_str(), "member-b");
    answer(
        &mut screen,
        report_ask[0].tag,
        FeatureReply::Query(Ok(QueryReply::Evaluation(EvaluationReply::Report(
            Box::new(ReadOutcome {
                operation: view(&report.operation_id, OperationState::Ready),
                data: Some(EvaluationReportText {
                    artifact: artifact(
                        "g-ok",
                        "member-b",
                        EvaluationArtifactKind::Report,
                        ArtifactPresence::Problem,
                    ),
                    text: None,
                    problem: Some(EvaluationProblemKind::UnsafePath),
                }),
            }),
        )))),
    );
    screen.get_by_label("Artifact problem: unsafe_path");
    assert!(screen.query_by_label("Threads").is_none());
}

#[test]
fn a_present_report_shows_its_cut_text() {
    let (mut screen, tag, get) = screen_with_group_asked();
    answer(
        &mut screen,
        tag,
        group_answer(
            &get.operation_id,
            detail(
                EvaluationGroupPhase::Finished,
                vec![member("g-ok", "member-a", ArtifactPresence::Present)],
            ),
        ),
    );
    screen.get_by_label("thread-1: Finished").click();
    let report_ask = asked(&mut screen);
    let Query::Evaluation(EvaluationQuery::GetEvaluationReport(report)) = query_of(&report_ask[0])
    else {
        panic!("a report was expected");
    };
    answer(
        &mut screen,
        report_ask[0].tag,
        FeatureReply::Query(Ok(QueryReply::Evaluation(EvaluationReply::Report(
            Box::new(ReadOutcome {
                operation: view(&report.operation_id, OperationState::Ready),
                data: Some(EvaluationReportText {
                    artifact: artifact(
                        "g-ok",
                        "member-a",
                        EvaluationArtifactKind::Report,
                        ArtifactPresence::Present,
                    ),
                    text: Some(BoundedText {
                        text: "# Summary\n\nthe candidate won".into(),
                        total_bytes: 9000,
                        truncated: true,
                    }),
                    problem: None,
                }),
            }),
        )))),
    );
    screen.get_by_label("Trials 2");
    screen.get_by_label_contains("the candidate won");
    screen.get_by_label("Showing the start of report.md (28 of 9000 bytes).");
}

fn opened_urls(screen: &Harness<'static, Screen>) -> Vec<String> {
    screen
        .output()
        .platform_output
        .commands
        .iter()
        .filter_map(|command| match command {
            egui::OutputCommand::OpenUrl(open) => Some(open.url.clone()),
            _ => None,
        })
        .collect()
}

// Given: a report whose markdown links a web page, a remote-host file, a mail address
//        and a custom scheme
// When: each link is clicked
// Then: only the web page is handed to the desktop
#[test]
fn a_report_link_opens_externally_only_when_it_is_a_web_page() {
    let (mut screen, tag, get) = screen_with_group_asked();
    answer(
        &mut screen,
        tag,
        group_answer(
            &get.operation_id,
            detail(
                EvaluationGroupPhase::Finished,
                vec![member("g-ok", "member-a", ArtifactPresence::Present)],
            ),
        ),
    );
    screen.get_by_label("thread-1: Finished").click();
    let report_ask = asked(&mut screen);
    let Query::Evaluation(EvaluationQuery::GetEvaluationReport(report)) = query_of(&report_ask[0])
    else {
        panic!("a report was expected");
    };
    answer(
        &mut screen,
        report_ask[0].tag,
        report_answer(
            &report.operation_id,
            "[Web](https://example.com/page)\n\n[Remote](file://otherhost/etc/hosts)\n\n\
             [Mail](mailto:me@example.com)\n\n[Custom](evil-scheme://run)",
        ),
    );

    for (label, url, handed) in [
        ("Remote", "file://otherhost/etc/hosts", false),
        ("Mail", "mailto:me@example.com", false),
        ("Custom", "evil-scheme://run", false),
        ("Web", "https://example.com/page", true),
    ] {
        screen.get_by_label(label).click();
        screen.step();
        let opened = opened_urls(&screen);
        assert_eq!(opened.iter().any(|opened| opened == url), handed, "{label}");
        assert!(
            opened
                .iter()
                .all(|opened| opened == "https://example.com/page"),
            "{label}: {opened:?}"
        );
    }
}

#[test]
fn the_groups_link_goes_back_and_a_late_group_answer_is_dropped() {
    let (mut screen, tag, get) = screen_with_group_asked();
    screen.get_by_label("Loading…");
    screen.get_by_label("‹ Groups").click();
    screen.run();
    screen.get_by_label("g-ok: Finished");
    assert!(screen.query_by_label("‹ Groups").is_none());

    // The group was forgotten with the page: its answer does not bring the page back.
    answer(
        &mut screen,
        tag,
        group_answer(
            &get.operation_id,
            detail(
                EvaluationGroupPhase::Finished,
                vec![member("g-ok", "member-a", ArtifactPresence::Present)],
            ),
        ),
    );
    assert!(screen.query_by_label("thread-1: Finished").is_none());
    screen.get_by_label("g-ok: Finished");
    assert!(asked(&mut screen).is_empty());
}

#[test]
fn an_unverified_group_says_what_unverified_means_and_its_candidate_folds() {
    let (mut screen, tag, get) = screen_with_group_asked();
    let mut unverified = detail(
        EvaluationGroupPhase::Unverified,
        vec![member("g-ok", "member-a", ArtifactPresence::Missing)],
    );
    unverified.candidate = Some(BoundedText {
        text: "model = \"candidate\"".into(),
        total_bytes: 4096,
        truncated: true,
    });
    answer(
        &mut screen,
        tag,
        group_answer(&get.operation_id, unverified),
    );
    screen.get_by_label("Unverified");
    screen.get_by_label(crate::panes::evaluation_widgets::UNVERIFIED_HINT);
    assert!(screen.query_by_label("model = \"candidate\"").is_none());
    screen.get_by_label("Candidate configuration").click();
    screen.run();
    screen.get_by_label("model = \"candidate\"");
    screen.get_by_label("Showing the start of 4096 bytes.");

    // A member's page, then the group's link in the breadcrumb, back to the threads.
    screen.get_by_label("thread-1: Finished").click();
    asked(&mut screen);
    screen.get_by_label("Trials 2");
    // The breadcrumb and the heading both name the thread.
    assert_eq!(screen.query_all_by_label("thread-1").count(), 2);
    screen.get_by_label("g-ok").click();
    screen.run();
    screen.get_by_label("Threads");
}

pub(super) fn report_answer(id: &OperationId, text: &str) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Evaluation(EvaluationReply::Report(
        Box::new(ReadOutcome {
            operation: view(id, OperationState::Ready),
            data: Some(EvaluationReportText {
                artifact: artifact(
                    "g-ok",
                    "member-a",
                    EvaluationArtifactKind::Report,
                    ArtifactPresence::Present,
                ),
                text: Some(BoundedText {
                    text: text.into(),
                    total_bytes: text.len() as u64,
                    truncated: false,
                }),
                problem: None,
            }),
        }),
    ))))
}

#[test]
fn coming_back_to_a_report_page_re_reads_the_group_and_the_report_and_stays() {
    let (mut screen, tag, get) = screen_with_group_asked();
    let finished = || {
        detail(
            EvaluationGroupPhase::Finished,
            vec![member("g-ok", "member-a", ArtifactPresence::Present)],
        )
    };
    answer(
        &mut screen,
        tag,
        group_answer(&get.operation_id, finished()),
    );
    screen.get_by_label("thread-1: Finished").click();
    let report_ask = asked(&mut screen);
    let Query::Evaluation(EvaluationQuery::GetEvaluationReport(report)) = query_of(&report_ask[0])
    else {
        panic!("a report was expected");
    };
    answer(
        &mut screen,
        report_ask[0].tag,
        report_answer(&report.operation_id, "first reading"),
    );
    screen.get_by_label_contains("first reading");

    come_back(&mut screen);
    let again = asked(&mut screen);
    let group_again = again
        .iter()
        .find_map(|ask| match query_of(ask) {
            Query::Evaluation(EvaluationQuery::GetEvaluation(get)) => Some((ask.tag, get.clone())),
            _ => None,
        })
        .expect("the group is re-read");
    let report_again = again
        .iter()
        .find_map(|ask| match query_of(ask) {
            Query::Evaluation(EvaluationQuery::GetEvaluationReport(report)) => {
                Some((ask.tag, report.clone()))
            }
            _ => None,
        })
        .expect("the report is re-read");
    assert_eq!(report_again.1.member.as_str(), "member-a");
    // While both are in flight the page stays the member's with its report, never the threads list.
    screen.get_by_label_contains("first reading");
    screen.get_by_label_contains("Trials ");
    assert!(screen.query_by_label("Threads").is_none());

    answer(
        &mut screen,
        group_again.0,
        group_answer(&group_again.1.operation_id, finished()),
    );
    answer(
        &mut screen,
        report_again.0,
        report_answer(&report_again.1.operation_id, "second reading"),
    );
    screen.get_by_label_contains("second reading");
    assert!(screen.query_by_label("Threads").is_none());
    assert_eq!(screen.query_all_by_label("thread-1").count(), 2);
}

// Given: the first page of the groups, which has more pages, and a replacement of the cut under
//        way when the end of the list comes into view
// When: the frames run during the replacement, then after the install
// Then: nothing is asked and no failure is shown meanwhile; the next page is asked once, from the
//       cursor of the first page, after the install
#[test]
fn the_next_page_waits_for_the_install_and_is_asked_once_after_it() {
    let mut screen = screen_of(EvaluationFeature::manual(), None, NARROW);
    let first = asked(&mut screen);
    let Query::Evaluation(EvaluationQuery::ListEvaluations(list)) = query_of(&first[0]) else {
        panic!("a list was expected");
    };
    screen.state_mut().reads_held = true;
    let mut reply = list_answer(
        &list.operation_id,
        vec![row("g-ok", ArtifactPresence::Present)],
    );
    if let FeatureReply::Query(Ok(QueryReply::Evaluation(EvaluationReply::List(outcome)))) =
        &mut reply
    {
        outcome.data.as_mut().unwrap().groups.next_cursor =
            Some(workbench_protocol::ids::PageCursor::new("page-2").unwrap());
    }
    answer(&mut screen, first[0].tag, reply);
    for _ in 0..3 {
        assert!(
            asked(&mut screen).is_empty(),
            "asked during the replacement"
        );
    }
    assert!(screen.query_by_label_contains("Retry").is_none());

    screen.state_mut().reads_held = false;
    let after = asked(&mut screen);
    assert_eq!(after.len(), 1, "{after:?}");
    assert!(matches!(
        query_of(&after[0]),
        Query::Evaluation(EvaluationQuery::ListEvaluations(ListEvaluations {
            page: PageRequest {
                cursor: Some(_),
                ..
            },
            ..
        }))
    ));
    assert!(asked(&mut screen).is_empty(), "asked twice");
}

pub(super) fn member_in(
    name: &str,
    index: u32,
    thread: &str,
    phase: EvaluationMemberPhase,
) -> EvaluationMemberSummary {
    EvaluationMemberSummary {
        index,
        thread_id: thread.into(),
        phase,
        ..member("g-ok", name, ArtifactPresence::Missing)
    }
}

/// The group `g-ok` open on a screen one column wide, as a person who chose it left it.
pub(super) fn open_group(
    feature: EvaluationFeature,
    detail: EvaluationGroupDetail,
    named_threads: &[(&str, &str)],
) -> Harness<'static, Screen> {
    open_group_on(feature, detail, named_threads, NARROW)
}

pub(super) fn open_group_on(
    feature: EvaluationFeature,
    detail: EvaluationGroupDetail,
    named_threads: &[(&str, &str)],
    size: egui::Vec2,
) -> Harness<'static, Screen> {
    let feature = EvaluationFeature {
        auto_select: false,
        ..feature
    };
    let mut screen = screen_of(feature, None, size);
    for (id, title) in named_threads {
        screen.state_mut().cache.threads.insert(
            (*id).into(),
            serde_json::from_value(serde_json::json!({
                "id": id, "project": "p", "title": title, "state": "idle",
                "revision": "1", "updated_at": "1",
            }))
            .unwrap(),
        );
    }
    let first = asked(&mut screen);
    let Query::Evaluation(EvaluationQuery::ListEvaluations(list)) = query_of(&first[0]) else {
        panic!("a list was expected");
    };
    answer(
        &mut screen,
        first[0].tag,
        list_answer(
            &list.operation_id,
            vec![row("g-ok", ArtifactPresence::Present)],
        ),
    );
    screen.get_by_label("g-ok: Finished").click();
    let ask = asked(&mut screen);
    let Query::Evaluation(EvaluationQuery::GetEvaluation(get)) = query_of(&ask[0]) else {
        panic!("a group was expected");
    };
    answer(
        &mut screen,
        ask[0].tag,
        group_answer(&get.operation_id, detail),
    );
    screen
}

// Given: a running group with a finished, a running, a failed and an unverified thread
// When: its page is drawn, then the Failed chip is chosen
// Then: one card per thread is titled by the thread's name (its id when unknown) and named by
//       its phase; the cards read running, failed, unverified, finished; the chips count the
//       members; the page is live; the chip narrows the cards
#[test]
fn a_group_is_cards_sorted_by_state_and_narrowed_by_the_chips() {
    let mut failed = member_in("m-failed", 2, "thr-c", EvaluationMemberPhase::Failed);
    failed.failure = Some("verify exited 1".into());
    let members = vec![
        member_in("m-done", 0, "thr-a", EvaluationMemberPhase::Finished),
        member_in("m-run", 1, "thr-b", EvaluationMemberPhase::RunningTrials),
        failed,
        member_in("m-unv", 3, "thr-d", EvaluationMemberPhase::Unverified),
    ];
    let mut screen = open_group(
        EvaluationFeature::default(),
        detail(EvaluationGroupPhase::Running, members),
        &[("thr-a", "Docs ledger")],
    );

    let order = [
        "thr-b: Running trials",
        "thr-c: Failed",
        "thr-d: Unverified",
        "Docs ledger: Finished",
    ];
    let places: Vec<_> = order
        .iter()
        .map(|label| {
            let rect = screen.get_by_label(label).rect();
            (rect.min.y.round() as i32, rect.min.x.round() as i32)
        })
        .collect();
    assert!(
        places.windows(2).all(|pair| pair[0] < pair[1]),
        "{places:?}"
    );
    for chip in [
        "All 4",
        "Running 1",
        "Failed 1",
        "Unverified 1",
        "Finished 1",
    ] {
        screen.get_by_label(chip);
    }
    screen.get_by_label("Live");
    screen.get_by_label("Failed: verify exited 1");
    screen.get_by_label("Started 2026-10-20 · 4 threads");
    screen.get_by_label("thr-c: Failed").hover();
    screen.run_steps(6);
    screen.get_by_label("thread thr-c\nmember m-failed");

    screen.get_by_label("Failed 1").click();
    screen.run_steps(2);
    screen.get_by_label("thr-c: Failed");
    assert!(screen.query_by_label("thr-b: Running trials").is_none());
    assert!(screen.query_by_label("Docs ledger: Finished").is_none());
}

// Given: a running group on screen, whose rereading is due at once
// When: the page is drawn and the core answers with the group still running, then finished
// Then: the group is asked for again each time without a click and without hiding its cards;
//       once it has finished it is not asked for again and is no longer live
#[test]
fn a_running_group_is_read_again_in_place_until_it_finishes() {
    let running = || {
        detail(
            EvaluationGroupPhase::Running,
            vec![member_in(
                "m-run",
                0,
                "thr-b",
                EvaluationMemberPhase::RunningTrials,
            )],
        )
    };
    let feature = EvaluationFeature {
        poll: Duration::ZERO,
        ..EvaluationFeature::default()
    };
    let mut screen = open_group(feature, running(), &[]);
    for _ in 0..2 {
        let again = asked(&mut screen);
        let [ask] = again.as_slice() else {
            panic!("one reread was expected, got {again:?}");
        };
        let Query::Evaluation(EvaluationQuery::GetEvaluation(get)) = query_of(ask) else {
            panic!("a group was expected");
        };
        assert_eq!(get.group.as_str(), "g-ok");
        screen.get_by_label("thr-b: Running trials");
        assert!(screen.query_by_label("Loading…").is_none());
        answer(
            &mut screen,
            ask.tag,
            group_answer(&get.operation_id, running()),
        );
    }
    let last = asked(&mut screen);
    let Query::Evaluation(EvaluationQuery::GetEvaluation(get)) = query_of(&last[0]) else {
        panic!("a group was expected");
    };
    let mut finished = detail(
        EvaluationGroupPhase::Finished,
        vec![member_in(
            "m-run",
            0,
            "thr-b",
            EvaluationMemberPhase::Finished,
        )],
    );
    finished.finished_at = Some("2026-10-21".into());
    answer(
        &mut screen,
        last[0].tag,
        group_answer(&get.operation_id, finished),
    );
    assert!(asked(&mut screen).is_empty());
    screen.get_by_label("thr-b: Finished");
    assert!(screen.query_by_label("Live").is_none());
}

// Given: a group that is not running
// When: its page is drawn
// Then: it is not read again by the clock and not live, and has no Refresh; it is read again,
//       once and in place, when the person comes back to the window
#[test]
fn a_finished_group_is_not_read_again() {
    let feature = EvaluationFeature {
        poll: Duration::ZERO,
        ..EvaluationFeature::default()
    };
    let mut screen = open_group(
        feature,
        detail(
            EvaluationGroupPhase::Finished,
            vec![member_in("m", 0, "thr-b", EvaluationMemberPhase::Finished)],
        ),
        &[],
    );
    assert!(asked(&mut screen).is_empty());
    assert!(screen.query_by_label("Live").is_none());
    assert!(screen.query_by_label("Refresh").is_none());
    come_back(&mut screen);
    assert_eq!(gets(&asked(&mut screen)).len(), 1);
    screen.get_by_label("thr-b: Finished");
    assert!(screen.query_by_label("Loading…").is_none());
}

// Given: a finished group that has a notice, a thread with unusable files, a failed thread and
//        threads left out of the page
// When: its page is drawn
// Then: what the page showed before the cards is still there: the finish time, the notice, the
//       candidate configuration, the problem count, the failure and the omitted threads; the
//       thread id is on hover
#[test]
fn the_cards_keep_what_the_thread_rows_showed() {
    let mut problem = member_in("m-bad", 0, "thr-bad", EvaluationMemberPhase::Failed);
    problem.problems = 2;
    problem.failure = Some("verify exited 1".into());
    let mut group = detail(EvaluationGroupPhase::Finished, vec![problem]);
    group.finished_at = Some("2026-10-21 11:40".into());
    group.notice = Some(EvaluationGroupNotice::NotDelivered {
        reason: "run ended".into(),
    });
    group.candidate = Some(BoundedText {
        text: "model = \"candidate\"".into(),
        truncated: false,
        total_bytes: 19,
    });
    group.members_omitted = 3;
    group.members_total = 4;
    let mut screen = open_group(EvaluationFeature::default(), group, &[]);
    screen.get_by_label("Started 2026-10-20 · finished 2026-10-21 11:40 · 4 threads");
    screen.get_by_label("Not notified");
    screen.get_by_label("Candidate configuration");
    screen.get_by_label("2 artifact problems");
    screen.get_by_label("Failed: verify exited 1");
    screen.get_by_label("3 more threads not shown");
    screen.get_by_label("thr-bad: Failed").hover();
    screen.run();
    screen.get_by_label("thread thr-bad\nmember m-bad");
}

// ---- the groups beside what is opened ----------------------------------------------------------

pub(super) fn row_with(id: &str, phase: EvaluationGroupPhase) -> EvaluationGroupSummary {
    EvaluationGroupSummary {
        phase: Some(phase),
        ..row(id, ArtifactPresence::Present)
    }
}

pub(super) fn detail_of(
    group: &str,
    phase: EvaluationGroupPhase,
    members: Vec<EvaluationMemberSummary>,
) -> EvaluationGroupDetail {
    EvaluationGroupDetail {
        group: group_id(group),
        ..detail(phase, members)
    }
}

fn running_member() -> EvaluationMemberSummary {
    member_in("m-run", 0, "thr-run", EvaluationMemberPhase::RunningTrials)
}

pub(super) fn read_failed() -> FeatureReply {
    FeatureReply::Query(Err(FeatureError::new("the core could not read it")))
}

/// Every group the asks name, with the tag of each.
pub(super) fn gets(acts: &[FeatureAction]) -> Vec<(u64, GetEvaluation)> {
    acts.iter()
        .filter_map(|act| match query_of(act) {
            Query::Evaluation(EvaluationQuery::GetEvaluation(get)) => Some((act.tag, get.clone())),
            _ => None,
        })
        .collect()
}

pub(super) fn is_list(act: &FeatureAction) -> bool {
    matches!(
        query_of(act),
        Query::Evaluation(EvaluationQuery::ListEvaluations(_))
    )
}

/// The list the first frame asked for, answered with `groups`.
pub(super) fn answer_first_list(
    screen: &mut Harness<'static, Screen>,
    groups: Vec<EvaluationGroupSummary>,
) {
    let first = asked(screen);
    let Query::Evaluation(EvaluationQuery::ListEvaluations(list)) = query_of(&first[0]) else {
        panic!("a list was expected");
    };
    answer(
        screen,
        first[0].tag,
        list_answer(&list.operation_id, groups),
    );
}

/// `g-a` (running, read) and `g-b` (finished) listed on a wide screen, `g-a` opened by the
/// person, and its reread, which is due at once, asked and left waiting. Returns the reread.
fn live_group_a() -> (Harness<'static, Screen>, u64, GetEvaluation) {
    let mut screen = screen_of(EvaluationFeature::manual(), None, WIDE);
    answer_first_list(
        &mut screen,
        vec![
            row_with("g-a", EvaluationGroupPhase::Running),
            row_with("g-b", EvaluationGroupPhase::Finished),
        ],
    );
    screen.get_by_label("g-a: Running").click();
    let opened = gets(&asked(&mut screen));
    let [(tag, get)] = opened.as_slice() else {
        panic!("one read of g-a was expected, got {opened:?}");
    };
    answer(
        &mut screen,
        *tag,
        group_answer(
            &get.operation_id,
            detail_of("g-a", EvaluationGroupPhase::Running, vec![running_member()]),
        ),
    );
    // Only from here on: before, the list is read again for the group that runs in it.
    let feature = screen.state_mut().feature.as_evaluation_mut().unwrap();
    feature.poll = Duration::ZERO;
    let reread = gets(&asked(&mut screen));
    let [(tag, get)] = reread.as_slice() else {
        panic!("one reread of g-a was expected, got {reread:?}");
    };
    (screen, *tag, get.clone())
}

fn running_a(get: &GetEvaluation) -> FeatureReply {
    group_answer(
        &get.operation_id,
        detail_of("g-a", EvaluationGroupPhase::Running, vec![running_member()]),
    )
}

fn press(screen: &mut Harness<'static, Screen>, at: egui::Pos2, pressed: bool) {
    screen.event(egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    });
    screen.step();
}

// Given: groups whose first two are finished (the newer) and running (the older), then a list
//        that has a group that could not be read first, then a list with nothing to open
// When: the groups are first read
// Then: the running group is opened, else the first that could be read; with nothing readable
//       nothing is asked, and the group that turns up in a later read is opened
#[test]
fn the_first_running_group_is_opened_by_itself_else_the_first_that_was_read() {
    let mut screen = screen_of(EvaluationFeature::default(), None, NARROW);
    answer_first_list(
        &mut screen,
        vec![
            row_with("g-new", EvaluationGroupPhase::Finished),
            row_with("g-old", EvaluationGroupPhase::Running),
            row("g-gone", ArtifactPresence::Missing),
        ],
    );
    let opened = gets(&asked(&mut screen));
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert_eq!(opened[0].1.group.as_str(), "g-old");

    let mut screen = screen_of(EvaluationFeature::default(), None, NARROW);
    answer_first_list(
        &mut screen,
        vec![
            row("g-gone", ArtifactPresence::Missing),
            row_with("g-first", EvaluationGroupPhase::Finished),
            row_with("g-second", EvaluationGroupPhase::Finished),
        ],
    );
    let opened = gets(&asked(&mut screen));
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert_eq!(opened[0].1.group.as_str(), "g-first");

    let mut screen = screen_of(EvaluationFeature::default(), None, WIDE);
    answer_first_list(&mut screen, Vec::new());
    assert!(asked(&mut screen).is_empty(), "nothing to open");
    come_back(&mut screen);
    let again = asked(&mut screen);
    let Query::Evaluation(EvaluationQuery::ListEvaluations(list)) = query_of(&again[0]) else {
        panic!("a list was expected");
    };
    answer(
        &mut screen,
        again[0].tag,
        list_answer(
            &list.operation_id,
            vec![row_with("g-late", EvaluationGroupPhase::Finished)],
        ),
    );
    let opened = gets(&asked(&mut screen));
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert_eq!(opened[0].1.group.as_str(), "g-late");
}

// Given: the first group opened by itself, and another opened by the person
// When: a later read brings a running group to the front of the list
// Then: the person's group stays open and nothing is opened for the new one
#[test]
fn a_reread_after_the_person_chose_does_not_open_another_group() {
    let mut screen = screen_of(EvaluationFeature::default(), None, WIDE);
    answer_first_list(
        &mut screen,
        vec![
            row_with("g-a", EvaluationGroupPhase::Finished),
            row_with("g-b", EvaluationGroupPhase::Finished),
        ],
    );
    let auto = gets(&asked(&mut screen));
    answer(
        &mut screen,
        auto[0].0,
        group_answer(
            &auto[0].1.operation_id,
            detail_of("g-a", EvaluationGroupPhase::Finished, Vec::new()),
        ),
    );
    screen.get_by_label("g-b: Finished").click();
    let chosen = gets(&asked(&mut screen));
    assert_eq!(chosen[0].1.group.as_str(), "g-b");
    answer(
        &mut screen,
        chosen[0].0,
        group_answer(
            &chosen[0].1.operation_id,
            detail_of("g-b", EvaluationGroupPhase::Finished, Vec::new()),
        ),
    );

    come_back(&mut screen);
    let again = asked(&mut screen);
    let list = again.iter().find(|act| is_list(act)).expect("a list");
    let Query::Evaluation(EvaluationQuery::ListEvaluations(list_ask)) = query_of(list) else {
        unreachable!()
    };
    answer(
        &mut screen,
        list.tag,
        list_answer(
            &list_ask.operation_id,
            vec![
                row_with("g-c", EvaluationGroupPhase::Running),
                row_with("g-a", EvaluationGroupPhase::Finished),
                row_with("g-b", EvaluationGroupPhase::Finished),
            ],
        ),
    );
    let after = gets(&asked(&mut screen));
    assert!(
        after.iter().all(|(_, get)| get.group.as_str() != "g-c"),
        "{after:?}"
    );
    let feature = screen.state().feature.as_evaluation().unwrap();
    assert_eq!(feature.selected, Some(group_id("g-b")));
}

// Given: a group opened in one column, then the way back to the groups
// When: the groups are read again
// Then: the link back shows the groups and the group is not opened again by itself
#[test]
fn the_link_back_ends_the_opening_by_itself() {
    let mut screen = screen_of(EvaluationFeature::default(), None, NARROW);
    answer_first_list(&mut screen, vec![row("g-ok", ArtifactPresence::Present)]);
    let opened = gets(&asked(&mut screen));
    answer(
        &mut screen,
        opened[0].0,
        group_answer(
            &opened[0].1.operation_id,
            detail_of("g-ok", EvaluationGroupPhase::Finished, Vec::new()),
        ),
    );
    screen.get_by_label("‹ Groups").click();
    assert!(asked(&mut screen).is_empty());
    screen.get_by_label("g-ok: Finished");

    come_back(&mut screen);
    let again = asked(&mut screen);
    let Query::Evaluation(EvaluationQuery::ListEvaluations(list)) = query_of(&again[0]) else {
        panic!("a list was expected");
    };
    answer(
        &mut screen,
        again[0].tag,
        list_answer(
            &list.operation_id,
            vec![row("g-ok", ArtifactPresence::Present)],
        ),
    );
    assert!(asked(&mut screen).is_empty(), "nothing is opened again");
    screen.get_by_label("g-ok: Finished");
}

// Given: a group with counts of its threads and trials, one that is missing and one unusable
// When: the groups are drawn
// Then: a row says its state, its trials, how many threads finished, failed and were not read;
//       the missing row cannot be pressed, and pressing the unusable one reads it
#[test]
fn a_row_says_how_far_its_group_is_and_only_a_readable_record_opens() {
    let mut counted = row_with("g-a", EvaluationGroupPhase::Running);
    counted.members_total = Some(5);
    counted.member_counts = Some(EvaluationMemberCounts {
        running: 1,
        failed: 1,
        unverified: 0,
        finished: 2,
    });
    counted.trial_counts = Some(EvaluationTrialCounts {
        planned: 10,
        queued: 0,
        running: 2,
        finished: 4,
        failed: 1,
        interrupted: 0,
        unavailable: 0,
        unverified: 0,
    });
    let mut screen = screen_of(EvaluationFeature::manual(), None, WIDE);
    answer_first_list(
        &mut screen,
        vec![
            counted,
            row("g-gone", ArtifactPresence::Missing),
            row("g-bad", ArtifactPresence::Problem),
        ],
    );
    screen.get_by_label("g-a: Running");
    screen.get_by_label("2/5");
    screen.get_by_label("· 1 failed");
    screen.get_by_label("· 1 not read");
    screen.get_by_label("4 of 10 trials finished");
    // A group whose counts the core did not send has a dash where they would be.
    screen.get_by_label("g-bad: artifact problem");
    screen.get_by_label("Artifact problem: malformed");

    screen.get_by_label("g-gone: record missing").click();
    assert!(
        asked(&mut screen).is_empty(),
        "a missing record is not read"
    );
    screen.get_by_label("g-bad: artifact problem").click();
    let read = gets(&asked(&mut screen));
    assert_eq!(read.len(), 1, "{read:?}");
    assert_eq!(read[0].1.group.as_str(), "g-bad");
}

// Given: a group that runs and is open
// When: it is read again several times by itself
// Then: only the group is asked for each time; its row follows it without the list
#[test]
fn a_running_group_is_read_again_without_the_list() {
    let (mut screen, tag, get) = live_group_a();
    let mut reread = (tag, get);
    for _ in 0..4 {
        answer(&mut screen, reread.0, running_a(&reread.1));
        let acts = asked(&mut screen);
        assert!(!acts.is_empty(), "a running group is read again");
        assert!(
            !acts.iter().any(is_list),
            "the open group's row follows its detail"
        );
        let next = gets(&acts);
        let [(tag, get)] = next.as_slice() else {
            panic!("one reread was expected, got {next:?}");
        };
        reread = (*tag, get.clone());
    }
}

// Given: a group that runs, its reread left waiting
// When: the person comes back to the window, twice
// Then: the list is asked for once, and the group not while its reread is under way
#[test]
fn coming_back_while_a_reread_is_out_asks_for_the_list_alone() {
    let (mut screen, _, _) = live_group_a();
    come_back(&mut screen);
    come_back(&mut screen);
    let acts = asked(&mut screen);
    assert!(acts.len() == 1 && is_list(&acts[0]), "{acts:?}");
}

// Given: every phase of a member
// When: the core's count and the filter chips place it
// Then: both place it under the same one of the four states
#[test]
fn the_counts_and_the_chips_gather_the_phases_alike() {
    for phase in [
        EvaluationMemberPhase::Starting,
        EvaluationMemberPhase::RunningTrials,
        EvaluationMemberPhase::Reporting,
        EvaluationMemberPhase::Finished,
        EvaluationMemberPhase::FinishedWithoutReport,
        EvaluationMemberPhase::Failed,
        EvaluationMemberPhase::Unverified,
    ] {
        let mut counts = EvaluationMemberCounts::default();
        counts.add(phase);
        let expected = match MemberFilter::of(phase) {
            MemberFilter::Running => EvaluationMemberCounts {
                running: 1,
                ..Default::default()
            },
            MemberFilter::Failed => EvaluationMemberCounts {
                failed: 1,
                ..Default::default()
            },
            MemberFilter::Unverified => EvaluationMemberCounts {
                unverified: 1,
                ..Default::default()
            },
            MemberFilter::Finished => EvaluationMemberCounts {
                finished: 1,
                ..Default::default()
            },
            MemberFilter::All => unreachable!("a phase is never counted under All"),
        };
        assert_eq!(counts, expected, "{phase:?}");
    }
}

// Given: a group that runs and is open, the list read before the group and then read again
//        while the group's own reread is out
// When: the answers come in either order
// Then: the row shows the newer read: the list's when it was begun after the detail, the detail's
//       when the detail was begun after the list
#[test]
fn a_row_follows_the_read_that_began_last() {
    // The session began again: the list is asked first, the open group after it, and the
    // group's answer comes first.
    let mut screen = screen_of(EvaluationFeature::manual(), None, WIDE);
    answer_first_list(
        &mut screen,
        vec![row_with("g-ok", EvaluationGroupPhase::Running)],
    );
    screen.get_by_label("g-ok: Running").click();
    let opened = gets(&asked(&mut screen));
    answer(
        &mut screen,
        opened[0].0,
        group_answer(
            &opened[0].1.operation_id,
            detail_of("g-ok", EvaluationGroupPhase::Finished, Vec::new()),
        ),
    );
    screen.state_mut().feature.reset();
    let again = asked(&mut screen);
    assert_eq!(again.len(), 2, "{again:?}");
    assert!(is_list(&again[0]), "the list is asked first");
    let reread = gets(&again[1..]);
    let Query::Evaluation(EvaluationQuery::ListEvaluations(list)) = query_of(&again[0]) else {
        unreachable!()
    };
    answer(
        &mut screen,
        reread[0].0,
        group_answer(
            &reread[0].1.operation_id,
            detail_of("g-ok", EvaluationGroupPhase::Finished, Vec::new()),
        ),
    );
    answer(
        &mut screen,
        again[0].tag,
        list_answer(
            &list.operation_id,
            vec![row_with("g-ok", EvaluationGroupPhase::Running)],
        ),
    );
    screen.get_by_label("g-ok: Finished");
    assert!(screen.query_by_label("g-ok: Running").is_none());
}

// Given: a running group open and read again, with the reread left waiting
// When: the list is read again and says the group finished, and then the late reread says
//       it still runs
// Then: the row says Finished: the list was begun after the reread, and nothing the screen
//       received was changed
#[test]
fn a_late_reread_does_not_cover_a_newer_list() {
    let (mut screen, tag, get) = live_group_a();
    come_back(&mut screen);
    let acts = asked(&mut screen);
    let Query::Evaluation(EvaluationQuery::ListEvaluations(list)) = query_of(&acts[0]) else {
        panic!("a list was expected");
    };
    let finished = row_with("g-a", EvaluationGroupPhase::Finished);
    answer(
        &mut screen,
        acts[0].tag,
        list_answer(&list.operation_id, vec![finished.clone()]),
    );
    screen.get_by_label("g-a: Finished");
    answer(&mut screen, tag, running_a(&get));
    screen.get_by_label("g-a: Finished");
    assert!(screen.query_by_label("g-a: Running").is_none());
    let feature = screen.state().feature.as_evaluation().unwrap();
    assert_eq!(feature.groups, vec![finished]);
}

// Given: the same, with the list saying the group became unusable or missing
// When: the late reread arrives, and then a reread begun after the list succeeds
// Then: the row tells the problem or the missing record and no counts, and the late reread does
//       not cover it; the reread begun later does, and the row is the group's again
#[test]
fn a_group_that_became_unusable_is_not_covered_by_an_older_detail() {
    for presence in [ArtifactPresence::Problem, ArtifactPresence::Missing] {
        let (mut screen, tag, get) = live_group_a();
        come_back(&mut screen);
        let acts = asked(&mut screen);
        let Query::Evaluation(EvaluationQuery::ListEvaluations(list)) = query_of(&acts[0]) else {
            panic!("a list was expected");
        };
        let received = row("g-a", presence);
        answer(
            &mut screen,
            acts[0].tag,
            list_answer(&list.operation_id, vec![received.clone()]),
        );
        let label = if presence == ArtifactPresence::Problem {
            "g-a: artifact problem"
        } else {
            "g-a: record missing"
        };
        screen.get_by_label(label);
        assert!(screen.query_by_label("2/5").is_none());
        answer(&mut screen, tag, running_a(&get));
        screen.get_by_label(label);
        let feature = screen.state().feature.as_evaluation().unwrap();
        assert_eq!(feature.groups, vec![received], "{presence:?}");

        // The detail on screen still runs, so it is read again, after the list.
        let later = gets(&asked(&mut screen));
        let [(tag, get)] = later.as_slice() else {
            panic!("one reread was expected, got {later:?}");
        };
        answer(&mut screen, *tag, running_a(get));
        screen.get_by_label("g-a: Running");
    }
}

// Given: a running group A open and read again, the reread waiting, and the row of group B
// When: B's row is pressed and the reread's answer arrives before the release, in frames of
//       one event each
// Then: the frame that takes the release asks for B once and not for A
#[test]
fn choosing_another_group_asks_for_it_once_even_when_a_reread_has_just_come_in() {
    let (mut screen, tag, get) = live_group_a();
    std::mem::take(&mut screen.state_mut().frame.actions);
    let at = screen.get_by_label("g-b: Finished").rect().center();
    screen.event(egui::Event::PointerMoved(at));
    screen.step();
    press(&mut screen, at, true);
    screen.state_mut().feature.reply(tag, running_a(&get));
    std::mem::take(&mut screen.state_mut().frame.actions);
    press(&mut screen, at, false);
    let acts = std::mem::take(&mut screen.state_mut().frame.actions);
    let read = gets(&acts);
    assert_eq!(read.len(), 1, "{acts:?}");
    assert_eq!(read[0].1.group.as_str(), "g-b");
}

// Given: the same, and A's row pressed instead
// When: the release comes after the reread's answer
// Then: the frame asks once, for A's own reread that was due, and nothing for the press
#[test]
fn pressing_the_open_group_asks_for_nothing_but_what_was_due() {
    let (mut screen, tag, get) = live_group_a();
    std::mem::take(&mut screen.state_mut().frame.actions);
    let at = screen.get_by_label("g-a: Running").rect().center();
    screen.event(egui::Event::PointerMoved(at));
    screen.step();
    press(&mut screen, at, true);
    screen.state_mut().feature.reply(tag, running_a(&get));
    std::mem::take(&mut screen.state_mut().frame.actions);
    press(&mut screen, at, false);
    let acts = std::mem::take(&mut screen.state_mut().frame.actions);
    let read = gets(&acts);
    assert!(acts.len() == 1 && read.len() == 1, "{acts:?}");
    assert_eq!(read[0].1.group.as_str(), "g-a");
}

// Given: a finished group with a thread open
// When: the group's row is pressed
// Then: the group's page comes back without being read again and without "Loading…"
#[test]
fn pressing_the_open_group_from_a_thread_goes_back_to_its_page() {
    let mut screen = screen_of(EvaluationFeature::manual(), None, WIDE);
    answer_first_list(
        &mut screen,
        vec![row_with("g-a", EvaluationGroupPhase::Finished)],
    );
    screen.get_by_label("g-a: Finished").click();
    let opened = gets(&asked(&mut screen));
    answer(
        &mut screen,
        opened[0].0,
        group_answer(
            &opened[0].1.operation_id,
            detail_of(
                "g-a",
                EvaluationGroupPhase::Finished,
                vec![member_in(
                    "m-a",
                    0,
                    "thr-a",
                    EvaluationMemberPhase::Finished,
                )],
            ),
        ),
    );
    screen.get_by_label("thr-a: Finished").click();
    asked(&mut screen);
    assert!(screen.query_by_label("thr-a: Finished").is_none());

    screen.get_by_label("g-a: Finished").click();
    let acts = asked(&mut screen);
    assert!(gets(&acts).is_empty(), "{acts:?}");
    screen.get_by_label("thr-a: Finished");
    assert!(screen.query_by_label("Loading…").is_none());
}

// Given: a group that runs and is read again, with the reread waiting, and the row of B
// When: B's row is pressed and B's read fails, and then A's reread answers for the first time
// Then: B's failure is shown and A's threads are not; A's late answer shows nothing
#[test]
fn an_answer_for_the_group_that_was_left_is_dropped_whatever_the_new_group_answers() {
    let (mut screen, tag, get) = live_group_a();
    screen.get_by_label("g-b: Finished").click();
    let opened = gets(&asked(&mut screen));
    let [(b_tag, _)] = opened.as_slice() else {
        panic!("one read of g-b was expected, got {opened:?}");
    };
    assert!(screen.query_by_label("thr-run: Running trials").is_none());
    answer(&mut screen, *b_tag, read_failed());
    screen.get_by_label("the core could not read it");
    assert!(screen.query_by_label("thr-run: Running trials").is_none());

    answer(&mut screen, tag, running_a(&get));
    assert!(screen.query_by_label("thr-run: Running trials").is_none());
    screen.get_by_label("the core could not read it");
    assert!(asked(&mut screen).is_empty());
}
