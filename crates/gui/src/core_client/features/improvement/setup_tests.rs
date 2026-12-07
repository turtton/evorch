//! A setup report drawn headless with the Improvement tab out of sight, no
//! candidate and an ordinary project selected: one click is one prepare, the
//! person's send click is one confirm, and everything else only asks status.
use super::*;
use crate::core_client::cache::Cache;
use crate::core_client::features::{
    FeatureAction, FeatureContext, FeatureError, FeatureFrame, FeatureView, Selection, Visibility,
    data::DataInbox,
    execution::tests::{Screen, answer, asked, command_of, query_of},
};
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};
use workbench_protocol::{
    commands::CommandReply,
    ids::ThreadId,
    namespaces::improvement::submission::{IssuePreview, SubmissionState, SubmissionView},
};

fn hidden_screen() -> Harness<'static, Screen> {
    let state = Screen {
        feature: Box::<ImprovementFeature>::default(),
        selection: Selection {
            project: Some(ProjectId::new("ordinary").unwrap()),
            thread: Some(ThreadId::new("t").unwrap()),
        },
        cache: Cache::default(),
        frame: FeatureFrame::default(),
        visible: false,
        in_pane: false,
        reads_held: false,
    };
    Harness::new_ui_state(
        |ui, screen: &mut Screen| {
            let view = FeatureView {
                reads_held: false,
                connected: true,
                capabilities: &[Capability::Queries, Capability::Commands],
                cache: &screen.cache,
                selection: &screen.selection,
            };
            let mut ctx = FeatureContext {
                data: &mut DataInbox::default(),
                feature: screen.feature.id(),
                view,
                frame: &mut screen.frame,
            };
            let hidden = Visibility {
                available: true,
                expanded: false,
                minimized: false,
            };
            screen.feature.maintain(&mut ctx, hidden);
            screen.feature.render_overlay(&ui.ctx().clone(), &mut ctx);
        },
        state,
    )
}

fn click_report(screen: &mut Harness<'_, Screen>) {
    screen
        .state_mut()
        .feature
        .as_improvement_mut()
        .unwrap()
        .enqueue_setup_report(SetupReport {
            summary_ref: OperationId::new("summary-1").unwrap(),
            expected_settings: "c".repeat(64),
        });
}

fn preview() -> IssuePreview {
    IssuePreview {
        repository: "github.com/owner/repo".into(),
        title: "[evorch] Setup diagnostic: provider_auth".into(),
        body: "Unverified observation\n\n- Code: `SetupDiagnostic:provider_auth`\n".into(),
        digest: "d".repeat(64),
    }
}

fn submission(reference: &OperationId, state: SubmissionState) -> FeatureReply {
    FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Improvement(
        ImprovementResult::Submission(SubmissionView {
            draft_ref: reference.clone(),
            state: Some(state),
            resolution: None,
        }),
    ))))
}

fn status_of(action: &FeatureAction) -> (ProjectId, OperationId) {
    let Query::Improvement(ImprovementQuery::GetIssueSubmission(get)) = query_of(action) else {
        panic!("a status lookup was expected");
    };
    (get.project.clone(), get.draft_ref.clone())
}

fn only_status(screen: &mut Harness<'_, Screen>, reference: &OperationId) -> u64 {
    let sent = asked(screen);
    assert_eq!(sent.len(), 1, "only a status lookup: {sent:?}");
    let (project, draft_ref) = status_of(&sent[0]);
    assert_eq!(project.as_str(), "evorch-support");
    assert_eq!(&draft_ref, reference);
    sent[0].tag
}

#[test]
fn one_click_prepares_once_and_the_send_click_confirms_the_shown_digest_only() {
    let mut screen = hidden_screen();
    assert!(asked(&mut screen).is_empty());
    click_report(&mut screen);
    click_report(&mut screen);
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1, "a report in flight absorbs a second click");
    let Command::Improvement(ImprovementCommand::PrepareSetupIssue(prepare)) = command_of(&sent[0])
    else {
        panic!("a prepare was expected");
    };
    assert_eq!(prepare.summary_ref.as_str(), "summary-1");
    assert_eq!(prepare.expected_settings, "c".repeat(64));
    let reference = prepare.operation_id.clone();
    screen.get_by_label("Working on the GitHub report…");

    answer(
        &mut screen,
        sent[0].tag,
        submission(
            &reference,
            SubmissionState::AwaitingConfirmation { preview: preview() },
        ),
    );
    screen.get_by_label("Destination: github.com/owner/repo");
    crate::core_client::features::execution::tests::capture(&mut screen, "setup-confirm");
    crate::theme::widgets::assert_standard_modal(screen.output(), screen.ctx.content_rect());
    screen.get_by_label("This sends the full title and body below. Nothing else is included. Review it before sending.");
    assert!(
        screen
            .query_by_label_contains("The excerpt may contain local names or paths")
            .is_none()
    );
    assert!(
        asked(&mut screen).is_empty(),
        "showing a preview sends nothing"
    );

    screen.get_by_label("Send this content").click_accesskit();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let Command::Improvement(ImprovementCommand::ConfirmIssueSubmission(confirm)) =
        command_of(&sent[0])
    else {
        panic!("a confirm was expected");
    };
    assert_eq!(confirm.project.as_str(), "evorch-support");
    assert_eq!(confirm.draft_ref, reference);
    assert_eq!(confirm.expected_digest, preview().digest);

    answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Err(FeatureError::outcome_unknown("connection lost"))),
    );
    only_status(&mut screen, &reference);
    assert!(asked(&mut screen).is_empty());
}

#[test]
fn cancelling_and_a_lost_connection_only_ever_ask_for_status() {
    let mut screen = hidden_screen();
    click_report(&mut screen);
    let sent = asked(&mut screen);
    let Command::Improvement(ImprovementCommand::PrepareSetupIssue(prepare)) = command_of(&sent[0])
    else {
        panic!("a prepare was expected");
    };
    let reference = prepare.operation_id.clone();
    answer(
        &mut screen,
        sent[0].tag,
        submission(
            &reference,
            SubmissionState::AwaitingConfirmation { preview: preview() },
        ),
    );
    screen.get_by_label("Cancel").click_accesskit();
    assert!(asked(&mut screen).is_empty());
    screen.get_by_label("A report is ready. Nothing is sent until you confirm it.");
    crate::core_client::features::execution::tests::capture(&mut screen, "setup-status");
    crate::theme::widgets::assert_standard_modal(screen.output(), screen.ctx.content_rect());

    screen.state_mut().feature.disconnected();
    screen.state_mut().feature.reset();
    let tag = only_status(&mut screen, &reference);
    screen
        .get_by_label("Review GitHub report")
        .click_accesskit();
    assert!(
        asked(&mut screen).is_empty(),
        "reviewing again sends nothing"
    );
    screen.get_by_label("Send this content");
    screen.get_by_label("Cancel").click_accesskit();

    answer(
        &mut screen,
        tag,
        submission(&reference, SubmissionState::Stale),
    );
    screen.get_by_label(
        "This report is out of date. Open a fresh summary and review the report again.",
    );
    assert!(screen.query_by_label("Send this content").is_none());
    assert!(screen.query_by_label("Review GitHub report").is_none());
    assert!(asked(&mut screen).is_empty());

    screen.get_by_label("Close").click_accesskit();
    screen.run_steps(2);
    assert!(screen.query_by_label("GitHub report").is_none());
    answer(
        &mut screen,
        tag,
        submission(
            &reference,
            SubmissionState::AwaitingConfirmation { preview: preview() },
        ),
    );
    assert!(
        screen.query_by_label("Send this content").is_none(),
        "a late answer does not reopen what was closed"
    );
    assert!(asked(&mut screen).is_empty());
}

#[test]
fn a_disabled_answer_is_worded_for_setup_and_not_for_self_improvement() {
    let mut screen = hidden_screen();
    click_report(&mut screen);
    let sent = asked(&mut screen);
    let Command::Improvement(ImprovementCommand::PrepareSetupIssue(prepare)) = command_of(&sent[0])
    else {
        panic!("a prepare was expected");
    };
    answer(
        &mut screen,
        sent[0].tag,
        submission(&prepare.operation_id, SubmissionState::Disabled),
    );
    screen.get_by_label(SETUP_DISABLED);
    assert!(
        screen
            .query_by_label_contains("self-improvement collection")
            .is_none()
    );
    assert!(!screen.get_by_label("Close").accesskit_node().is_disabled());
}
