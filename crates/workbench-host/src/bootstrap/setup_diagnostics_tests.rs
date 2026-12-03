use super::*;
use workbench_protocol::{
    commands::Command,
    queries::{Query, QueryReply},
};

#[tokio::test]
async fn setup_diagnostics_authorize_only_the_selected_attempt_and_never_submit() {
    use mock_openai::StreamingMockOpenAi;
    use rusqlite::Connection;
    use workbench_authority::{IngressContext, test_support};
    use workbench_protocol::{
        conversation::{ConversationCommand, StartSetup},
        envelope::Provenance,
        ids::{OperationId, ProjectId, RequestId, RunId, SessionId, SubmissionId, ThreadId},
        namespaces::diagnostics::{
            DiagnosticsQuery, DiagnosticsReply, GetSetupSummary, SetupFailureClass,
            SetupFailureScope, SetupFailureSelection,
        },
        namespaces::settings::{RefreshSettings, SettingsCommand},
        operation::OperationState,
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
    let config = format!(
        r#"version = 3
[providers.diagnostic-provider-name-canary]
type = "openai-compatible"
base_url = "{}"
api_key_env = "DIAGNOSTIC_SECRET_CANARY_DO_NOT_SET"
models = ["diagnostic-model-canary"]
default_model = "diagnostic-model-canary"
[[routing.routes.diagnostic-route-canary]]
profile = "diagnostic-provider-name-canary"
[agents.worker]
models = [{{ route = "diagnostic-route-canary" }}]
[metrics]
retention_days = 0
[self_improvement]
enabled = true
[issue_submission]
mode = "auto"
repository = "fixture/never-send"
"#,
        mock.base_url()
    );
    let config_path = config_dir.join("config.toml");
    // Boot deliberately without credentials. The Settings reader later sees
    // the fixture configuration without ever applying or probing the provider.
    let (_, options) = config.split_once("[metrics]").unwrap();
    std::fs::write(&config_path, format!("version = 3\n[metrics]{options}")).unwrap();
    let guide = Arc::new(setup_guide_seam::CountingGuide::default());
    let mut core = setup_guide_seam::scope(
        guide.clone(),
        BootstrappedHost::open_with_test_sandbox(
            BootstrapOptions {
                project_root: project_path.clone(),
                config_dir: config_dir.clone(),
                ownership_root: dir.sockets().into(),
            },
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
        ),
    )
    .await
    .unwrap();
    let db = Connection::open(config_dir.join("evorch-events.db")).unwrap();
    db.execute("INSERT INTO threads(thread_id,project_id,project_root,title,created_at_ns,updated_at_ns,source) VALUES
        ('t','p',?1,'source-thread-body-canary',0,0,'host'),
        ('u','q','/wrong-project','other-project-body-canary',0,0,'host'),
        ('unknown','p',NULL,NULL,0,0,'host')", [project_path.to_str().unwrap()]).unwrap();
    db.execute_batch(r"INSERT INTO thread_runs VALUES ('r','t','r',0),('other','u','other',0),('unbound','unknown','unbound',0);
        INSERT INTO usage_requests(request_id,at_ns,provider,model,run_id,status,failure,role) VALUES
        ('private-request-id',1700000000000000000,'https://login:password-canary@host.invalid','C:\windows-path-canary','r','failed','Http:401','worker'),
        ('second-request-id',1699999999000000000,'/tmp/unix-path-canary','diagnostic-model-canary','r','failed','Timeout','worker');").unwrap();
    let workspace = core.runtime.setup_workspace().unwrap().to_path_buf();
    let sidebar_before = std::fs::read(config_dir.join("sidebar.json")).unwrap();
    let counts = || {
        [
            "issue_submission_drafts",
            "issue_submissions",
            "improvement_candidates",
        ]
        .map(|table| {
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get::<_, u64>(0)
            })
            .unwrap()
        })
    };
    let before = counts();
    let children = core.spawn_ledger.child_stats();
    let (authority, lease) = test_support::local();
    let person = crate::provenance::local_desktop;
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
    let session = SessionId::new("fixture-local").unwrap();
    let query = |context: &IngressContext, query| {
        core.host.lock().unwrap().handle_verified_query(
            &session,
            &Query::Diagnostics(query),
            context.provenance(),
            Some(context),
        )
    };
    let QueryReply::Diagnostics(DiagnosticsReply::SetupSummary(reduced)) = query(
        &caller,
        DiagnosticsQuery::GetSetupSummary(GetSetupSummary { selection: None }),
    )
    .unwrap() else {
        panic!("providerless summary");
    };
    assert!(reduced.text.contains("No evidence selected"));
    assert!(mock.recorded_requests().is_empty());
    std::fs::write(&config_path, &config).unwrap();
    let refresh = OperationId::new("load-without-reloading").unwrap();
    let settings = {
        let mut host = core.host.lock().unwrap();
        host.handle_command(
            Command::Settings(SettingsCommand::RefreshSettings(RefreshSettings {
                operation_id: refresh.clone(),
            })),
            person(),
        )
        .unwrap();
        host.areas.settings.clone()
    };
    assert_eq!(
        settings
            .wait_operation(&refresh)
            .await
            .unwrap()
            .operation
            .state,
        OperationState::Ready
    );
    let scope = SetupFailureScope {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new("t").unwrap(),
        run: RunId::new("r").unwrap(),
    };
    let list = || match query(&caller, DiagnosticsQuery::ListSetupFailures(scope.clone())).unwrap()
    {
        QueryReply::Diagnostics(DiagnosticsReply::SetupFailures(list)) => list,
        other => panic!("unexpected reply {other:?}"),
    };
    for context in [&forged, &worker] {
        assert!(
            query(
                context,
                DiagnosticsQuery::GetSetupSummary(GetSetupSummary { selection: None })
            )
            .is_err()
        );
        assert!(query(context, DiagnosticsQuery::ListSetupFailures(scope.clone())).is_err());
    }
    for incorrect in [
        SetupFailureScope {
            project: ProjectId::new("different").unwrap(),
            ..scope.clone()
        },
        SetupFailureScope {
            thread: ThreadId::new("u").unwrap(),
            ..scope.clone()
        },
        SetupFailureScope {
            run: RunId::new("other").unwrap(),
            ..scope.clone()
        },
        SetupFailureScope {
            thread: ThreadId::new("unknown").unwrap(),
            run: RunId::new("unbound").unwrap(),
            ..scope.clone()
        },
    ] {
        assert!(query(&caller, DiagnosticsQuery::ListSetupFailures(incorrect)).is_err());
    }
    let QueryReply::Diagnostics(DiagnosticsReply::SetupSummary(unselected)) = query(
        &caller,
        DiagnosticsQuery::GetSetupSummary(GetSetupSummary { selection: None }),
    )
    .unwrap() else {
        panic!("unselected summary");
    };
    assert!(unselected.text.contains("No evidence selected"));
    assert!(
        unselected
            .text
            .contains("Settings application: Not yet applied")
    );
    assert!(
        unselected
            .text
            .contains("worker: Resolved in configuration")
    );
    let candidates = list();
    assert_eq!(candidates.candidates.len(), 2);
    let first = &candidates.candidates[0];
    assert_eq!(first.class, SetupFailureClass::Auth);
    let selection = SetupFailureSelection {
        scope: scope.clone(),
        list_ref: candidates.list_ref,
        failure_ref: first.failure_ref.clone(),
    };
    let select = |context, selection| {
        query(
            context,
            DiagnosticsQuery::GetSetupSummary(GetSetupSummary {
                selection: Some(selection),
            }),
        )
    };
    assert!(
        select(
            &caller,
            SetupFailureSelection {
                list_ref: list().list_ref,
                ..selection.clone()
            }
        )
        .is_err()
    );
    assert!(select(&other_epoch, selection.clone()).is_err());
    let QueryReply::Diagnostics(DiagnosticsReply::SetupSummary(summary)) =
        select(&caller, selection.clone()).unwrap()
    else {
        panic!("selected summary");
    };
    assert!(summary.text.contains(
        "Selected failure: Authentication\nTime (UTC): 2023-11-14T22:13:20Z\nRole: worker"
    ));
    assert!(!summary.text.contains("Timeout"));
    let convert = |context, id| core.host.lock().unwrap().setup_issue_input(context, id);
    let input = convert(&caller, &summary.summary_ref).unwrap().unwrap();
    assert_eq!(input.topic().subtype(), Some("provider_auth"));
    assert_eq!(input.facts().occurrences.get(), 1);
    assert!(input.excerpt().is_none());
    let json = serde_json::to_string(&input).unwrap();
    for needle in [
        "unix-path-canary",
        "windows-path-canary",
        "password-canary",
        "diagnostic-model-canary",
        "diagnostic-route-canary",
        "diagnostic-provider-name-canary",
        "DIAGNOSTIC_SECRET_CANARY",
        "source-thread-body-canary",
        "other-project-body-canary",
        "private-request-id",
    ] {
        assert!(!summary.text.contains(needle));
        assert!(!json.contains(needle));
    }
    assert!(convert(&other_epoch, &summary.summary_ref).is_err());
    assert!(convert(&other_principal, &summary.summary_ref).is_err());
    assert_eq!(counts(), before);
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), config);
    assert_eq!(
        std::fs::read(config_dir.join("sidebar.json")).unwrap(),
        sidebar_before
    );
    assert!(!workspace.try_exists().unwrap());
    let revision = core
        .host
        .lock()
        .unwrap()
        .areas
        .settings
        .snapshot()
        .unwrap()
        .revision;
    let request = RequestId::new("setup-rejection").unwrap();
    let start = |context: &IngressContext, id| {
        core.host
            .lock()
            .unwrap()
            .handle_verified_request_preparing_archive(
                &session,
                &request,
                Command::Conversation(ConversationCommand::StartSetup(StartSetup {
                    thread: ThreadId::new("must-not-start").unwrap(),
                    submission_id: SubmissionId::new("must-not-start").unwrap(),
                    expected_revision: revision.clone(),
                    provider: "diagnostic-provider-name-canary".into(),
                    model: "diagnostic-model-canary".into(),
                    summary_ref: Some(id),
                })),
                context.provenance().clone(),
                Some(context),
            )
            .0
    };
    let bad = start(&caller, OperationId::new("forged-ref").unwrap()).unwrap_err();
    assert_eq!(bad.code, workbench_protocol::ErrorCode::NotFound);
    for other in [&other_principal, &other_epoch, &worker, &forged] {
        let refused = start(other, summary.summary_ref.clone()).unwrap_err();
        assert_eq!(refused.code, bad.code);
        assert_eq!(refused.message, bad.message);
    }
    db.execute(
        "DELETE FROM usage_requests WHERE request_id='private-request-id'",
        [],
    )
    .unwrap();
    assert!(select(&caller, selection).is_err());
    assert_eq!(
        start(&caller, summary.summary_ref.clone())
            .unwrap_err()
            .code,
        bad.code
    );
    lease.revoke();
    assert_eq!(
        start(&caller, unselected.summary_ref).unwrap_err().code,
        bad.code
    );
    assert!(!workspace.try_exists().unwrap());
    assert!(mock.recorded_requests().is_empty());
    assert_eq!(guide.calls(), 0, "a rejected start never fetches the guide");
    assert_eq!(
        std::fs::read(config_dir.join("sidebar.json")).unwrap(),
        sidebar_before
    );
    assert_eq!(counts(), before);
    assert_eq!(
        core.spawn_ledger.child_stats().registered,
        children.registered
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM thread_runs", [], |row| row
            .get::<_, u64>(0))
            .unwrap(),
        3
    );
    core.shutdown().await.unwrap();
}
