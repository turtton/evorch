//! The evaluation feature drawn headless: a group that is missing, one that is
//! unusable and one that is there are three different rows, a member's report is
//! present, missing or unavailable, the pages follow the legacy panel's breadcrumb,
//! and the screen only ever sends queries.
use super::*;
use crate::core_client::features::execution::tests::{Screen, answer, asked, query_of, screen};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use std::time::Duration;
use workbench_protocol::{
    ids::OperationId,
    management::EvaluationArtifactKind,
    namespaces::{
        diagnostics::{BoundedText, ReadOutcome},
        evaluation::{EvaluationList, EvaluationMemberSummary, EvaluationTrialCounts},
    },
    operation::{OperationState, OperationView},
    views::Page,
    wire::Revision,
};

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
    let mut screen = screen(Box::<EvaluationFeature>::default(), None);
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
    screen.get_by_label("g-ok").click();
    let group_ask = asked(&mut screen);
    let Query::Evaluation(EvaluationQuery::GetEvaluation(get)) = query_of(&group_ask[0]) else {
        panic!("a group was expected");
    };
    let get = get.clone();
    (screen, group_ask[0].tag, get)
}

#[test]
fn three_kinds_of_group_three_kinds_of_report_and_no_command() {
    let mut screen = screen(Box::<EvaluationFeature>::default(), None);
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
    screen.get_by_label("g-ok");
    screen.get_by_label("Finished");
    screen.get_by_label("2026-10-20 · 1 threads");
    screen.get_by_label("g-gone");
    screen.get_by_label("record missing");
    screen.get_by_label("g-bad");
    screen.get_by_label("Artifact problem: malformed");

    screen.get_by_label("g-ok").click();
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
    screen.get_by_label("Report");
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
    screen.get_by_label("Groups").click();
    screen.run();
    screen.get_by_label("2026-10-20 · 1 threads");
    assert!(screen.query_by_label("Groups").is_none());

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
    screen.get_by_label("2026-10-20 · 1 threads");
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
    screen.get_by_label("Report");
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
fn refresh_on_a_report_page_re_reads_the_group_and_the_report_and_stays() {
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

    screen.get_by_label("Refresh").click();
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
    // While both are in flight the page stays the member's, never the threads list.
    screen.get_by_label("Report");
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
    let mut screen = screen(Box::<EvaluationFeature>::default(), None);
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

pub(super) fn open_group(
    feature: EvaluationFeature,
    detail: EvaluationGroupDetail,
    named_threads: &[(&str, &str)],
) -> Harness<'static, Screen> {
    let mut screen = screen(Box::new(feature), None);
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
    screen.get_by_label("g-ok").click();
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
//       members; the page is live and has no Refresh; the chip narrows the cards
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
    assert!(screen.query_by_label("Refresh").is_none());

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
// Then: it is not read again and not live, and it keeps Refresh, which reads it again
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
    screen.get_by_label("Refresh").click();
    let again = asked(&mut screen);
    assert!(again.iter().any(|ask| matches!(
        query_of(ask),
        Query::Evaluation(EvaluationQuery::GetEvaluation(_))
    )));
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
