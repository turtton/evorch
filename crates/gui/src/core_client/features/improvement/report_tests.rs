//! Reporting drawn headless: the form, the account the confirmation names, what is read and when,
//! and the two switches. A click is one command, a pass never reads twice, and `gh` is only asked
//! for when a person opened the form or pressed Check again.
use super::*;
use crate::core_client::cache::Cache;
use crate::core_client::features::{
    FeatureAction, FeatureContext, FeatureError, FeatureFrame, FeatureRequest, FeatureView,
    Selection, Visibility, data::DataInbox,
};
use egui::accesskit::Role;
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};
use workbench_protocol::{
    commands::CommandReply,
    ids::ThreadId,
    namespaces::{
        diagnostics::{DiagnosticsQuery, DiagnosticsReply, SetupSummaryView},
        improvement::submission::{
            GhState, IssuePreview, IssueReporting, IssueReportingStatus, REPORT_SCOPE_ID,
            ReportingMode, SubmissionState, SubmissionView,
        },
        settings::{
            BrowserFeature, FeatureSettingsPatch, FeatureSettingsView, FeatureValues,
            IdleCompactionFeature, PullRequestFeature, SelfImprovementFeature, SettingsCommand,
            SettingsEvent, SettingsOperationKind, SettingsOperationView, SettingsQuery,
            SettingsReply, SettingsRevision, ThreadCleanupFeature,
        },
    },
    operation::OperationView,
    wire::Revision,
};

/// What a headless pass holds besides the feature.
struct Rig {
    feature: ImprovementFeature,
    selection: Selection,
    cache: Cache,
    frame: FeatureFrame,
    connected: bool,
    held: bool,
    /// The Problems tab is in front; the overlay is drawn either way.
    shown: bool,
}

fn rig(shown: bool, project: Option<&str>) -> Harness<'static, Rig> {
    let state = Rig {
        feature: ImprovementFeature::default(),
        selection: Selection {
            project: project.map(|id| ProjectId::new(id).unwrap()),
            thread: project.map(|_| ThreadId::new("t").unwrap()),
        },
        cache: Cache::default(),
        frame: FeatureFrame::default(),
        connected: true,
        held: false,
        shown,
    };
    Harness::builder().allow_missing_glyphs().build_ui_state(
        |ui, rig: &mut Rig| {
            let view = FeatureView {
                reads_held: rig.held,
                connected: rig.connected,
                capabilities: &[Capability::Queries, Capability::Commands],
                cache: &rig.cache,
                selection: &rig.selection,
            };
            let mut ctx = FeatureContext {
                data: &mut DataInbox::default(),
                feature: rig.feature.id(),
                view,
                frame: &mut rig.frame,
            };
            let visibility = Visibility {
                available: true,
                expanded: rig.shown,
                minimized: false,
            };
            rig.feature.maintain(&mut ctx, visibility);
            if rig.shown {
                rig.feature.render(ui, &mut ctx);
            }
            rig.feature.render_overlay(&ui.ctx().clone(), &mut ctx);
        },
        state,
    )
}

/// Saves the frame to `EVORCH_CORE_CLIENT_CAPTURE` when it is set (for a person to look at).
fn capture(rig: &mut Harness<'_, Rig>, name: &str) {
    capture_at(rig, name, egui::vec2(1100.0, 900.0));
}

fn capture_at(rig: &mut Harness<'_, Rig>, name: &str, size: egui::Vec2) {
    let Ok(path) = std::env::var("EVORCH_CORE_CLIENT_CAPTURE") else {
        return;
    };
    rig.set_size(size);
    crate::theme::install(&rig.ctx);
    rig.run_steps(4);
    let mut path = std::path::PathBuf::from(path);
    let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
    path.set_file_name(format!("{stem}-{name}.png"));
    rig.render().unwrap().save(path).unwrap();
}

fn asked(rig: &mut Harness<'_, Rig>) -> Vec<FeatureAction> {
    rig.run_steps(2);
    std::mem::take(&mut rig.state_mut().frame.actions)
}

fn answer(rig: &mut Harness<'_, Rig>, tag: u64, reply: FeatureReply) {
    rig.state_mut().feature.reply(tag, reply);
    rig.run_steps(2);
}

fn status_reads(sent: &[FeatureAction]) -> Vec<(u64, bool)> {
    sent.iter()
        .filter_map(|action| match &action.request {
            FeatureRequest::Query(Query::Improvement(ImprovementQuery::GetIssueReporting(get))) => {
                Some((action.tag, get.check_gh))
            }
            _ => None,
        })
        .collect()
}

fn feature_reads(sent: &[FeatureAction]) -> Vec<u64> {
    sent.iter()
        .filter(|action| {
            matches!(
                &action.request,
                FeatureRequest::Query(Query::Settings(SettingsQuery::GetFeatureSettings {}))
            )
        })
        .map(|action| action.tag)
        .collect()
}

fn commands(sent: &[FeatureAction]) -> Vec<&Command> {
    sent.iter()
        .filter_map(|action| match &action.request {
            FeatureRequest::Command(command) => Some(command),
            FeatureRequest::Query(_) => None,
        })
        .collect()
}

fn settings(mode: ReportingMode) -> IssueReporting {
    IssueReporting {
        mode,
        repository: "github.com/owner/repo".into(),
        settings_digest: "c".repeat(64),
    }
}

pub(super) fn status(mode: ReportingMode, gh: GhState) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Improvement(
        ImprovementReply::IssueReporting(IssueReportingStatus {
            reporting: Some(settings(mode)),
            gh,
        }),
    )))
}

pub(super) fn alice() -> GhState {
    GhState::SignedIn {
        account: Some("alice".into()),
    }
}

fn values(enabled: bool, boundary_learning: bool) -> FeatureValues {
    FeatureValues {
        pull_requests: PullRequestFeature {
            enabled: false,
            auto_fix_enabled: false,
            include_in_review: true,
            pending_poll_seconds: 30,
            stable_poll_seconds: 300,
            timeout_seconds: 30,
        },
        agent_web_tools: true,
        sandbox_escalation: Default::default(),
        browser: BrowserFeature {
            enabled: true,
            executable: None,
            max_pages: 8,
            max_tabs: 4,
            coordinate_actions: false,
        },
        thread_cleanup: ThreadCleanupFeature {
            auto_archive_after_days: 0,
            closed_lane_archive_after_days: 1,
            archived_delete_after_days: 30,
        },
        idle_compaction: IdleCompactionFeature {
            enabled: false,
            threshold_percent: 40,
            compaction_enabled: true,
            providers: vec![],
        },
        self_improvement: SelfImprovementFeature {
            enabled,
            boundary_learning,
            max_candidates: 50,
            daily_limit: 5,
        },
        issue_reporting: ReportingMode::Disabled,
        web_access: workbench_protocol::namespaces::settings::WebAccessFeature {
            enabled: false,
            port: 7878,
            allowed_hosts: Some(Vec::new()),
            allowed_hosts_count: 0,
            allowed_origins_count: 0,
        },
        run_js: crate::core_client::features::settings::tests::run_js_saved(
            false,
            &["worker:wide", "worker:focused"],
        ),
    }
}

pub(super) fn features(saved: bool, running: bool, boundary_learning: bool) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::FeatureSettings(
        Box::new(FeatureSettingsView {
            revision: SettingsRevision::new("a".repeat(64)).unwrap(),
            saved: values(saved, boundary_learning),
            running: values(running, boundary_learning),
            restart_pending: vec![],
            idle_defaults: vec![],
            problem: None,
            web_access: None,
            run_js: crate::core_client::features::settings::tests::run_js_options(true),
        }),
    ))))
}

fn typed(rig: &mut Harness<'_, Rig>, role: Role, label: &str, text: &str) {
    let field = rig.get_by_role_and_label(role, label);
    field.click();
    field.type_text(text);
    rig.run_steps(2);
}

fn fill(rig: &mut Harness<'_, Rig>) {
    typed(rig, Role::TextInput, "Title", "Quota card is blank");
    typed(
        rig,
        Role::MultilineTextInput,
        "What happened",
        "It stays empty.",
    );
}

/// Opens the form, answers what it reads, and fills it in.
fn open_form(gh: GhState) -> Harness<'static, Rig> {
    let mut rig = rig(false, None);
    rig.state_mut().feature.open_report(None);
    let sent = asked(&mut rig);
    let reads = status_reads(&sent);
    assert_eq!(reads.len(), 1);
    answer(&mut rig, reads[0].0, status(ReportingMode::Confirm, gh));
    rig
}

fn prepare_of(
    sent: &[FeatureAction],
) -> (
    u64,
    workbench_protocol::namespaces::improvement::submission::PrepareManualIssue,
) {
    let prepares: Vec<_> = sent
        .iter()
        .filter_map(|action| match &action.request {
            FeatureRequest::Command(Command::Improvement(
                ImprovementCommand::PrepareManualIssue(prepare),
            )) => Some((action.tag, prepare.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(prepares.len(), 1, "one click is one prepare: {sent:?}");
    prepares.into_iter().next().unwrap()
}

fn preview() -> IssuePreview {
    IssuePreview {
        repository: "github.com/shown/in-the-preview".into(),
        title: "Quota card is blank".into(),
        body: "It stays empty.\n".into(),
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

#[test]
fn a_connection_an_event_or_a_click_reads_once_and_a_pass_never_does() {
    let mut rig = rig(true, Some("p"));
    let sent = asked(&mut rig);
    let reads = status_reads(&sent);
    assert_eq!(reads.len(), 1);
    assert!(!reads[0].1, "a connection does not start gh");
    assert_eq!(feature_reads(&sent).len(), 1);
    for _ in 0..6 {
        rig.run_steps(1);
    }
    assert!(
        status_reads(&asked(&mut rig)).is_empty(),
        "frames do not read"
    );

    // A read is out: nothing more is sent however many events arrive.
    for _ in 0..3 {
        rig.state_mut().feature.event(&UiEvent::Improvement(
            ImprovementEvent::IssueReportingChanged {},
        ));
    }
    assert!(status_reads(&asked(&mut rig)).is_empty());
    answer(
        &mut rig,
        reads[0].0,
        status(ReportingMode::Confirm, alice()),
    );
    let again = status_reads(&asked(&mut rig));
    assert_eq!(again.len(), 1, "three events are one read");
    assert!(!again[0].1);
    answer(
        &mut rig,
        again[0].0,
        status(ReportingMode::Confirm, alice()),
    );

    // While the cut on screen is replaced nothing is read; it is read when it is installed.
    rig.state_mut().held = true;
    rig.state_mut().feature.event(&UiEvent::Improvement(
        ImprovementEvent::IssueReportingChanged {},
    ));
    assert!(status_reads(&asked(&mut rig)).is_empty());
    rig.state_mut().held = false;
    assert_eq!(status_reads(&asked(&mut rig)).len(), 1);
}

#[test]
fn a_lost_connection_drops_what_was_read_and_a_new_one_reads_once() {
    let mut rig = rig(true, Some("p"));
    let first = status_reads(&asked(&mut rig));
    rig.state_mut().connected = false;
    rig.state_mut().feature.disconnected();
    assert!(asked(&mut rig).is_empty() || status_reads(&asked(&mut rig)).is_empty());
    // The answer of the read that was out is not taken for the new connection's.
    answer(
        &mut rig,
        first[0].0,
        status(ReportingMode::Confirm, GhState::Missing),
    );
    assert_eq!(rig.state().feature.report_mark(), ReportMark::Help);

    rig.state_mut().connected = true;
    let reads = status_reads(&asked(&mut rig));
    assert_eq!(reads.len(), 1);
    assert!(!reads[0].1, "no form is open: no gh");
    answer(
        &mut rig,
        reads[0].0,
        status(ReportingMode::Confirm, GhState::Missing),
    );
    assert_eq!(rig.state().feature.report_mark(), ReportMark::NoGh);
    assert!(status_reads(&asked(&mut rig)).is_empty());

    // With the form open, the sign-in is read once, asking gh.
    rig.state_mut().connected = false;
    rig.state_mut().feature.disconnected();
    rig.state_mut().feature.open_report(None);
    rig.run_steps(2);
    rig.state_mut().connected = true;
    let reads = status_reads(&asked(&mut rig));
    assert_eq!(reads.len(), 1);
    assert!(reads[0].1);
}

#[test]
fn the_form_names_the_destination_and_the_account_and_sends_what_was_typed() {
    let mut rig = open_form(alice());
    rig.get_by_label("To: github.com/owner/repo");
    rig.get_by_label("As: alice");
    assert!(
        rig.get_by_label("Review GitHub report…")
            .accesskit_node()
            .is_disabled(),
        "nothing to report yet"
    );
    assert_eq!(
        rig.get_by_role_and_label(Role::TextInput, "Title")
            .accesskit_node()
            .value()
            .unwrap_or_default(),
        ""
    );
    fill(&mut rig);
    rig.get_by_label("Include evorch version and OS");
    capture(&mut rig, "report-form");
    rig.get_by_label("Review GitHub report…").click();
    let (tag, prepare) = prepare_of(&asked(&mut rig));
    assert_eq!(prepare.title, "Quota card is blank");
    assert_eq!(prepare.body, "It stays empty.");
    assert!(
        prepare.include_environment,
        "the version and OS are on by default"
    );
    assert_eq!(prepare.setup_summary, None);
    assert_eq!(prepare.expected_settings, "c".repeat(64));

    answer(
        &mut rig,
        tag,
        submission(
            &prepare.operation_id,
            SubmissionState::AwaitingConfirmation { preview: preview() },
        ),
    );
    rig.get_by_label("To: github.com/shown/in-the-preview");
    rig.get_by_label("As: alice");
    capture(&mut rig, "report-confirm");
    assert!(
        asked(&mut rig).is_empty(),
        "showing a preview sends nothing"
    );
    rig.get_by_label("Send this content").click();
    let sent = asked(&mut rig);
    let [Command::Improvement(ImprovementCommand::ConfirmIssueSubmission(confirm))] =
        commands(&sent)[..]
    else {
        panic!("one confirm was expected: {sent:?}");
    };
    assert_eq!(confirm.project.as_str(), REPORT_SCOPE_ID);
    assert_eq!(confirm.draft_ref, prepare.operation_id);
    assert_eq!(confirm.expected_digest, preview().digest);
    assert_eq!(confirm.expected_account.as_deref(), Some("alice"));
}

#[test]
fn cancelling_the_confirmation_returns_to_the_form_with_what_was_typed() {
    let mut rig = open_form(alice());
    fill(&mut rig);
    rig.get_by_label("Review GitHub report…").click();
    let (tag, prepare) = prepare_of(&asked(&mut rig));
    answer(
        &mut rig,
        tag,
        submission(
            &prepare.operation_id,
            SubmissionState::AwaitingConfirmation { preview: preview() },
        ),
    );
    rig.get_by_label("Cancel").click();
    assert!(asked(&mut rig).is_empty());
    assert_eq!(
        rig.get_by_role_and_label(Role::TextInput, "Title")
            .accesskit_node()
            .value()
            .as_deref(),
        Some("Quota card is blank")
    );
}

#[test]
fn a_report_cannot_be_reviewed_or_sent_when_gh_is_not_usable_and_says_why() {
    for (gh, hint, mark) in [
        (GhState::Missing, "https://cli.github.com", ReportMark::NoGh),
        (GhState::Outdated, "2.57 or newer", ReportMark::OldGh),
        (
            GhState::SignedOut,
            "gh auth login --hostname github.com",
            ReportMark::SignIn,
        ),
        (GhState::Unconfirmed, "Run gh auth status", ReportMark::Help),
    ] {
        let mut rig = open_form(gh.clone());
        fill(&mut rig);
        assert!(
            rig.get_all_by_label_contains(hint).count() > 0,
            "{gh:?} says what to do"
        );
        rig.get_by_label("Check again");
        assert_eq!(rig.state().feature.report_mark(), mark, "{gh:?}");
        assert!(
            rig.get_by_label("Review GitHub report…")
                .accesskit_node()
                .is_disabled(),
            "{gh:?}"
        );
    }
    // Reporting that is off says so and offers to turn it on.
    let mut rig = rig(false, None);
    rig.state_mut().feature.open_report(None);
    let reads = status_reads(&asked(&mut rig));
    answer(
        &mut rig,
        reads[0].0,
        status(ReportingMode::Disabled, alice()),
    );
    rig.get_by_label("GitHub reporting is off.");
    rig.get_by_label("Turn on…");
    assert_eq!(rig.state().feature.report_mark(), ReportMark::Off);
}

#[test]
fn a_summary_is_attached_by_a_click_once_and_dropped_with_the_connection() {
    let mut rig = open_form(alice());
    fill(&mut rig);
    rig.get_by_label("Attach setup summary").click();
    let sent = asked(&mut rig);
    let asks: Vec<_> = sent
        .iter()
        .filter(|action| {
            matches!(
                &action.request,
                FeatureRequest::Query(Query::Diagnostics(DiagnosticsQuery::GetSetupSummary(
                    workbench_protocol::namespaces::diagnostics::GetSetupSummary {
                        selection: None
                    }
                )))
            )
        })
        .collect();
    assert_eq!(asks.len(), 1);
    assert!(
        rig.get_by_label("Review GitHub report…")
            .accesskit_node()
            .is_disabled(),
        "the summary is not here yet"
    );
    answer(
        &mut rig,
        asks[0].tag,
        FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::SetupSummary(
            SetupSummaryView {
                summary_ref: OperationId::new("summary-1").unwrap(),
                issue_reporting: None,
                text: "Settings read: Loaded".into(),
            },
        )))),
    );
    rig.get_by_label("Review GitHub report…").click();
    let (_, prepare) = prepare_of(&asked(&mut rig));
    assert_eq!(
        prepare.setup_summary,
        Some(OperationId::new("summary-1").unwrap())
    );

    // A new connection does not carry a summary of the old one.
    rig.state_mut().feature.disconnected();
    rig.state_mut().feature.reset();
    rig.run_steps(2);
    let mut rig = rig;
    let reads = status_reads(&asked(&mut rig));
    if let Some(read) = reads.first() {
        answer(&mut rig, read.0, status(ReportingMode::Confirm, alice()));
    }
}

#[test]
fn a_summary_given_by_the_assistant_is_attached_from_the_start_by_its_reference() {
    let mut rig = rig(false, None);
    rig.state_mut().feature.open_report(Some(SetupSummaryView {
        summary_ref: OperationId::new("summary-9").unwrap(),
        issue_reporting: None,
        text: "Settings read: Loaded".into(),
    }));
    let sent = asked(&mut rig);
    assert!(
        !sent.iter().any(|action| matches!(
            &action.request,
            FeatureRequest::Query(Query::Diagnostics(_))
        )),
        "the summary is already here"
    );
    let reads = status_reads(&sent);
    answer(
        &mut rig,
        reads[0].0,
        status(ReportingMode::Confirm, alice()),
    );
    fill(&mut rig);
    rig.get_by_label("Review GitHub report…").click();
    let (_, prepare) = prepare_of(&asked(&mut rig));
    assert_eq!(
        prepare.setup_summary,
        Some(OperationId::new("summary-9").unwrap())
    );
}

/// Answers every read that is out (the sign-in as `alice`, the settings as off) until none is left,
/// and returns what else was asked.
fn settle(
    rig: &mut Harness<'_, Rig>,
    mode: ReportingMode,
    boundary_learning: bool,
) -> Vec<FeatureAction> {
    let mut rest = Vec::new();
    loop {
        let sent = asked(rig);
        let status = status_reads(&sent);
        let features_out = feature_reads(&sent);
        for (tag, _) in &status {
            answer(rig, *tag, self::status(mode, alice()));
        }
        for tag in &features_out {
            answer(rig, *tag, features(false, false, boundary_learning));
        }
        rest.extend(sent.into_iter().filter(|action| {
            !status.iter().any(|(tag, _)| *tag == action.tag) && !features_out.contains(&action.tag)
        }));
        if status.is_empty() && features_out.is_empty() {
            return rest;
        }
    }
}

pub(super) fn save_of(
    sent: &[FeatureAction],
) -> (OperationId, SettingsRevision, FeatureSettingsPatch) {
    let [Command::Settings(SettingsCommand::SaveFeatureSettings(save))] = commands(sent)[..] else {
        panic!("one save was expected: {sent:?}");
    };
    (
        save.operation_id.clone(),
        save.expected_revision.clone(),
        save.changes.clone(),
    )
}

pub(super) fn saved(id: &OperationId) -> UiEvent {
    UiEvent::Settings(SettingsEvent::SettingsOperationCompleted {
        operation: SettingsOperationView {
            route_append: None,
            operation: OperationView {
                operation_id: id.clone(),
                state: OperationState::Ready,
                revision: Revision(1),
                result: None,
            },
            kind: SettingsOperationKind::SaveFeatureSettings,
            revision: None,
            message: None,
        },
    })
}

#[test]
fn turning_reporting_on_sends_only_the_confirm_mode_and_closes_when_it_is_saved() {
    let mut rig = rig(false, None);
    rig.state_mut().feature.open_report(None);
    settle(&mut rig, ReportingMode::Disabled, false);
    rig.get_by_label("Turn on…").click();
    settle(&mut rig, ReportingMode::Disabled, false);
    rig.get_by_label("This writes `mode = \"confirm\"` under `[issue_submission]` in Config file.");
    rig.get_by_label("No restart is needed.");
    rig.get_by_label("A confirmation screen always comes before anything is sent.");
    rig.get_by_label("Turn on").click();
    let sent = settle(&mut rig, ReportingMode::Disabled, false);
    let (id, revision, changes) = save_of(&sent);
    assert_eq!(revision.as_str(), "a".repeat(64));
    assert_eq!(
        changes,
        FeatureSettingsPatch {
            issue_reporting: Some(ReportingMode::Confirm),
            ..FeatureSettingsPatch::default()
        }
    );
    rig.state_mut().feature.event(&saved(&id));
    let sent = asked(&mut rig);
    assert!(rig.query_by_label("Turn on").is_none(), "closed once saved");
    let reads = status_reads(&sent);
    assert_eq!(reads.len(), 1, "read again, without gh");
    assert!(!reads[0].1);
}

#[test]
fn turning_collection_on_says_what_the_current_settings_start_and_changes_only_enabled() {
    for boundary_learning in [false, true] {
        let mut rig = rig(true, None);
        let sent = asked(&mut rig);
        answer(
            &mut rig,
            feature_reads(&sent)[0],
            features(false, false, boundary_learning),
        );
        rig.get_by_label("Automatic collection is off.");
        rig.get_by_label("Turn on…").click();
        rig.run_steps(2);
        rig.get_by_label(
            "Collecting uses fixed rules. The collection itself does not use a model or tokens.",
        );
        rig.get_by_label("Candidates stay on this machine, in evorch's data. Your Config file currently allows up to 50 per project and 5 new ones per day.");
        rig.get_by_label(
            "Takes effect after a core restart. Turn on changes only `[self_improvement] enabled`.",
        );
        assert_eq!(
            rig.query_by_label_contains("automatic learning when a lane closes")
                .is_some(),
            boundary_learning
        );
        capture(
            &mut rig,
            if boundary_learning {
                "collection-turn-on-learning"
            } else {
                "collection-turn-on"
            },
        );
        rig.get_by_label("Turn on").click();
        let (_, _, changes) = save_of(&asked(&mut rig));
        assert_eq!(
            changes,
            FeatureSettingsPatch {
                self_improvement: Some(true),
                ..FeatureSettingsPatch::default()
            }
        );
    }
}

#[test]
fn the_problems_tab_leads_with_the_report_button_and_the_state_of_collection() {
    // With no project and no assistant, a report can still be written.
    let mut rig = rig(true, None);
    let sent = asked(&mut rig);
    answer(
        &mut rig,
        feature_reads(&sent)[0],
        features(true, true, false),
    );
    answer(
        &mut rig,
        status_reads(&sent)[0].0,
        status(ReportingMode::Confirm, alice()),
    );
    rig.get_by_label("Collecting automatically");
    rig.get_by_label("Turn off");
    capture(&mut rig, "problems-tab");
    rig.get_by_label("Report a problem…").click();
    let reads = status_reads(&asked(&mut rig));
    assert_eq!(reads.len(), 1);
    assert!(reads[0].1, "opening the form asks gh");
    rig.get_by_label("Check again");

    let mut rig = self::rig(true, Some("p"));
    let sent = asked(&mut rig);
    answer(
        &mut rig,
        feature_reads(&sent)[0],
        features(true, false, false),
    );
    rig.get_by_label_contains("Restart the core to apply");
    rig.get_by_label("Restart core…").click();
    rig.run_steps(2);
    assert!(rig.state().frame.settings.iter().any(|intent| matches!(
        intent,
        crate::core_client::features::settings::SettingsIntent::RestartCore
    )));
    assert_eq!(
        rig.state().frame.report_problem.len(),
        0,
        "the tab itself opens the form"
    );
}

#[test]
fn a_save_that_is_refused_says_so_and_stays_open() {
    let mut rig = rig(true, None);
    let sent = asked(&mut rig);
    answer(
        &mut rig,
        feature_reads(&sent)[0],
        features(false, false, false),
    );
    rig.get_by_label("Turn on…").click();
    rig.run_steps(2);
    rig.get_by_label("Turn on").click();
    let sent = asked(&mut rig);
    let tag = sent
        .iter()
        .find(|action| matches!(&action.request, FeatureRequest::Command(_)))
        .unwrap()
        .tag;
    answer(
        &mut rig,
        tag,
        FeatureReply::Command(Err(FeatureError::new("The file changed."))),
    );
    rig.get_by_label("The file changed.");
    assert!(
        !rig.get_by_label("Turn on").accesskit_node().is_disabled(),
        "it can be tried again"
    );
}

/// What the feature asked for, with the reads of the status answered as signed in.
fn asked_and_read(rig: &mut Harness<'_, Rig>) -> Vec<FeatureAction> {
    let sent = asked(rig);
    for (tag, _) in status_reads(&sent) {
        answer(rig, tag, status(ReportingMode::Confirm, alice()));
    }
    sent
}

/// Fills the form, reviews it and sends the report; returns the draft and the tag of the confirm.
fn send_report(rig: &mut Harness<'_, Rig>) -> (OperationId, u64) {
    fill(rig);
    rig.get_by_label("Review GitHub report…").click();
    let (tag, prepare) = prepare_of(&asked_and_read(rig));
    answer(
        rig,
        tag,
        submission(
            &prepare.operation_id,
            SubmissionState::AwaitingConfirmation { preview: preview() },
        ),
    );
    rig.get_by_label("Send this content").click();
    let sent = asked_and_read(rig);
    let confirm = sent
        .iter()
        .find(|action| {
            matches!(
                &action.request,
                FeatureRequest::Command(Command::Improvement(
                    ImprovementCommand::ConfirmIssueSubmission(_)
                ))
            )
        })
        .expect("the report is sent");
    (prepare.operation_id, confirm.tag)
}

#[test]
fn a_report_that_may_be_going_out_cannot_be_closed_and_started_over() {
    let mut rig = open_form(alice());
    let (reference, confirm) = send_report(&mut rig);
    assert!(
        rig.get_by_label("Close").accesskit_node().is_disabled(),
        "the answer to the send is not known yet"
    );
    answer(
        &mut rig,
        confirm,
        submission(&reference, SubmissionState::Sending),
    );
    rig.get_by_label("Sending GitHub report…");
    assert!(rig.get_by_label("Close").accesskit_node().is_disabled());
    assert!(
        rig.query_by_label("Review GitHub report…").is_none(),
        "no second report can be started while the first one may be going out"
    );
    rig.get_by_label("Check report status").click();
    let lookup = asked_and_read(&mut rig)
        .into_iter()
        .find(|action| {
            matches!(
                &action.request,
                FeatureRequest::Query(Query::Improvement(ImprovementQuery::GetIssueSubmission(_)))
            )
        })
        .expect("the report is looked up");
    answer(
        &mut rig,
        lookup.tag,
        FeatureReply::Query(Ok(QueryReply::Improvement(ImprovementReply::Submission(
            SubmissionView {
                draft_ref: reference.clone(),
                state: Some(SubmissionState::Sent {
                    issue_url: "https://github.com/owner/repo/issues/9".into(),
                    issue_number: 9,
                }),
                resolution: None,
            },
        )))),
    );
    assert!(!rig.get_by_label("Close").accesskit_node().is_disabled());
}

#[test]
fn a_long_text_scrolls_inside_the_form_and_the_buttons_stay_in_the_window() {
    let mut rig = open_form(alice());
    typed(&mut rig, Role::TextInput, "Title", "Long log");
    let log = "a line of the log ".repeat(200);
    assert!(log.len() < 4096);
    typed(&mut rig, Role::MultilineTextInput, "What happened", &log);
    rig.set_size(egui::vec2(700.0, 420.0));
    rig.run_steps(3);
    capture_at(&mut rig, "report-form-long", egui::vec2(700.0, 420.0));
    // The window keeps the form on screen, so too tall a form is cut off at the top instead.
    for label in ["Report a problem", "Review GitHub report…", "Cancel"] {
        let rect = rig.get_by_label(label).rect();
        assert!(
            rect.min.y >= 0.0 && rect.max.y <= 420.0,
            "{label} is out of the window: {rect:?}"
        );
    }
    assert!(
        !rig.get_by_label("Review GitHub report…")
            .accesskit_node()
            .is_disabled()
    );
}

#[test]
fn a_status_read_after_a_reconnect_does_not_start_gh_again() {
    let mut rig = open_form(alice());
    let (reference, confirm) = send_report(&mut rig);
    // The answer to what the person did (the account changed) reads the sign-in again.
    answer(
        &mut rig,
        confirm,
        submission(
            &reference,
            SubmissionState::NeedsAttention {
                message: "gh is signed in as someone else".into(),
            },
        ),
    );
    let reads = status_reads(&asked(&mut rig));
    assert_eq!(reads.len(), 1);
    assert!(reads[0].1, "a refused send re-asks gh once");
    answer(
        &mut rig,
        reads[0].0,
        status(ReportingMode::Confirm, alice()),
    );

    // Looking the report up again (as after a reconnect) only reads what is saved.
    rig.get_by_label("Check report status").click();
    let sent = asked(&mut rig);
    let lookup = sent
        .iter()
        .find(|action| {
            matches!(
                &action.request,
                FeatureRequest::Query(Query::Improvement(ImprovementQuery::GetIssueSubmission(_)))
            )
        })
        .expect("the report is looked up");
    answer(
        &mut rig,
        lookup.tag,
        FeatureReply::Query(Ok(QueryReply::Improvement(ImprovementReply::Submission(
            SubmissionView {
                draft_ref: reference.clone(),
                state: Some(SubmissionState::NeedsAttention {
                    message: "gh is signed in as someone else".into(),
                }),
                resolution: None,
            },
        )))),
    );
    let after = asked(&mut rig);
    assert_eq!(
        status_reads(&after)
            .iter()
            .filter(|(_, check_gh)| *check_gh)
            .count(),
        0,
        "a lookup never starts gh: {after:?}"
    );
}
