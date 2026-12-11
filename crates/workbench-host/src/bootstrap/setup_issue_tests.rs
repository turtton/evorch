use super::*;
use workbench_protocol::{
    commands::Command,
    queries::{Query, QueryReply},
};

async fn wait_for(events: &mut crate::subscriptions::Subscription, reference: &str) {
    use workbench_protocol::{
        events::UiEvent, namespaces::improvement::ImprovementEvent::IssueSubmissionChanged,
    };
    loop {
        if let UiEvent::Improvement(IssueSubmissionChanged { draft_ref }) =
            events.recv().await.unwrap().event
            && draft_ref.as_str() == reference
        {
            return;
        }
    }
}

/// A real host with `[issue_submission] mode = "auto"`: preparing a setup
/// report from a diagnostic summary saves a draft and does nothing else, and a
/// draft whose evidence is gone cannot be shown or confirmed.
#[tokio::test]
async fn setup_issue_prepare_on_a_real_host_is_confirmation_only_and_follows_its_evidence() {
    use mock_openai::StreamingMockOpenAi;
    use rusqlite::Connection;
    use workbench_authority::{IngressContext, test_support};
    use workbench_protocol::{
        envelope::Provenance,
        events::{Subscribe, SubscriptionScope},
        ids::{OperationId, ProjectId, RequestId, RunId, SessionId, ThreadId},
        namespaces::{
            diagnostics::{
                DiagnosticsQuery, DiagnosticsReply, GetSetupSummary, SetupFailureScope,
                SetupFailureSelection, SetupSummaryView,
            },
            improvement::{
                ImprovementCommand, ImprovementQuery, ImprovementReply,
                submission::{
                    ConfirmIssueSubmission, GetIssueSubmission, PrepareSetupIssue,
                    ReportImprovement, ResolutionDecision, ResolveIssueSubmission, SubmissionState,
                    SubmissionView,
                },
            },
            projection::ProjectionQuery,
        },
        wire::Revision,
    };

    let dir = test_socket_dir::SplitDir::new();
    let project_path = dir.path().join("ordinary-project");
    let config_dir = dir.path().join("config");
    std::fs::create_dir(&project_path).unwrap();
    std::fs::create_dir(&config_dir).unwrap();
    let project_path = project_path.canonicalize().unwrap();
    let mut sidebar = workspace_state::SidebarState::default();
    sidebar
        .add_project(
            workspace_state::ProjectId::new("p"),
            "fixture",
            &project_path,
        )
        .unwrap();
    std::fs::write(
        config_dir.join("sidebar.json"),
        serde_json::to_vec(&sidebar).unwrap(),
    )
    .unwrap();
    let mock = StreamingMockOpenAi::spawn(vec![]);
    let config = "version = 3\n[metrics]\nretention_days = 0\n[self_improvement]\nenabled = true\n[issue_submission]\nmode = \"auto\"\nrepository = \"fixture/never-send\"\n";
    std::fs::write(config_dir.join("config.toml"), config).unwrap();
    let mut core = BootstrappedHost::open_with_test_sandbox(
        BootstrapOptions {
            project_root: project_path.clone(),
            config_dir: config_dir.clone(),
            ownership_root: dir.sockets().into(),
        },
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
    )
    .await
    .unwrap();
    let db = Connection::open(config_dir.join("evorch-events.db")).unwrap();
    db.execute(
        "INSERT INTO threads(thread_id,project_id,project_root,title,created_at_ns,updated_at_ns,source) VALUES ('t','p',?1,'t',0,0,'host')",
        [project_path.to_str().unwrap()],
    )
    .unwrap();
    db.execute_batch(
        "INSERT INTO thread_runs VALUES ('r','t','r',0);
         INSERT INTO usage_requests(request_id,at_ns,provider,model,run_id,status,failure,role) VALUES
         ('failing-request',1700000000000000000,'p','m','r','failed','Http:401','worker');",
    )
    .unwrap();
    let workspace = core.runtime.setup_workspace().unwrap().to_path_buf();
    let sidebar_before = std::fs::read(config_dir.join("sidebar.json")).unwrap();
    let count = |table: &str| -> u64 {
        db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
    };
    let others = || {
        [
            count("issue_submissions"),
            count("improvement_candidates"),
            count("thread_runs"),
        ]
    };
    let before = others();
    let children = core.spawn_ledger.child_stats();
    let person = crate::provenance::local_desktop;
    let (authority, _lease) = test_support::local();
    let caller = IngressContext::new(person(), authority.clone());
    let (other, _other_lease) = test_support::local();
    let other_epoch = IngressContext::new(person(), other);
    let (other_principal_proof, _other_principal_lease) = test_support::local_as("different-uid");
    let other_principal = IngressContext::new(person(), other_principal_proof);
    let forged = IngressContext::unverified(person());
    let worker = IngressContext::new(
        Provenance::agent(RunId::new("regular-worker").unwrap()),
        authority,
    );
    let session = SessionId::new("setup-issue").unwrap();
    let mut events = core
        .host
        .lock()
        .unwrap()
        .projection()
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .unwrap();
    let query = |context: &IngressContext, query: Query| {
        core.host.lock().unwrap().handle_verified_query(
            &session,
            &query,
            context.provenance(),
            Some(context),
        )
    };
    let diagnostics = |context: &IngressContext, q| query(context, Query::Diagnostics(q));
    let submission = |context: &IngressContext, project: &str, reference: &str| {
        query(
            context,
            Query::Improvement(ImprovementQuery::GetIssueSubmission(GetIssueSubmission {
                project: ProjectId::new(project).unwrap(),
                draft_ref: OperationId::new(reference).unwrap(),
            })),
        )
    };
    let state_of = |reply: QueryReply| match reply {
        QueryReply::Improvement(ImprovementReply::Submission(SubmissionView { state, .. })) => {
            state
        }
        other => panic!("unexpected reply {other:?}"),
    };
    let command = |context: &IngressContext, request: &str, command: ImprovementCommand| {
        core.host
            .lock()
            .unwrap()
            .handle_verified_request_preparing_archive(
                &session,
                &RequestId::new(request).unwrap(),
                Command::Improvement(command),
                context.provenance().clone(),
                Some(context),
            )
            .0
    };

    let scope = SetupFailureScope {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new("t").unwrap(),
        run: RunId::new("r").unwrap(),
    };
    let QueryReply::Diagnostics(DiagnosticsReply::SetupFailures(list)) =
        diagnostics(&caller, DiagnosticsQuery::ListSetupFailures(scope.clone())).unwrap()
    else {
        panic!("failures");
    };
    let selection = SetupFailureSelection {
        scope,
        list_ref: list.list_ref,
        failure_ref: list.candidates[0].failure_ref.clone(),
    };
    let summarize = |selection| {
        let QueryReply::Diagnostics(DiagnosticsReply::SetupSummary(view)) = diagnostics(
            &caller,
            DiagnosticsQuery::GetSetupSummary(GetSetupSummary { selection }),
        )
        .unwrap() else {
            panic!("summary");
        };
        view
    };
    let selected: SetupSummaryView = summarize(Some(selection.clone()));
    let reporting = selected
        .issue_reporting
        .clone()
        .expect("settings were read");
    assert_eq!(reporting.repository, "github.com/fixture/never-send");
    let prepare = |context: &IngressContext, request: &str, summary: &OperationId| {
        command(
            context,
            request,
            ImprovementCommand::PrepareSetupIssue(PrepareSetupIssue {
                operation_id: OperationId::new(request).unwrap(),
                summary_ref: summary.clone(),
                expected_settings: reporting.settings_digest.clone(),
            }),
        )
    };

    for refused in [&forged, &worker, &other_epoch, &other_principal] {
        assert!(prepare(refused, "refused", &selected.summary_ref).is_err());
    }
    assert!(prepare(&caller, "unknown", &OperationId::new("forged-ref").unwrap()).is_err());
    assert_eq!(
        count("issue_submission_drafts"),
        0,
        "nothing prepared by a caller without the summary"
    );

    prepare(&caller, "setup-report", &selected.summary_ref).unwrap();
    wait_for(&mut events, "setup-report").await;
    let SubmissionState::AwaitingConfirmation { preview } =
        state_of(submission(&caller, "evorch-support", "setup-report").unwrap()).unwrap()
    else {
        panic!("a confirmation preview");
    };
    assert_eq!(preview.repository, "github.com/fixture/never-send");
    for needle in ["failing-request", "ordinary-project", "worker"] {
        assert!(!preview.body.contains(needle) && !preview.title.contains(needle));
    }
    assert_eq!(count("issue_submission_drafts"), 1);
    assert_eq!(
        others(),
        before,
        "preparing leaves no send fence or candidate"
    );
    assert!(mock.recorded_requests().is_empty());
    assert_eq!(
        core.spawn_ledger.child_stats().registered,
        children.registered,
        "no gh or any other process was started"
    );
    assert!(!workspace.try_exists().unwrap());
    assert_eq!(
        std::fs::read(config_dir.join("sidebar.json")).unwrap(),
        sidebar_before
    );
    // Asking again, and asking for status in any number, still does nothing.
    for _ in 0..3 {
        prepare(&caller, "setup-report", &selected.summary_ref).unwrap();
        assert!(matches!(
            state_of(submission(&caller, "evorch-support", "setup-report").unwrap()),
            Some(SubmissionState::AwaitingConfirmation { .. })
        ));
    }
    assert_eq!(count("issue_submission_drafts"), 1);
    assert_eq!(others(), before);

    // Another caller learns nothing of the draft, and the generic receipt of
    // the prepare command carries no preview.
    for refused in [&other_principal, &forged, &worker] {
        assert!(submission(refused, "evorch-support", "setup-report").is_err());
    }
    assert_eq!(
        state_of(submission(&other_epoch, "evorch-support", "setup-report").unwrap()),
        Some(SubmissionState::Stale),
        "the same user on another connection is shown no preview"
    );
    let receipt = query(
        &caller,
        Query::Projection(ProjectionQuery::GetCommandReceipt {
            request_id: RequestId::new("setup-report").unwrap(),
        }),
    )
    .unwrap();
    assert!(matches!(
        receipt,
        QueryReply::Projection(
            workbench_protocol::namespaces::projection::ProjectionReply::CommandReceipt(
                workbench_protocol::queries::CommandReceipt {
                    state: workbench_protocol::queries::CommandReceiptState::Unknown,
                    ..
                }
            )
        )
    ));

    // The candidate operations stay closed in the reserved scope.
    let reserved = ProjectId::new("evorch-support").unwrap();
    for (request, refused) in [
        (
            "report",
            ImprovementCommand::ReportImprovement(ReportImprovement {
                operation_id: OperationId::new("report").unwrap(),
                project: reserved.clone(),
                candidate: workbench_protocol::ids::ImprovementCandidateId::new("c").unwrap(),
                expected_revision: Revision(1),
                expected_settings: reporting.settings_digest.clone(),
            }),
        ),
        (
            "resolve",
            ImprovementCommand::ResolveIssueSubmission(ResolveIssueSubmission {
                operation_id: OperationId::new("resolve").unwrap(),
                project: reserved.clone(),
                draft_ref: OperationId::new("setup-report").unwrap(),
                expected_attempt_id: OperationId::new("attempt").unwrap(),
                decision: ResolutionDecision::NotCreated,
            }),
        ),
    ] {
        assert!(command(&caller, request, refused).is_err(), "{request}");
    }
    assert_eq!(others(), before);

    // A wrong digest, then the evidence going away, never reach a process.
    let confirm = |digest: &str| {
        command(
            &caller,
            "setup-confirm",
            ImprovementCommand::ConfirmIssueSubmission(ConfirmIssueSubmission {
                operation_id: OperationId::new("setup-confirm").unwrap(),
                project: reserved.clone(),
                draft_ref: OperationId::new("setup-report").unwrap(),
                expected_digest: digest.into(),
                expected_account: None,
            }),
        )
    };
    let stale = |reply: Result<workbench_protocol::commands::CommandReply, _>| {
        let reply = reply.unwrap();
        let Some(boxed) = reply.result.as_deref() else {
            panic!("a submission result");
        };
        let workbench_protocol::commands::CommandResult::Improvement(
            workbench_protocol::namespaces::improvement::ImprovementResult::Submission(view),
        ) = boxed
        else {
            panic!("a submission result");
        };
        view.state.clone()
    };
    assert_eq!(
        stale(confirm(&"0".repeat(64))),
        Some(SubmissionState::Stale)
    );
    db.execute(
        "DELETE FROM usage_requests WHERE request_id='failing-request'",
        [],
    )
    .unwrap();
    assert_eq!(
        state_of(submission(&caller, "evorch-support", "setup-report").unwrap()),
        Some(SubmissionState::Stale),
        "the preview is withdrawn with its evidence"
    );
    assert_eq!(
        stale(confirm(&preview.digest)),
        Some(SubmissionState::Stale)
    );
    assert_eq!(
        core.spawn_ledger.child_stats().registered,
        children.registered
    );
    assert_eq!(others(), before);
    assert!(mock.recorded_requests().is_empty());
    assert!(!workspace.try_exists().unwrap());

    // A summary that selected nothing reports the settings alone. This
    // fixture has no providers, so its unresolved routes are a settings
    // problem that can be reported, again only as a confirmation draft.
    let unselected = summarize(None);
    prepare(&caller, "settings-only", &unselected.summary_ref).unwrap();
    wait_for(&mut events, "settings-only").await;
    assert!(matches!(
        state_of(submission(&caller, "evorch-support", "settings-only").unwrap()),
        Some(SubmissionState::AwaitingConfirmation { .. })
    ));
    assert_eq!(count("issue_submission_drafts"), 2);
    assert_eq!(others(), before);
    assert_eq!(
        core.spawn_ledger.child_stats().registered,
        children.registered
    );

    // Another editor saves the file, leaving the reporting settings alone, and
    // the core is not asked to re-read it. The reading the summary quoted is
    // gone, so neither status nor confirm can carry the draft any further.
    let digest = awaiting_digest(state_of(
        submission(&caller, "evorch-support", "settings-only").unwrap(),
    ));
    std::fs::write(
        config_dir.join("config.toml"),
        config.replace("retention_days = 0", "retention_days = 1"),
    )
    .unwrap();
    assert_eq!(
        state_of(submission(&caller, "evorch-support", "settings-only").unwrap()),
        Some(SubmissionState::Stale)
    );
    let confirm_edited = command(
        &caller,
        "setup-confirm-edited",
        ImprovementCommand::ConfirmIssueSubmission(ConfirmIssueSubmission {
            operation_id: OperationId::new("setup-confirm-edited").unwrap(),
            project: reserved.clone(),
            draft_ref: OperationId::new("settings-only").unwrap(),
            expected_digest: digest,
            expected_account: None,
        }),
    );
    assert_eq!(stale(confirm_edited), Some(SubmissionState::Stale));
    prepare(&caller, "after-edit", &unselected.summary_ref).unwrap();
    wait_for(&mut events, "after-edit").await;
    assert!(!matches!(
        state_of(submission(&caller, "evorch-support", "after-edit").unwrap()),
        Some(SubmissionState::AwaitingConfirmation { .. })
    ));
    assert_eq!(count("issue_submission_drafts"), 2);
    assert_eq!(others(), before);
    assert!(mock.recorded_requests().is_empty());
    assert_eq!(
        core.spawn_ledger.child_stats().registered,
        children.registered,
        "no gh was started for any of it"
    );
    core.shutdown().await.unwrap();
}

fn awaiting_digest(
    state: Option<workbench_protocol::namespaces::improvement::submission::SubmissionState>,
) -> String {
    use workbench_protocol::namespaces::improvement::submission::SubmissionState;
    let Some(SubmissionState::AwaitingConfirmation { preview }) = state else {
        panic!("a confirmation preview");
    };
    preview.digest
}
