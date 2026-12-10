//! A setup report opened from the Settings assistant's setup summary: both are standard modals, and
//! while the report's confirmation is in front only it takes clicks.
use super::*;
use workbench_protocol::{
    commands::{Command, CommandReply, CommandResult},
    ids::OperationId,
    namespaces::{
        diagnostics::{DiagnosticsQuery, DiagnosticsReply, SetupSummaryView},
        improvement::{
            ImprovementCommand, ImprovementResult,
            submission::{
                IssuePreview, IssueReporting, ReportingMode, SubmissionState, SubmissionView,
            },
        },
    },
};

fn summary() -> SetupSummaryView {
    SetupSummaryView {
        summary_ref: OperationId::new("summary-1").unwrap(),
        issue_reporting: Some(IssueReporting {
            mode: ReportingMode::Confirm,
            repository: "github.com/owner/repo".into(),
            settings_digest: "c".repeat(64),
        }),
        text: "Settings read: Loaded\nSelected failure: Timeout".into(),
    }
}

/// Clicks "Copy summary" and reports whether any of the next frames copied the text.
fn click_copy(screen: &mut Screen) -> bool {
    screen.harness.get_by_label("Copy summary").click();
    let mut copied = false;
    for _ in 0..4 {
        screen.harness.step();
        copied |= screen
            .harness
            .output()
            .platform_output
            .commands
            .iter()
            .any(|c| matches!(c, egui::OutputCommand::CopyText(_)));
    }
    copied
}

fn pending_feature(
    screen: &mut Screen,
    wanted: impl Fn(&FeatureRequest) -> bool,
) -> Vec<(FeatureId, u64)> {
    screen.harness.run_steps(2);
    let mut tags = Vec::new();
    while let Ok(action) = screen.actions.try_recv() {
        if let Action::Feature(action) = action
            && wanted(&action.request)
        {
            tags.push((action.feature, action.tag));
        }
    }
    tags
}

// Given: the Settings assistant's setup summary offers a GitHub report and the report is prepared
// When: its confirmation opens in front of Model Settings, and a click lands on a button behind it
// Then: the click does nothing and nothing is sent; only after Cancel does Model Settings take clicks
#[test]
fn a_report_confirmation_over_the_settings_assistant_is_the_only_modal_that_takes_clicks() {
    let mut screen = screen_from(
        egui::vec2(1440.0, 900.0),
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| shared.capabilities.push(Capability::SetupAssistant),
    );
    let _ = screen.settle();
    screen.harness.get_by_label("⚙").click();
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_label_contains("Settings assistant")
        .click();
    let tags = pending_feature(&mut screen, |request| {
        matches!(
            request,
            FeatureRequest::Query(Query::Diagnostics(DiagnosticsQuery::GetSetupSummary(_)))
        )
    });
    assert_eq!(tags.len(), 1, "opening the assistant asked for one summary");
    screen.shared.lock().unwrap().features.reply(
        tags[0].0,
        tags[0].1,
        FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::SetupSummary(
            summary(),
        )))),
    );
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Setup summary").click();
    screen.harness.run_steps(2);
    assert!(
        click_copy(&mut screen),
        "control: the lone assistant takes a pointer click"
    );
    screen.harness.get_by_label("Review GitHub report…").click();
    screen.harness.run_steps(2);

    let mut prepare = None;
    while let Ok(action) = screen.actions.try_recv() {
        if let Action::Feature(FeatureAction {
            feature,
            tag,
            request:
                FeatureRequest::Command(Command::Improvement(ImprovementCommand::PrepareSetupIssue(p))),
            ..
        }) = action
        {
            prepare = Some((feature, tag, p.operation_id));
        }
    }
    let (feature, tag, reference) =
        prepare.expect("the review click asked the core to prepare the report");
    screen.shared.lock().unwrap().features.reply(
        feature,
        tag,
        FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Improvement(
            ImprovementResult::Submission(SubmissionView {
                draft_ref: reference,
                state: Some(SubmissionState::AwaitingConfirmation {
                    preview: IssuePreview {
                        repository: "github.com/owner/repo".into(),
                        title: "[evorch] Setup diagnostic: timeout".into(),
                        body: "Unverified observation\n".into(),
                        digest: "d".repeat(64),
                    },
                }),
                resolution: None,
            }),
        )))),
    );
    screen.harness.run_steps(8);
    screen.harness.get_by_label("Send this content");

    assert!(
        !click_copy(&mut screen),
        "Model Settings behind the report took a click"
    );
    assert!(
        screen.actions.try_recv().is_err(),
        "a click behind the report sent something"
    );
    // A click outside the dialog only dismisses the confirmation (the standard modal backdrop);
    // the status dialog brings it back.
    screen.harness.get_by_label("Review GitHub report").click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Send this content");

    screen.harness.get_by_label("Cancel").click();
    screen.harness.run_steps(2);
    assert!(screen.harness.query_by_label("Send this content").is_none());
    screen.harness.get_by_label("Review GitHub report");
    assert!(
        !click_copy(&mut screen),
        "the report's status dialog is still in front of Model Settings"
    );
    screen
        .harness
        .get_all_by_label("Close")
        .last()
        .expect("the status dialog has a Close button")
        .click();
    screen.harness.run_steps(2);
    assert!(
        screen
            .harness
            .query_by_label("Review GitHub report")
            .is_none()
    );
    assert!(
        click_copy(&mut screen),
        "Model Settings takes clicks once the report is closed"
    );
}
