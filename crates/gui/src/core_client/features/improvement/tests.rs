//! The improvement feature drawn headless: the list, the settings switch, a
//! candidate's detail with its draft named by file only, and the dropping of an
//! answer for another project.
use super::*;
use crate::core_client::features::{
    FeatureError, FeatureRequest,
    execution::tests::{answer, command_of, query_of, screen},
};
use egui_kittest::kittest::{NodeT, Queryable};
use workbench_protocol::{
    ids::{OperationId, RunId},
    management::{DenialReason, ImprovementState},
    namespaces::{
        diagnostics::{BoundedText, ReadOutcome},
        improvement::{
            ImprovementList, ImprovementSeverity, ImprovementSource,
            submission::{
                IssuePreview, IssueReporting, ReportingMode, SubmissionState, SubmissionView,
            },
        },
    },
    operation::{OperationState, OperationView},
    views::Page,
    wire::Revision,
};

/// What the screen asked for, without the reads of the reporting settings and of `gh` that the
/// feature makes once per cause (they have their own tests). A read of `gh` is answered as a
/// signed-in `alice`, so a confirmation here can be sent.
fn asked(
    screen: &mut egui_kittest::Harness<'_, crate::core_client::features::execution::tests::Screen>,
) -> Vec<crate::core_client::features::FeatureAction> {
    use crate::core_client::features::execution::tests as shared;
    use workbench_protocol::namespaces::improvement::submission::{GhState, IssueReportingStatus};
    let mut kept = Vec::new();
    let mut batch = shared::asked(screen);
    while !batch.is_empty() {
        let mut answered = false;
        for action in batch.drain(..) {
            match &action.request {
                FeatureRequest::Query(Query::Improvement(ImprovementQuery::GetIssueReporting(
                    _,
                ))) => {
                    let status = IssueReportingStatus {
                        reporting: Some(IssueReporting {
                            mode: ReportingMode::Confirm,
                            repository: "github.com/owner/repo".into(),
                            settings_digest: "a".repeat(64),
                        }),
                        gh: GhState::SignedIn {
                            account: Some("alice".into()),
                        },
                    };
                    shared::answer(
                        screen,
                        action.tag,
                        FeatureReply::Query(Ok(QueryReply::Improvement(
                            ImprovementReply::IssueReporting(status),
                        ))),
                    );
                    answered = true;
                }
                FeatureRequest::Query(Query::Settings(
                    workbench_protocol::namespaces::settings::SettingsQuery::GetFeatureSettings {},
                )) => {}
                _ => kept.push(action),
            }
        }
        if answered {
            batch = std::mem::take(&mut screen.state_mut().frame.actions);
        }
    }
    kept
}

fn view(id: &OperationId, state: OperationState) -> OperationView {
    OperationView {
        operation_id: id.clone(),
        state,
        revision: Revision(1),
        result: None,
    }
}

fn summary(id: &str, status: ImprovementStatus) -> ImprovementSummary {
    ImprovementSummary {
        state: ImprovementState {
            id: ImprovementCandidateId::new(id).unwrap(),
            status,
            revision: Revision(1),
            actions: vec![],
        },
        source: ImprovementSource::Diagnostic,
        severity: ImprovementSeverity::Warning,
        code: "tool_failure".into(),
        title: format!("title of {id}"),
        occurrences: 3,
        last_seen_ms: 1,
    }
}

fn list_reply(id: &OperationId, enabled: bool, items: Vec<ImprovementSummary>) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Improvement(ImprovementReply::List(
        Box::new(ReadOutcome {
            operation: view(id, OperationState::Ready),
            data: Some(ImprovementList {
                enabled,
                candidates: Page {
                    items,
                    next_cursor: None,
                    snapshot_revision: Revision(1),
                },
            }),
        }),
    ))))
}

fn list_of(action: &crate::core_client::features::FeatureAction) -> ListImprovement {
    match query_of(action) {
        Query::Improvement(ImprovementQuery::ListImprovement(list)) => list.clone(),
        other => panic!("a list was expected, got {other:?}"),
    }
}

#[test]
fn candidates_the_switch_and_a_detail_follow_what_the_core_answered() {
    let mut screen = screen(Box::<ImprovementFeature>::default(), None);
    let first = asked(&mut screen);
    let list = list_of(&first[0]);
    answer(
        &mut screen,
        first[0].tag,
        list_reply(
            &list.operation_id,
            false,
            vec![summary("cand-a", ImprovementStatus::New)],
        ),
    );
    screen.get_by_label_contains(crate::panes::improvement_widgets::DISABLED);
    screen.get_by_label("cand-a");
    screen.get_by_label("new");
    screen.get_by_label("warning");
    screen.get_by_label("title of cand-a");
    screen.get_by_label_contains("Seen 3 times");
    screen.get_by_label("1 candidates");
    if std::env::var_os("EVORCH_CORE_CLIENT_CAPTURE").is_some() {
        screen.set_size(egui::vec2(900.0, 700.0));
        crate::theme::install(&screen.ctx);
        screen.run_steps(4);
        crate::core_client::features::execution::tests::capture(&mut screen, "problems-tab");
    }

    screen.get_by_label("cand-a").click();
    let detail = asked(&mut screen);
    let Query::Improvement(ImprovementQuery::GetImprovement(get)) = query_of(&detail[0]) else {
        panic!("a detail was expected");
    };
    assert_eq!(get.candidate.as_str(), "cand-a");
    answer(
        &mut screen,
        detail[0].tag,
        FeatureReply::Query(Ok(QueryReply::Improvement(ImprovementReply::Detail(
            Box::new(ReadOutcome {
                operation: view(&get.operation_id, OperationState::Ready),
                data: Some(ImprovementDetail {
                    issue_reporting: None,
                    summary: summary("cand-a", ImprovementStatus::New),
                    evidence: BoundedText {
                        text: "the tool exited 2".into(),
                        total_bytes: 17,
                        truncated: false,
                    },
                    draft_file: Some("cand-a.md".into()),
                    run: Some(RunId::new("run-first").unwrap()),
                    recent_runs: vec![
                        RunId::new("run-first").unwrap(),
                        RunId::new("run-last").unwrap(),
                    ],
                    created_ms: 1,
                    reopened_count: 2,
                }),
            }),
        )))),
    );
    screen.get_by_label("Draft: cand-a.md");
    screen.get_by_label("Reopened ×2");
    assert_eq!(screen.query_all_by_label("title of cand-a").count(), 2);
    // The evidence is folded, as in the legacy pane, with the runs behind it.
    assert!(screen.query_by_label("the tool exited 2").is_none());
    screen.get_by_label("Evidence").click();
    screen.run();
    screen.get_by_label("the tool exited 2");
    screen.get_by_label("Copy run ID");
    screen.get_by_label("Recent runs: run-first, run-last");
}

#[test]
fn an_answer_for_a_project_no_longer_shown_is_dropped_and_only_queries_are_sent() {
    let mut screen = screen(Box::<ImprovementFeature>::default(), None);
    let first = asked(&mut screen);
    let old = list_of(&first[0]);
    screen.state_mut().selection.project = Some(ProjectId::new("q").unwrap());
    let second = asked(&mut screen);
    assert_eq!(list_of(&second[0]).project.as_str(), "q");
    answer(
        &mut screen,
        first[0].tag,
        list_reply(
            &old.operation_id,
            true,
            vec![summary("stale", ImprovementStatus::New)],
        ),
    );
    assert!(screen.query_by_label_contains("stale").is_none());
}

type TestScreen =
    egui_kittest::Harness<'static, crate::core_client::features::execution::tests::Screen>;

fn screen_with_detail() -> TestScreen {
    screen_with_reporting(None)
}

fn screen_with_reporting(issue_reporting: Option<IssueReporting>) -> TestScreen {
    let mut screen = screen(Box::<ImprovementFeature>::default(), None);
    let first = asked(&mut screen);
    let list = list_of(&first[0]);
    answer(
        &mut screen,
        first[0].tag,
        list_reply(
            &list.operation_id,
            true,
            vec![
                summary("cand-a", ImprovementStatus::New),
                summary("cand-b", ImprovementStatus::New),
            ],
        ),
    );
    open_candidate(&mut screen, "cand-a", issue_reporting);
    screen
}

fn open_candidate(screen: &mut TestScreen, id: &str, issue_reporting: Option<IssueReporting>) {
    // With another candidate open the list is short: the row is scrolled into it first.
    screen.get_by_label(id).scroll_to_me();
    screen.run();
    screen.get_by_label(id).click();
    let detail = asked(screen);
    assert_eq!(detail.len(), 1);
    let Query::Improvement(ImprovementQuery::GetImprovement(get)) = query_of(&detail[0]) else {
        panic!("a detail was expected");
    };
    assert_eq!(get.candidate.as_str(), id);
    let reply = detail_reply(id, &get.operation_id, issue_reporting);
    answer(screen, detail[0].tag, reply);
}

fn detail_reply(
    id: &str,
    operation_id: &OperationId,
    issue_reporting: Option<IssueReporting>,
) -> FeatureReply {
    let mut item = summary(id, ImprovementStatus::New);
    item.state.revision = Revision(5);
    item.state.actions = vec![
        ActionAvailability {
            action: ImprovementAction::Triage,
            state: ActionState::Allowed,
        },
        ActionAvailability {
            action: ImprovementAction::Dismiss,
            state: ActionState::Denied {
                reason: DenialReason::AlreadyResolved,
            },
        },
    ];
    FeatureReply::Query(Ok(QueryReply::Improvement(ImprovementReply::Detail(
        Box::new(ReadOutcome {
            operation: view(operation_id, OperationState::Ready),
            data: Some(ImprovementDetail {
                issue_reporting,
                summary: item,
                evidence: BoundedText {
                    text: "evidence".into(),
                    total_bytes: 8,
                    truncated: false,
                },
                draft_file: None,
                run: None,
                recent_runs: vec![],
                created_ms: 1,
                reopened_count: 0,
            }),
        }),
    ))))
}

#[test]
fn a_triage_names_the_candidate_and_its_revision_only_and_shows_the_draft_by_file() {
    let mut screen = screen_with_detail();
    assert!(
        screen
            .get_by_label("Dismiss")
            .accesskit_node()
            .is_disabled()
    );
    screen.get_by_label("Create draft").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let Command::Improvement(ImprovementCommand::TriageImprovement(triage)) = command_of(&sent[0])
    else {
        panic!("a triage was expected");
    };
    assert_eq!(triage.subject.candidate.as_str(), "cand-a");
    assert_eq!(triage.subject.expected_revision, Revision(5));
    let id = triage.operation_id.clone();

    screen.state_mut().feature.event(&UiEvent::Improvement(
        ImprovementEvent::ImprovementUpdateCompleted {
            update: ImprovementUpdateView {
                operation: view(&id, OperationState::Ready),
                project: ProjectId::new("p").unwrap(),
                candidate: ImprovementCandidateId::new("cand-a").unwrap(),
                action: ImprovementAction::Triage,
                revision: Some(Revision(6)),
                changed: Some(true),
                draft_file: Some("cand-a-draft.md".into()),
                denial: None,
                message: None,
            },
        },
    ));
    let again = asked(&mut screen);
    screen.get_by_label_contains("Draft: cand-a-draft.md (nothing is sent).");
    assert!(
        again
            .iter()
            .all(|action| matches!(action.request, FeatureRequest::Query(_))),
        "the candidate is read again; nothing is resent"
    );
}

#[test]
fn an_update_of_unknown_outcome_is_asked_for_and_never_counted_as_done() {
    let mut screen = screen_with_detail();
    screen.get_by_label("Create draft").click();
    let sent = asked(&mut screen);
    let Command::Improvement(ImprovementCommand::TriageImprovement(triage)) = command_of(&sent[0])
    else {
        panic!("a triage was expected");
    };
    let id = triage.operation_id.clone();
    answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Err(FeatureError::outcome_unknown("connection lost"))),
    );
    let check = asked(&mut screen);
    assert_eq!(check.len(), 1);
    let Query::Improvement(ImprovementQuery::GetImprovementUpdate(target)) = query_of(&check[0])
    else {
        panic!("the update was to be asked for");
    };
    assert_eq!(target.operation_id, id);
    answer(
        &mut screen,
        check[0].tag,
        FeatureReply::Query(Err(
            FeatureError::new("no such operation").with_code(ErrorCode::NotFound)
        )),
    );
    screen.get_by_label_contains("not counted as done");
    assert!(screen.query_by_label_contains("Draft:").is_none());
}

#[test]
fn the_candidate_status_filter_asks_for_that_status_only() {
    let mut screen = screen(Box::<ImprovementFeature>::default(), None);
    let first = list_of(&asked(&mut screen)[0]);
    assert_eq!(first.status, None);
    screen.get_by_label("Candidate status").click();
    screen.run();
    screen.get_by_label("dismissed").click();
    let next = asked(&mut screen);
    assert_eq!(next.len(), 1);
    let next = list_of(&next[0]);
    assert_eq!(next.status, Some(ImprovementStatus::Dismissed));
    assert_ne!(next.operation_id, first.operation_id);
}

#[test]
fn no_refresh_button_is_drawn_and_showing_the_candidates_again_reads_them_once() {
    let mut screen = screen_with_detail();
    assert!(screen.query_by_label("Refresh").is_none());
    for _ in 0..3 {
        assert!(
            asked(&mut screen).is_empty(),
            "no read while they stay shown"
        );
    }
    screen.state_mut().visible = false;
    assert!(
        asked(&mut screen).is_empty(),
        "no read while they are hidden"
    );
    screen.state_mut().visible = true;
    let asks = asked(&mut screen);
    assert_eq!(asks.len(), 2, "the list and the open candidate, once each");
    assert!(matches!(
        query_of(&asks[0]),
        Query::Improvement(ImprovementQuery::ListImprovement(_))
    ));
    assert!(matches!(
        query_of(&asks[1]),
        Query::Improvement(ImprovementQuery::GetImprovement(_))
    ));
    assert!(asked(&mut screen).is_empty());
}

#[test]
fn a_failed_list_and_a_failed_detail_each_offer_their_own_retry() {
    let mut screen = screen(Box::<ImprovementFeature>::default(), None);
    let first = asked(&mut screen);
    let list = list_of(&first[0]);
    answer(
        &mut screen,
        first[0].tag,
        FeatureReply::Query(Err(FeatureError::new("the core went away"))),
    );
    screen.get_by_label("Retry list").click();
    let retry = asked(&mut screen);
    assert_eq!(retry.len(), 1, "one click, one read");
    let retried = list_of(&retry[0]);
    assert_ne!(retried.operation_id, list.operation_id);
    answer(
        &mut screen,
        retry[0].tag,
        list_reply(
            &retried.operation_id,
            true,
            vec![summary("cand-a", ImprovementStatus::New)],
        ),
    );
    assert!(screen.query_by_label("Retry list").is_none());

    screen.get_by_label("cand-a").click();
    let detail = asked(&mut screen);
    answer(
        &mut screen,
        detail[0].tag,
        FeatureReply::Query(Err(FeatureError::new("no detail"))),
    );
    assert!(screen.query_by_label("Retry list").is_none());
    screen.get_by_label("Retry detail").click();
    let again = asked(&mut screen);
    assert_eq!(again.len(), 1);
    assert!(matches!(
        query_of(&again[0]),
        Query::Improvement(ImprovementQuery::GetImprovement(_))
    ));
}

#[test]
fn a_failed_further_page_is_retried_from_the_first_page_and_the_detail_retry_recovers() {
    let mut screen = screen(Box::<ImprovementFeature>::default(), None);
    let first = asked(&mut screen);
    let list = list_of(&first[0]);
    answer(
        &mut screen,
        first[0].tag,
        FeatureReply::Query(Ok(QueryReply::Improvement(ImprovementReply::List(
            Box::new(ReadOutcome {
                operation: view(&list.operation_id, OperationState::Ready),
                data: Some(ImprovementList {
                    enabled: true,
                    candidates: Page {
                        items: vec![summary("cand-a", ImprovementStatus::New)],
                        next_cursor: Some(PageCursor::new("page-2").unwrap()),
                        snapshot_revision: Revision(1),
                    },
                }),
            }),
        )))),
    );
    let more = asked(&mut screen);
    assert!(matches!(
        query_of(&more[0]),
        Query::Improvement(ImprovementQuery::ListImprovement(ListImprovement {
            page: PageRequest {
                cursor: Some(_),
                ..
            },
            ..
        }))
    ));
    answer(
        &mut screen,
        more[0].tag,
        FeatureReply::Query(Err(FeatureError::new("the core went away"))),
    );
    screen.get_by_label("Retry list").click();
    let retry = asked(&mut screen);
    assert_eq!(retry.len(), 1);
    let retried = list_of(&retry[0]);
    assert!(matches!(
        query_of(&retry[0]),
        Query::Improvement(ImprovementQuery::ListImprovement(ListImprovement {
            page: PageRequest { cursor: None, .. },
            ..
        }))
    ));
    assert_ne!(retried.operation_id, list.operation_id);
    answer(
        &mut screen,
        retry[0].tag,
        list_reply(
            &retried.operation_id,
            true,
            vec![summary("cand-b", ImprovementStatus::New)],
        ),
    );
    screen.get_by_label("cand-b");
    assert!(screen.query_by_label("cand-a").is_none());
    assert!(screen.query_by_label("Retry list").is_none());

    screen.get_by_label("cand-b").click();
    let detail = asked(&mut screen);
    answer(
        &mut screen,
        detail[0].tag,
        FeatureReply::Query(Err(FeatureError::new("no detail"))),
    );
    screen.get_by_label("Retry detail").click();
    let again = asked(&mut screen);
    let Query::Improvement(ImprovementQuery::GetImprovement(get)) = query_of(&again[0]) else {
        panic!("a detail was expected");
    };
    let get = get.clone();
    answer(
        &mut screen,
        again[0].tag,
        FeatureReply::Query(Ok(QueryReply::Improvement(ImprovementReply::Detail(
            Box::new(ReadOutcome {
                operation: view(&get.operation_id, OperationState::Ready),
                data: Some(ImprovementDetail {
                    issue_reporting: None,
                    summary: summary("cand-b", ImprovementStatus::New),
                    evidence: BoundedText {
                        text: "evidence".into(),
                        total_bytes: 8,
                        truncated: false,
                    },
                    draft_file: Some("cand-b.md".into()),
                    run: None,
                    recent_runs: vec![],
                    created_ms: 1,
                    reopened_count: 0,
                }),
            }),
        )))),
    );
    screen.get_by_label("Draft: cand-b.md");
    assert!(screen.query_by_label("Retry detail").is_none());
}

#[test]
fn a_time_past_what_chrono_holds_reads_as_unknown_and_an_ordinary_one_as_legacy() {
    use std::time::Duration;
    use web_time::UNIX_EPOCH;
    let now = UNIX_EPOCH + Duration::from_secs(951_827_696 + 3_742);
    assert_eq!(
        when_ms(951_827_696_000, now, "Unknown creation time"),
        ("1h 2m ago".into(), "2000-02-29 12:34 UTC".into())
    );
    for ms in [8_300_000_000_000_000, i64::MAX as u64, u64::MAX] {
        assert_eq!(
            when_ms(ms, now, "Unknown creation time"),
            ("unknown time".into(), "Unknown creation time".into())
        );
    }
}

#[test]
fn issue_submission_cancel_and_disconnect_do_not_send_and_confirm_quotes_server_digest() {
    use workbench_protocol::commands::CommandReply;

    let mut screen = screen_with_reporting(Some(IssueReporting {
        mode: ReportingMode::Confirm,
        repository: "github.com/owner/repo".into(),
        settings_digest: "a".repeat(64),
    }));
    assert!(asked(&mut screen).is_empty());
    screen.get_by_label("Report to GitHub…").click();
    let sent = asked(&mut screen);
    let Command::Improvement(ImprovementCommand::ReportImprovement(report)) = command_of(&sent[0])
    else {
        panic!("expected report")
    };
    assert_eq!(report.expected_revision.0, 5);
    assert_eq!(report.expected_settings, "a".repeat(64));
    let draft_ref = report.operation_id.clone();
    let preview = IssuePreview {
        repository: "github.com/owner/repo".into(),
        title: "[evorch] Preview title".into(),
        body: "Unverified observation\n\nExact full body\n".into(),
        digest: "b".repeat(64),
    };
    answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Improvement(
            ImprovementResult::Submission(SubmissionView {
                resolution: None,
                draft_ref: draft_ref.clone(),
                state: Some(SubmissionState::AwaitingConfirmation {
                    preview: preview.clone(),
                }),
            }),
        )))),
    );
    screen.get_by_label("To: github.com/owner/repo");
    screen.get_by_label("[evorch] Preview title");
    crate::core_client::features::execution::tests::capture(&mut screen, "issue-confirm");
    crate::theme::widgets::assert_standard_modal(screen.output(), screen.ctx.content_rect());
    screen.get_by_label("Cancel").click();
    assert!(asked(&mut screen).is_empty());
    assert!(screen.query_by_label("Send this content").is_none());
    screen.get_by_label("Review GitHub report").click();
    assert!(asked(&mut screen).is_empty());
    screen.get_by_label("Send this content").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let Command::Improvement(ImprovementCommand::ConfirmIssueSubmission(confirm)) =
        command_of(&sent[0])
    else {
        panic!("expected confirm")
    };
    assert_eq!(confirm.draft_ref, draft_ref);
    assert_eq!(confirm.expected_digest, preview.digest);
    answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Err(FeatureError::outcome_unknown("connection lost"))),
    );
    let check = asked(&mut screen);
    assert_eq!(check.len(), 1);
    let Query::Improvement(ImprovementQuery::GetIssueSubmission(get)) = query_of(&check[0]) else {
        panic!("status lookup")
    };
    assert_eq!(get.draft_ref, draft_ref);
    assert_eq!(get.project, confirm.project);
    assert!(screen.query_by_label("Send this content").is_none());
}

#[test]
fn issue_submission_late_reply_only_updates_its_original_candidate_and_draft() {
    use workbench_protocol::commands::CommandReply;
    let settings = IssueReporting {
        mode: ReportingMode::Confirm,
        repository: "github.com/owner/repo".into(),
        settings_digest: "a".repeat(64),
    };
    let mut screen = screen_with_reporting(Some(settings.clone()));
    let start = |screen: &mut TestScreen, candidate: &str| {
        screen.get_by_label("Report to GitHub…").click();
        let sent = asked(screen);
        assert_eq!(sent.len(), 1);
        let Command::Improvement(ImprovementCommand::ReportImprovement(report)) =
            command_of(&sent[0])
        else {
            panic!("expected report")
        };
        assert_eq!(report.candidate.as_str(), candidate);
        (sent[0].tag, report.operation_id.clone())
    };
    let preview = |draft_ref, title: &str| {
        FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Improvement(
            ImprovementResult::Submission(SubmissionView {
                resolution: None,
                draft_ref,
                state: Some(SubmissionState::AwaitingConfirmation {
                    preview: IssuePreview {
                        repository: settings.repository.clone(),
                        title: title.into(),
                        body: title.into(),
                        digest: "b".repeat(64),
                    },
                }),
            }),
        ))))
    };
    let (a_tag, a_ref) = start(&mut screen, "cand-a");
    screen.get_by_label("Preparing GitHub report…");

    open_candidate(&mut screen, "cand-b", Some(settings.clone()));
    assert!(screen.query_by_label("Preparing GitHub report…").is_none());
    let (b_tag, _) = start(&mut screen, "cand-b");
    answer(&mut screen, a_tag, preview(a_ref.clone(), "A's preview"));
    screen.get_by_label("Preparing GitHub report…");
    assert!(screen.query_by_label("Review GitHub report").is_none());
    assert!(screen.query_by_label("Send this content").is_none());

    answer(&mut screen, b_tag, preview(a_ref, "Wrong draft"));
    screen.get_by_label("Preparing GitHub report…");
    assert!(screen.query_by_label("Send this content").is_none());

    open_candidate(&mut screen, "cand-a", Some(settings.clone()));
    assert!(screen.query_by_label("Send this content").is_none());
    screen.get_by_label("Review GitHub report").click();
    screen.run();
    screen.get_by_label("A's preview");
    assert!(asked(&mut screen).is_empty());

    screen.state_mut().selection.project = Some(ProjectId::new("q").unwrap());
    let requests = asked(&mut screen);
    assert_eq!(requests.len(), 1);
    let list = list_of(&requests[0]);
    assert_eq!(list.project.as_str(), "q");
    answer(
        &mut screen,
        requests[0].tag,
        list_reply(
            &list.operation_id,
            true,
            vec![summary("cand-a", ImprovementStatus::New)],
        ),
    );
    open_candidate(&mut screen, "cand-a", Some(settings));
    assert!(screen.query_by_label("Review GitHub report").is_none());
    assert!(screen.query_by_label("Send this content").is_none());
    assert!(asked(&mut screen).is_empty());
}

#[test]
fn issue_submission_auto_is_reported_like_confirm_and_never_without_a_review() {
    let mut screen = screen_with_reporting(Some(IssueReporting {
        mode: ReportingMode::Auto,
        repository: "github.com/owner/repo".into(),
        settings_digest: "a".repeat(64),
    }));
    assert!(asked(&mut screen).is_empty());
    assert!(
        screen
            .query_by_label_contains("without confirmation")
            .is_none()
    );
    screen.get_by_label("Report to GitHub…").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    assert!(matches!(
        command_of(&sent[0]),
        Command::Improvement(ImprovementCommand::ReportImprovement(_))
    ));
    assert!(screen.query_by_label("Send this content").is_none());
}

#[test]
fn issue_submission_resolution_requires_a_fresh_explicit_choice_and_reconnect_only_checks() {
    use egui::accesskit::Role;
    use workbench_protocol::{
        commands::CommandReply,
        namespaces::improvement::submission::{ResolutionDecision, ResolutionTarget},
    };

    let settings = IssueReporting {
        mode: ReportingMode::Confirm,
        repository: "github.com/changed/repo".into(),
        settings_digest: "a".repeat(64),
    };
    let mut screen = screen_with_reporting(Some(settings.clone()));
    screen.get_by_label("Report to GitHub…").click();
    let requests = asked(&mut screen);
    let Command::Improvement(ImprovementCommand::ReportImprovement(report)) =
        command_of(&requests[0])
    else {
        panic!("expected report");
    };
    let draft_ref = report.operation_id.clone();
    let target_view = |attempt: &str| SubmissionView {
        draft_ref: draft_ref.clone(),
        state: Some(SubmissionState::NeedsAttention {
            message: "Uncertain".into(),
        }),
        resolution: Some(ResolutionTarget {
            attempt_id: OperationId::new(attempt).unwrap(),
            repository: "github.com/original/repo".into(),
        }),
    };
    answer(
        &mut screen,
        requests[0].tag,
        FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Improvement(
            ImprovementResult::Submission(target_view("first-attempt")),
        )))),
    );
    assert!(asked(&mut screen).is_empty());
    screen.get_by_label("Resolve GitHub submission…").click();
    screen.run();
    screen.get_by_label("Original destination: github.com/original/repo");
    crate::core_client::features::execution::tests::capture(&mut screen, "issue-resolution");
    crate::theme::widgets::assert_standard_modal(screen.output(), screen.ctx.content_rect());
    let input = screen.get_by_role(Role::TextInput);
    input.click();
    input.type_text("https://github.com/original/repo/issues/123");
    screen.run();
    screen.get_by_label("Cancel").click();
    assert!(asked(&mut screen).is_empty());
    assert!(screen.query_by_label("Confirmed not created").is_none());

    screen.get_by_label("Check report status").click();
    let status = asked(&mut screen);
    assert_eq!(status.len(), 1);
    assert!(matches!(
        query_of(&status[0]),
        Query::Improvement(ImprovementQuery::GetIssueSubmission(_))
    ));
    open_candidate(&mut screen, "cand-b", Some(settings.clone()));
    answer(
        &mut screen,
        status[0].tag,
        FeatureReply::Query(Ok(QueryReply::Improvement(ImprovementReply::Submission(
            target_view("current-attempt"),
        )))),
    );
    assert!(
        screen
            .query_by_label("Resolve GitHub submission…")
            .is_none()
    );
    assert!(asked(&mut screen).is_empty());
    open_candidate(&mut screen, "cand-a", Some(settings));
    screen.get_by_label("Resolve GitHub submission…").click();
    screen.run();
    assert!(asked(&mut screen).is_empty());
    screen.get_by_label("Confirmed not created").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let Command::Improvement(ImprovementCommand::ResolveIssueSubmission(resolve)) =
        command_of(&sent[0])
    else {
        panic!("expected resolve only");
    };
    assert_eq!(resolve.project, report.project);
    assert_eq!(resolve.draft_ref, draft_ref);
    assert_eq!(resolve.expected_attempt_id.as_str(), "current-attempt");
    assert_eq!(resolve.decision, ResolutionDecision::NotCreated);
    answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Err(FeatureError::outcome_unknown("connection lost"))),
    );
    let requests = asked(&mut screen);
    assert_eq!(requests.len(), 1);
    let Query::Improvement(ImprovementQuery::GetIssueSubmission(get)) = query_of(&requests[0])
    else {
        panic!("expected scoped status only");
    };
    assert_eq!(get.draft_ref, draft_ref);
    answer(
        &mut screen,
        requests[0].tag,
        FeatureReply::Query(Ok(QueryReply::Improvement(ImprovementReply::Submission(
            SubmissionView {
                draft_ref,
                state: Some(SubmissionState::Stale),
                resolution: None,
            },
        )))),
    );
    screen.get_by_label("This report preview has expired or changed. Review the candidate and create a new preview.");
    for req in asked(&mut screen) {
        assert!(matches!(req.request, FeatureRequest::Query(_)));
    }
}

// Given: a long list of candidates in a pane that fills its tab, none opened
// When: one is clicked and its detail arrives
// Then: the detail starts inside the pane at once, with no scrolling, and the list gave up
//       only the height the detail takes
#[test]
fn an_opened_candidate_is_in_view_in_a_pane_without_scrolling() {
    let mut screen = screen(Box::<ImprovementFeature>::default(), None);
    screen.state_mut().in_pane = true;
    let first = asked(&mut screen);
    let list = list_of(&first[0]);
    answer(
        &mut screen,
        first[0].tag,
        list_reply(
            &list.operation_id,
            true,
            (0..30)
                .map(|n| summary(&format!("cand-{n:02}"), ImprovementStatus::New))
                .collect(),
        ),
    );
    screen.run();
    crate::core_client::features::execution::tests::capture(&mut screen, "improvement-list");
    open_candidate(&mut screen, "cand-00", None);
    screen.run();
    crate::core_client::features::execution::tests::capture(&mut screen, "improvement-detail");
    let action = screen.get_by_label("Create draft").rect();
    assert!(
        action.top() >= 0.0 && action.bottom() <= 600.0,
        "the detail is in the pane: {action:?}"
    );
}

// Given: a pane too short to show a candidate's detail beside the list, the detail opened
// When: the window is scrolled back up and the same candidate is selected again
// Then: its detail is scrolled into view again, by that selection and not by the candidate's id
#[test]
fn selecting_the_same_candidate_again_scrolls_to_its_detail() {
    let mut screen = screen(Box::<ImprovementFeature>::default(), None);
    screen.state_mut().in_pane = true;
    screen.set_size(egui::vec2(800.0, 120.0));
    let first = asked(&mut screen);
    let list = list_of(&first[0]);
    answer(
        &mut screen,
        first[0].tag,
        list_reply(
            &list.operation_id,
            true,
            (0..30)
                .map(|n| summary(&format!("cand-{n:02}"), ImprovementStatus::New))
                .collect(),
        ),
    );
    screen.run();
    for _ in 0..2 {
        let unscrolled = screen
            .get_all_by_label("cand-00")
            .next()
            .unwrap()
            .rect()
            .top();
        screen.get_all_by_label("cand-00").next().unwrap().click();
        let detail = asked(&mut screen);
        let Query::Improvement(ImprovementQuery::GetImprovement(get)) = query_of(&detail[0]) else {
            panic!("a detail was expected");
        };
        let mut item = summary("cand-00", ImprovementStatus::New);
        item.state.revision = Revision(5);
        answer(
            &mut screen,
            detail[0].tag,
            FeatureReply::Query(Ok(QueryReply::Improvement(ImprovementReply::Detail(
                Box::new(ReadOutcome {
                    operation: view(&get.operation_id, OperationState::Ready),
                    data: Some(ImprovementDetail {
                        issue_reporting: None,
                        summary: item,
                        evidence: BoundedText {
                            text: "evidence".into(),
                            total_bytes: 8,
                            truncated: false,
                        },
                        draft_file: None,
                        run: None,
                        recent_runs: vec![],
                        created_ms: 1,
                        reopened_count: 0,
                    }),
                }),
            )))),
        );
        screen.run_steps(4);
        let scrolled = screen
            .get_all_by_label("cand-00")
            .next()
            .unwrap()
            .rect()
            .top();
        assert!(
            scrolled < unscrolled - 1.0,
            "the selection scrolled the detail into view: {unscrolled} -> {scrolled}"
        );
        screen.hover_at(egui::pos2(100.0, 60.0));
        screen.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, 5000.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        });
        screen.run_steps(4);
    }
}

// Given: a window far narrower than the confirmation's 720-point cap
// When: a report preview is shown
// Then: the buttons, the title and the scrolled body stay inside the window, and Esc is not a send
#[test]
fn the_issue_confirmation_stays_inside_a_narrow_window() {
    use workbench_protocol::commands::CommandReply;

    let mut screen = screen_with_reporting(Some(IssueReporting {
        mode: ReportingMode::Confirm,
        repository: "github.com/owner/repo".into(),
        settings_digest: "a".repeat(64),
    }));
    let narrow = egui::vec2(300.0, 480.0);
    screen.set_size(narrow);
    screen.get_by_label("Report to GitHub…").click();
    let sent = asked(&mut screen);
    let Command::Improvement(ImprovementCommand::ReportImprovement(report)) = command_of(&sent[0])
    else {
        panic!("expected report")
    };
    let draft_ref = report.operation_id.clone();
    answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Improvement(
            ImprovementResult::Submission(SubmissionView {
                resolution: None,
                draft_ref,
                state: Some(SubmissionState::AwaitingConfirmation {
                    preview: IssuePreview {
                        repository: "github.com/owner/repo".into(),
                        title: "[evorch] Preview title".into(),
                        body: "line\n".repeat(200),
                        digest: "b".repeat(64),
                    },
                }),
            }),
        )))),
    );
    screen.run();
    let window = egui::Rect::from_min_size(egui::Pos2::ZERO, narrow);
    crate::core_client::features::execution::tests::capture(&mut screen, "issue-confirm-narrow");
    crate::theme::widgets::assert_standard_modal(screen.output(), window);
    for label in ["Cancel", "Send this content"] {
        let rect = screen.get_by_label(label).rect();
        assert!(window.contains_rect(rect), "{label} {rect:?} is outside");
    }
    screen.key_press(egui::Key::Escape);
    screen.run();
    assert!(screen.query_by_label("Send this content").is_none());
    assert!(asked(&mut screen).is_empty(), "Esc must not send");
}

// Given: the first page of the candidates, which has more pages, and a replacement of the cut
//        under way when the end of the list comes into view
// When: the frames run during the replacement, then after the install
// Then: nothing is asked and no failure is shown meanwhile; the next page is asked once, from the
//       cursor of the first page, after the install
#[test]
fn the_next_page_waits_for_the_install_and_is_asked_once_after_it() {
    let mut screen = screen(Box::<ImprovementFeature>::default(), None);
    let first = asked(&mut screen);
    let list = list_of(&first[0]);
    screen.state_mut().reads_held = true;
    answer(
        &mut screen,
        first[0].tag,
        FeatureReply::Query(Ok(QueryReply::Improvement(ImprovementReply::List(
            Box::new(ReadOutcome {
                operation: view(&list.operation_id, OperationState::Ready),
                data: Some(ImprovementList {
                    enabled: true,
                    candidates: Page {
                        items: vec![summary("cand-a", ImprovementStatus::New)],
                        next_cursor: Some(PageCursor::new("page-2").unwrap()),
                        snapshot_revision: Revision(1),
                    },
                }),
            }),
        )))),
    );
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
        Query::Improvement(ImprovementQuery::ListImprovement(ListImprovement {
            page: PageRequest {
                cursor: Some(_),
                ..
            },
            ..
        }))
    ));
    assert!(asked(&mut screen).is_empty(), "asked twice");
}

#[test]
fn the_problems_tab_is_named_so_and_no_longer_holds_the_instruction_review() {
    let mut screen = screen(Box::<ImprovementFeature>::default(), None);
    assert_eq!(screen.state().feature.title(), "Problems");
    let _ = asked(&mut screen);
    assert!(screen.query_by_label("Instructions and memory").is_none());
}

#[test]
fn a_candidate_says_before_the_click_why_it_cannot_be_reported() {
    use crate::core_client::features::execution::tests as shared;
    use egui_kittest::kittest::NodeT;
    use workbench_protocol::namespaces::improvement::submission::{GhState, IssueReportingStatus};
    let settings = IssueReporting {
        mode: ReportingMode::Confirm,
        repository: "github.com/owner/repo".into(),
        settings_digest: "a".repeat(64),
    };

    // Collection is off: reporting a candidate needs it, and the band offers to turn it on.
    let mut screen = screen(Box::<ImprovementFeature>::default(), None);
    let first = asked(&mut screen);
    let list = list_of(&first[0]);
    answer(
        &mut screen,
        first[0].tag,
        list_reply(
            &list.operation_id,
            false,
            vec![summary("cand-a", ImprovementStatus::New)],
        ),
    );
    open_candidate(&mut screen, "cand-a", Some(settings.clone()));
    screen.get_by_label("Turn on automatic collection to report candidates.");
    assert!(
        screen
            .get_by_label("Report to GitHub…")
            .accesskit_node()
            .is_disabled()
    );

    // Collection is on and gh is missing: the same, with what to do about gh.
    let mut screen = screen_with_reporting(Some(settings));
    screen.state_mut().feature.event(&UiEvent::Improvement(
        ImprovementEvent::IssueReportingChanged {},
    ));
    let read = shared::asked(&mut screen)
        .into_iter()
        .find(|action| {
            matches!(
                &action.request,
                FeatureRequest::Query(Query::Improvement(ImprovementQuery::GetIssueReporting(_)))
            )
        })
        .expect("an event is read once");
    answer(
        &mut screen,
        read.tag,
        FeatureReply::Query(Ok(QueryReply::Improvement(
            ImprovementReply::IssueReporting(IssueReportingStatus {
                reporting: Some(IssueReporting {
                    mode: ReportingMode::Confirm,
                    repository: "github.com/owner/repo".into(),
                    settings_digest: "a".repeat(64),
                }),
                gh: GhState::Missing,
            }),
        ))),
    );
    assert!(
        screen
            .get_all_by_label_contains("https://cli.github.com")
            .count()
            > 0
    );
    screen.get_by_label("Check again");
    assert!(
        screen
            .get_by_label("Report to GitHub…")
            .accesskit_node()
            .is_disabled()
    );
}

#[test]
fn turning_reporting_on_from_a_candidate_reads_the_selected_candidate_again() {
    use crate::core_client::features::FeatureAction;
    use crate::core_client::features::execution::tests as shared;
    use workbench_protocol::namespaces::{
        improvement::submission::ReportingMode, settings::SettingsQuery,
    };

    /// Answers a read of the status or of the settings; false for anything else.
    fn reply_to_read(screen: &mut TestScreen, action: &FeatureAction, mode: ReportingMode) -> bool {
        let reply = match &action.request {
            FeatureRequest::Query(Query::Improvement(ImprovementQuery::GetIssueReporting(_))) => {
                report_tests::status(mode, report_tests::alice())
            }
            FeatureRequest::Query(Query::Settings(SettingsQuery::GetFeatureSettings {})) => {
                report_tests::features(true, true, false)
            }
            _ => return false,
        };
        shared::answer(screen, action.tag, reply);
        true
    }

    /// Answers the reads until none is left; returns the other actions.
    fn settle(screen: &mut TestScreen, mode: ReportingMode) -> Vec<FeatureAction> {
        let mut rest = Vec::new();
        loop {
            let mut read = false;
            for action in shared::asked(screen) {
                if reply_to_read(screen, &action, mode) {
                    read = true;
                } else {
                    rest.push(action);
                }
            }
            if !read {
                return rest;
            }
        }
    }

    let off = IssueReporting {
        mode: ReportingMode::Disabled,
        repository: "github.com/owner/repo".into(),
        settings_digest: "a".repeat(64),
    };
    let mut screen = screen(Box::<ImprovementFeature>::default(), None);
    let first = shared::asked(&mut screen);
    let list = first
        .iter()
        .find_map(|action| match &action.request {
            FeatureRequest::Query(Query::Improvement(ImprovementQuery::ListImprovement(list))) => {
                Some((action.tag, list.clone()))
            }
            _ => None,
        })
        .expect("the list is read");
    for action in first.iter().filter(|action| action.tag != list.0) {
        reply_to_read(&mut screen, action, ReportingMode::Disabled);
    }
    answer(
        &mut screen,
        list.0,
        list_reply(
            &list.1.operation_id,
            true,
            vec![summary("cand-a", ImprovementStatus::New)],
        ),
    );
    open_candidate(&mut screen, "cand-a", Some(off));
    screen.state_mut().feature.event(&UiEvent::Improvement(
        ImprovementEvent::IssueReportingChanged {},
    ));
    settle(&mut screen, ReportingMode::Disabled);
    assert!(screen.get_all_by_label("GitHub reporting is off.").count() > 0);
    screen.get_by_label("Turn on…").click();
    settle(&mut screen, ReportingMode::Disabled);
    screen.get_by_label("Turn on").click();
    let sent = shared::asked(&mut screen);
    let (operation, _, _) = report_tests::save_of(&sent);
    screen
        .state_mut()
        .feature
        .event(&report_tests::saved(&operation));

    // The candidate quoted the old settings: it is read again, and a report quotes the new ones.
    let mut rest = settle(&mut screen, ReportingMode::Confirm);
    let get = rest
        .iter()
        .find_map(|action| match &action.request {
            FeatureRequest::Query(Query::Improvement(ImprovementQuery::GetImprovement(get))) => {
                Some((action.tag, get.operation_id.clone()))
            }
            _ => None,
        })
        .expect("the selected candidate is read again");
    rest.clear();
    let on = IssueReporting {
        mode: ReportingMode::Confirm,
        repository: "github.com/owner/repo".into(),
        settings_digest: "b".repeat(64),
    };
    answer(&mut screen, get.0, detail_reply("cand-a", &get.1, Some(on)));
    settle(&mut screen, ReportingMode::Confirm);
    screen.get_by_label("Report to GitHub…").click();
    let sent = shared::asked(&mut screen);
    let report = sent
        .iter()
        .find_map(|action| match command_of(action) {
            Command::Improvement(ImprovementCommand::ReportImprovement(report)) => {
                Some(report.clone())
            }
            _ => None,
        })
        .expect("the candidate is reported without selecting it again");
    assert_eq!(report.expected_settings, "b".repeat(64));
}
