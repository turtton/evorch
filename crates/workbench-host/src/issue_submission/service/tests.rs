use super::*;
use crate::{
    bootstrap::restart::{CommandAccess, HostRestartGate},
    projection::Projection,
    subscriptions::Subscription,
};
use gh::{ProcessResult, Spec};
use storage::improvement::{
    ImprovementSeverity, ImprovementSource, ImprovementWritePolicy, NewImprovementCandidate,
};
use workbench_authority::test_support;
use workbench_protocol::{
    envelope::{Provenance, Surface},
    events::{Subscribe, SubscriptionScope},
    ids::{ClientId, ImprovementCandidateId, RunId},
    wire::Revision,
};

const KNOWN: &str = "syntheticFixtureCredentialValue";

struct NoModel;
#[async_trait::async_trait]
impl runtime::AgentModel for NoModel {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        unreachable!("issue submission does not start model requests")
    }
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "unused".into()
    }
}

#[derive(Default)]
struct Fake {
    seen: Mutex<Vec<Spec>>,
    results: Mutex<VecDeque<ProcessResult>>,
    create_gate: Mutex<Option<CreateGate>>,
}

struct CreateGate {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[async_trait::async_trait]
impl Runner for Fake {
    async fn run(
        &self,
        spec: Spec,
        _: tokio::time::Instant,
        _: tokio::sync::watch::Receiver<bool>,
    ) -> ProcessResult {
        let gate = (spec.args[0] == "issue")
            .then(|| self.create_gate.lock().unwrap().take())
            .flatten();
        self.seen.lock().unwrap().push(spec);
        if let Some(gate) = gate {
            gate.entered.send(()).unwrap();
            gate.release.await.unwrap();
        }
        self.results
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected GitHub process")
    }
}

struct World {
    service: IssueSubmission,
    fake: Arc<Fake>,
    gate: HostRestartGate,
    _storage: storage::Storage,
    _projection: Arc<Projection>,
    events: Subscription,
    dir: tempfile::TempDir,
}

fn id(value: &str) -> OperationId {
    OperationId::new(value).unwrap()
}
fn pid(value: &str) -> ProjectId {
    ProjectId::new(value).unwrap()
}

fn person() -> Provenance {
    Provenance::human(Surface::Desktop, ClientId::new("test-client").unwrap())
}

fn actor() -> (VerifiedLocal, test_support::Lease) {
    let (authority, lease) = test_support::local();
    (
        verified_local(&IngressContext::new(person(), authority)).unwrap(),
        lease,
    )
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cfg = storage::StorageConfig {
            db_path: dir.path().join("test.sqlite"),
            ..Default::default()
        };
        let storage = storage::Storage::open(cfg.clone()).unwrap();
        let bus = Arc::new(event_bus::EventBus::new(32));
        let runtime = runtime::AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(NoModel),
        );
        let handle = tokio::runtime::Handle::current();
        let projection = Projection::new(runtime, &handle, Default::default());
        let fake = Arc::new(Fake::default());
        let events = projection
            .subscribe_with_snapshot(&Subscribe {
                scope: SubscriptionScope::All,
                after: None,
            })
            .unwrap();
        let world = Self {
            service: IssueSubmission(Arc::new(Shared {
                config_dir: dir.path().into(),
                collector_enabled: true,
                database: cfg.db_path,
                storage: storage.handle(),
                slug: Arc::new(|path| path.file_name().unwrap().to_string_lossy().into_owned()),
                redactor: SecretRedactor::with_known_values([KNOWN.into()]),
                version: "0.1.0 (linux/x86_64)".into(),
                epoch: "epoch-test".into(),
                runner: fake.clone(),
                tasks: AreaTasks::new(handle),
                projection: projection.source("improvement").unwrap(),
                transient: Mutex::new(Transient::default()),
                active: Mutex::new(HashSet::new()),
            })),
            fake,
            gate: HostRestartGate::default(),
            _storage: storage,
            _projection: projection,
            events,
            dir,
        };
        world.config(None, None);
        world
    }

    fn config(&self, mode: Option<&str>, repository: Option<&str>) {
        let mut text = "version = 3\n[self_improvement]\nenabled = true\n".to_owned();
        if mode.is_some() || repository.is_some() {
            text.push_str("[issue_submission]\n");
            if let Some(mode) = mode {
                text.push_str(&format!("mode = '{mode}'\n"));
            }
            if let Some(repo) = repository {
                text.push_str(&format!("repository = '{repo}'\n"));
            }
        }
        std::fs::write(self.dir.path().join("config.toml"), text).unwrap();
    }

    fn seed(&self, project: &str, candidate: &str, code: &str, local: &str) {
        self.service
            .0
            .storage
            .record_improvement_candidate(
                project,
                NewImprovementCandidate {
                    id: candidate.into(),
                    source: ImprovementSource::Diagnostic,
                    severity: ImprovementSeverity::Error,
                    code: code.into(),
                    title: "private title".into(),
                    evidence: serde_json::json!({"detail": local, "source": "test", "code": code})
                        .to_string(),
                    dedup_key: format!("diag:test:{code}"),
                    run_id: None,
                },
                ImprovementWritePolicy {
                    duplicate_cooldown: std::time::Duration::ZERO,
                    daily_limit: 100,
                    run_error_daily_limit: 100,
                    max_candidates: 100,
                },
            )
            .unwrap();
    }

    fn permit(&self) -> HostCommandPermit {
        self.gate.enter(CommandAccess::NewWork).unwrap()
    }

    fn command(&self, project: &str, candidate: &str, reference: &str) -> ReportImprovement {
        let db = self.service.0.db().unwrap();
        let row = db.improvement_candidate(candidate).unwrap().unwrap();
        ReportImprovement {
            operation_id: id(reference),
            project: pid(project),
            candidate: ImprovementCandidateId::new(candidate).unwrap(),
            expected_revision: Revision(storage::management::improvement_revision(&row)),
            expected_settings: self.service.reporting().unwrap().settings_digest,
        }
    }

    fn report(
        &self,
        project: &str,
        candidate: &str,
        reference: &str,
        actor: Option<VerifiedLocal>,
    ) -> Result<SubmissionView, WorkbenchError> {
        self.service.report(
            self.command(project, candidate, reference),
            self.dir.path().join(project),
            actor,
            self.permit(),
        )
    }

    fn confirm(
        &self,
        project: &str,
        reference: &str,
        digest: &str,
        actor: Option<VerifiedLocal>,
    ) -> Result<SubmissionView, WorkbenchError> {
        self.service.confirm(
            ConfirmIssueSubmission {
                operation_id: id("confirm-op"),
                project: pid(project),
                draft_ref: id(reference),
                expected_digest: digest.into(),
            },
            actor,
            self.permit(),
        )
    }

    async fn event(&mut self, reference: &str) {
        loop {
            if let UiEvent::Improvement(ImprovementEvent::IssueSubmissionChanged { draft_ref }) =
                self.events.recv().await.unwrap().event
                && draft_ref.as_str() == reference
                && self
                    .service
                    .0
                    .transient
                    .lock()
                    .unwrap()
                    .by_ref
                    .get(&draft_ref)
                    .is_some_and(|view| view.result.is_some())
            {
                return;
            }
        }
    }

    fn status(
        &self,
        project: &str,
        reference: &str,
        actor: Option<VerifiedLocal>,
    ) -> Result<SubmissionState, WorkbenchError> {
        Ok(self
            .service
            .status(
                &GetIssueSubmission {
                    project: pid(project),
                    draft_ref: id(reference),
                },
                actor,
            )?
            .state
            .expect("settled"))
    }

    fn auth_ok(&self) {
        self.fake
            .results
            .lock()
            .unwrap()
            .push_back(ProcessResult::Completed(Vec::new()));
    }
    fn create_response(&self, url: &str) {
        self.fake
            .results
            .lock()
            .unwrap()
            .push_back(ProcessResult::Completed(format!("{url}\n").into_bytes()));
    }
}

#[tokio::test]
async fn issue_submission_preview_is_bound_to_local_scope_and_exact_send_bytes() {
    let mut w = World::new();
    w.seed(
        "a",
        "candidate-a",
        "AgentRunPanicked",
        &format!("private @user + {KNOWN}"),
    );
    let private_file = w.dir.path().join("private-file");
    std::fs::write(&private_file, "THIS LOCAL FILE MUST NOT BE UPLOADED").unwrap();
    let local_draft = w.dir.path().join("previous.issue.md");
    std::os::unix::fs::symlink(&private_file, &local_draft).unwrap();
    assert!(
        w.service
            .0
            .storage
            .attach_improvement_draft("candidate-a", local_draft.to_str().unwrap())
            .unwrap()
    );
    w.seed(
        "b",
        "candidate-b",
        "AgentRunPanicked",
        &format!("private @user + {KNOWN}"),
    );
    w.seed(
        "b",
        "candidate-b-fold",
        "AgentRunPanicked",
        &format!("private @user + {KNOWN}"),
    );
    let (actor_a, lease_a) = actor();
    assert_eq!(
        w.report("a", "candidate-a", "draft-a", None)
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    assert_eq!(
        w.report("a", "candidate-a", "draft-a", Some(actor_a.clone()))
            .unwrap()
            .state,
        None
    );
    w.event("draft-a").await;
    let SubmissionState::AwaitingConfirmation { preview } =
        w.status("a", "draft-a", Some(actor_a.clone())).unwrap()
    else {
        panic!("expected a preview")
    };
    assert!(preview.body.contains("@user") && !preview.body.contains(KNOWN));
    assert!(!preview.body.contains("THIS LOCAL FILE"));
    std::fs::remove_file(local_draft).unwrap();
    assert_eq!(
        w.status("b", "draft-a", Some(actor_a.clone()))
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        w.confirm("b", "draft-a", &preview.digest, Some(actor_a.clone()))
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        w.confirm("a", "draft-a", &"f".repeat(64), Some(actor_a.clone()))
            .unwrap()
            .state,
        Some(SubmissionState::Stale)
    );
    assert!(w.fake.seen.lock().unwrap().is_empty());
    drop(lease_a);
    assert_eq!(
        w.confirm("a", "draft-a", &preview.digest, Some(actor_a))
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    let (actor_b, _lease_b) = actor();
    w.report("b", "candidate-b", "draft-b", Some(actor_b.clone()))
        .unwrap();
    w.event("draft-b").await;
    let SubmissionState::AwaitingConfirmation { preview: second } =
        w.status("b", "draft-b", Some(actor_b.clone())).unwrap()
    else {
        panic!("second preview")
    };
    assert_eq!(preview.title, second.title);
    assert_eq!(
        preview
            .body
            .replacen("- Observations: 1", "- Observations: 2", 1),
        second.body
    );
    assert_ne!(preview.body, second.body);
    w.fake
        .results
        .lock()
        .unwrap()
        .push_back(ProcessResult::Completed(b"private auth status\n".to_vec()));
    w.create_response("https://github.com/turtton/evorch/issues/42");
    w.confirm("a", "draft-a", &preview.digest, Some(actor_b.clone()))
        .unwrap();
    w.event("draft-a").await;
    assert_eq!(
        w.status("a", "draft-a", Some(actor_b.clone())).unwrap(),
        SubmissionState::Sent {
            issue_number: 42,
            issue_url: "https://github.com/turtton/evorch/issues/42".into(),
        }
    );
    assert_eq!(
        w.confirm("b", "draft-b", &second.digest, Some(actor_b.clone()))
            .unwrap()
            .state,
        Some(SubmissionState::AlreadySent)
    );
    assert_eq!(
        w.status("b", "draft-b", Some(actor_b)).unwrap(),
        SubmissionState::AlreadySent
    );
    let seen = w.fake.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[0].args,
        ["auth", "status", "--active", "--hostname", "github.com"]
    );
    assert!(seen[0].input.is_none());
    assert_eq!(
        seen[1].args,
        [
            "issue",
            "create",
            "--repo",
            &preview.repository,
            "--title",
            &preview.title,
            "--body-file",
            "-"
        ]
    );
    assert_eq!(seen[1].input.as_deref(), Some(preview.body.as_str()));
    for call in seen.iter() {
        assert!(call.env_set.contains(&("GH_PROMPT_DISABLED", "1")));
        assert!(
            ["GH_HOST", "GH_REPO", "GH_DEBUG", "GH_FORCE_TTY"]
                .into_iter()
                .all(|key| call.env_remove.contains(&key))
        );
    }
}

#[tokio::test]
async fn issue_submission_confirm_and_auto_race_has_one_create() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    w.seed(
        "a",
        "candidate-a",
        "AgentRunPanicked",
        "panicked at first site",
    );
    w.seed(
        "b",
        "candidate-b",
        "AgentRunPanicked",
        "panicked at different site",
    );
    w.report("a", "candidate-a", "confirm", Some(actor.clone()))
        .unwrap();
    w.event("confirm").await;
    let SubmissionState::AwaitingConfirmation { preview } =
        w.status("a", "confirm", Some(actor.clone())).unwrap()
    else {
        panic!("preview")
    };
    let (entered, created) = tokio::sync::oneshot::channel();
    let (complete, release) = tokio::sync::oneshot::channel();
    *w.fake.create_gate.lock().unwrap() = Some(CreateGate { entered, release });
    w.auth_ok();
    w.create_response("https://github.com/turtton/evorch/issues/3");
    w.confirm("a", "confirm", &preview.digest, Some(actor.clone()))
        .unwrap();
    created.await.unwrap();
    w.confirm("a", "confirm", &preview.digest, Some(actor.clone()))
        .unwrap();
    w.config(Some("auto"), None);
    w.report("b", "candidate-b", "auto", Some(actor.clone()))
        .unwrap();
    w.event("auto").await;
    assert_eq!(
        w.status("b", "auto", Some(actor.clone())).unwrap(),
        SubmissionState::Sending
    );
    assert_eq!(w.fake.seen.lock().unwrap().len(), 2);
    complete.send(()).unwrap();
    w.event("confirm").await;
    assert_eq!(
        w.status("b", "auto", Some(actor)).unwrap(),
        SubmissionState::AlreadySent
    );
    assert_eq!(w.fake.seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn issue_submission_mode_change_does_not_upgrade_confirmation_and_auto_has_no_excerpt() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    w.seed(
        "a",
        "candidate",
        "AgentRunPanicked",
        "secret tool name at /home/test",
    );
    w.report("a", "candidate", "preview", Some(actor.clone()))
        .unwrap();
    w.event("preview").await;
    let SubmissionState::AwaitingConfirmation { preview } =
        w.status("a", "preview", Some(actor.clone())).unwrap()
    else {
        panic!("preview")
    };
    w.config(Some("auto"), Some("Example/Chosen"));
    w.confirm("a", "preview", &preview.digest, Some(actor.clone()))
        .unwrap();
    w.event("preview").await;
    assert_eq!(
        w.status("a", "preview", Some(actor.clone())).unwrap(),
        SubmissionState::Stale
    );
    assert!(w.fake.seen.lock().unwrap().is_empty());
    // A new manual activation is required after the mode change.
    w.auth_ok();
    w.create_response("https://github.com/Example/Chosen/issues/1");
    w.report("a", "candidate", "auto", Some(actor.clone()))
        .unwrap();
    w.event("auto").await;
    assert!(matches!(
        w.status("a", "auto", Some(actor)).unwrap(),
        SubmissionState::Sent {
            issue_number: 1,
            ..
        }
    ));
    let calls = w.fake.seen.lock().unwrap();
    assert_eq!(calls[1].args[3], "github.com/example/chosen");
    let body = calls[1].input.as_deref().unwrap();
    assert_eq!(body, preview.body.split("\nExcerpt").next().unwrap());
    assert!(!body.contains("/home/test") && !body.contains("secret tool name"));
}

#[tokio::test]
async fn issue_submission_preflight_failure_and_ambiguous_create_are_not_replayed() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    w.config(Some("auto"), None);
    w.seed("a", "candidate", "AgentRunPanicked", "local only");
    w.fake
        .results
        .lock()
        .unwrap()
        .push_back(ProcessResult::NotFound);
    w.report("a", "candidate", "not-installed", Some(actor.clone()))
        .unwrap();
    w.event("not-installed").await;
    assert!(
        matches!(w.status("a", "not-installed", Some(actor.clone())).unwrap(), SubmissionState::NeedsAttention { message } if message.contains("Install GitHub CLI"))
    );
    assert_eq!(w.fake.seen.lock().unwrap().len(), 1);
    w.report("a", "candidate", "not-installed", Some(actor.clone()))
        .unwrap();
    assert_eq!(w.fake.seen.lock().unwrap().len(), 1);
    w.fake
        .results
        .lock()
        .unwrap()
        .push_back(ProcessResult::Unconfirmed);
    w.report("a", "candidate", "unauthenticated", Some(actor.clone()))
        .unwrap();
    w.event("unauthenticated").await;
    let SubmissionState::NeedsAttention { message } = w
        .status("a", "unauthenticated", Some(actor.clone()))
        .unwrap()
    else {
        panic!("invalid active account must stop submission");
    };
    assert!(message.contains("gh auth login --hostname github.com"));
    {
        let seen = w.fake.seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "invalid auth must not fall back or create");
        assert_eq!(
            seen[1].args,
            ["auth", "status", "--active", "--hostname", "github.com"]
        );
        assert!(seen[1].input.is_none());
    }
    w.auth_ok();
    w.create_response("https://github.com/unexpected/destination/issues/1");
    w.report("a", "candidate", "bad-receipt", Some(actor.clone()))
        .unwrap();
    w.event("bad-receipt").await;
    assert_eq!(
        w.status("a", "bad-receipt", Some(actor.clone())).unwrap(),
        unknown()
    );
    w.config(Some("auto"), Some("example/new-repo"));
    w.seed(
        "b",
        "other-candidate",
        "AgentRunPanicked",
        "different site and project",
    );
    w.report("b", "other-candidate", "not-retried", Some(actor.clone()))
        .unwrap();
    w.event("not-retried").await;
    assert_eq!(
        w.status("b", "not-retried", Some(actor)).unwrap(),
        unknown()
    );
    assert_eq!(w.fake.seen.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn issue_submission_refuses_nonhuman_disabled_unknown_and_cross_project() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    let (authority, _lease) = test_support::local();
    for context in [
        IngressContext::unverified(person()),
        IngressContext::system(person()),
        IngressContext::new(Provenance::agent(RunId::new("agent").unwrap()), authority),
    ] {
        assert!(verified_local(&context).is_none());
        assert_eq!(
            w.status("a", "fabricated", verified_local(&context))
                .unwrap_err()
                .code,
            ErrorCode::PermissionDenied
        );
    }
    w.seed("a", "candidate", "AgentRunPanicked", "local title");
    w.config(Some("disabled"), None);
    w.report("a", "candidate", "disabled", Some(actor.clone()))
        .unwrap();
    w.event("disabled").await;
    assert_eq!(
        w.status("a", "disabled", Some(actor.clone())).unwrap(),
        SubmissionState::Disabled
    );
    w.config(Some("auto"), None);
    w.report("b", "candidate", "wrong-project", Some(actor.clone()))
        .unwrap();
    w.event("wrong-project").await;
    assert_eq!(
        w.status("b", "wrong-project", Some(actor.clone()))
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    w.seed("a", "unknown", "UnregisteredIssue", "do not publish");
    w.report("a", "unknown", "unknown", Some(actor.clone()))
        .unwrap();
    w.event("unknown").await;
    assert_eq!(
        w.status("a", "unknown", Some(actor)).unwrap(),
        SubmissionState::Unsupported
    );
    assert!(w.fake.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn issue_submission_failed_receipt_persistence_is_unknown() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    let conn = rusqlite::Connection::open(&w.service.0.database).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_receipt BEFORE UPDATE ON issue_submissions
        WHEN NEW.status='sent' BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
    )
    .unwrap();
    w.config(Some("auto"), None);
    w.seed("a", "candidate", "AgentRunPanicked", "local only");
    w.auth_ok();
    w.create_response("https://github.com/turtton/evorch/issues/12");
    w.report("a", "candidate", "faulted", Some(actor.clone()))
        .unwrap();
    w.event("faulted").await;
    assert_eq!(
        w.status("a", "faulted", Some(actor.clone())).unwrap(),
        unknown()
    );
    w.report("a", "candidate", "again", Some(actor.clone()))
        .unwrap();
    w.event("again").await;
    assert_eq!(w.status("a", "again", Some(actor)).unwrap(), unknown());
    assert_eq!(w.fake.seen.lock().unwrap().len(), 2);
}
