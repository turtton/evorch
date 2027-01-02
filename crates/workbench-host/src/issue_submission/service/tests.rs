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
    /// What `gh --version` prints; the real shape of 2.106.0 unless a test sets another.
    version: Mutex<Option<ProcessResult>>,
    version_calls: std::sync::atomic::AtomicUsize,
    seen: Mutex<Vec<Spec>>,
    results: Mutex<VecDeque<ProcessResult>>,
    create_gate: Mutex<Option<CreateGate>>,
    auth_gate: Mutex<Option<CreateGate>>,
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
        mut stop: tokio::sync::watch::Receiver<bool>,
    ) -> ProcessResult {
        if spec.args[0] == "--version" {
            self.version_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return self.version.lock().unwrap().take().unwrap_or_else(|| {
                ProcessResult::Completed(
                    b"gh version 2.106.0 (2026-11-25)\nhttps://github.com/cli/cli/releases/tag/v2.106.0\n"
                        .to_vec(),
                )
            });
        }
        let gate = match spec.args[0].as_str() {
            "issue" => self.create_gate.lock().unwrap().take(),
            "auth" => self.auth_gate.lock().unwrap().take(),
            _ => None,
        };
        self.seen.lock().unwrap().push(spec);
        if let Some(gate) = gate {
            gate.entered.send(()).unwrap();
            // Like the real runner, a stop ends a process that never answers.
            tokio::select! {
                released = gate.release => released.unwrap(),
                _ = stop.wait_for(|stopped| *stopped) => return ProcessResult::Unconfirmed,
            }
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
    /// Whether the pretend `PATH` has a `gh`.
    gh_present: Arc<std::sync::atomic::AtomicBool>,
}

fn signed_in_json(login: &str) -> Vec<u8> {
    format!(
        r#"{{"hosts":{{"github.com":[{{"state":"success","active":true,"host":"github.com","login":"{login}","tokenSource":"keyring","scopes":"repo","gitProtocol":"https"}}]}}}}"#
    )
    .into_bytes()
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
        let world = Self::open(tempfile::tempdir().unwrap(), "epoch-test");
        world.config(None, None);
        world
    }

    fn open(dir: tempfile::TempDir, epoch: &str) -> Self {
        Self::open_with(dir, epoch, true)
    }

    fn open_with(dir: tempfile::TempDir, epoch: &str, collector_enabled: bool) -> Self {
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
        let gh_present = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let events = projection
            .subscribe_with_snapshot(&Subscribe {
                scope: SubscriptionScope::All,
                after: None,
            })
            .unwrap();
        Self {
            service: IssueSubmission(Arc::new(Shared {
                config_dir: dir.path().into(),
                collector_enabled,
                database: cfg.db_path,
                storage: storage.handle(),
                slug: Arc::new(|path| path.file_name().unwrap().to_string_lossy().into_owned()),
                redactor: SecretRedactor::with_known_values([KNOWN.into()]),
                version: "0.1.0 (linux/x86_64)".into(),
                epoch: epoch.into(),
                runner: fake.clone(),
                tasks: AreaTasks::new(handle),
                projection: projection.source("improvement").unwrap(),
                transient: Mutex::new(Transient::default()),
                active: Mutex::new(HashSet::new()),
                gh_status: Mutex::new(GhCache::default()),
                gh_on_path: {
                    let present = gh_present.clone();
                    Arc::new(move || present.load(std::sync::atomic::Ordering::SeqCst))
                },
            })),
            fake,
            gate: HostRestartGate::default(),
            _storage: storage,
            _projection: projection,
            events,
            dir,
            gh_present,
        }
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
                expected_account: None,
            },
            actor,
            None,
            self.permit(),
        )
    }

    fn restart(self) -> Self {
        let Self {
            dir,
            _storage,
            service,
            ..
        } = self;
        drop(service);
        _storage.close();
        Self::open(dir, "new-epoch")
    }

    fn ledger_connection(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.service.0.database).unwrap()
    }

    fn get(
        &self,
        project: &str,
        reference: &str,
        actor: Option<VerifiedLocal>,
    ) -> Result<SubmissionView, WorkbenchError> {
        self.service.status(
            &GetIssueSubmission {
                project: pid(project),
                draft_ref: id(reference),
            },
            actor,
            None,
        )
    }

    fn resolve(
        &self,
        resolve: ResolveIssueSubmission,
        actor: Option<VerifiedLocal>,
    ) -> Result<SubmissionView, WorkbenchError> {
        self.service.resolve(resolve, actor, self.permit())
    }

    async fn resolution_event(&mut self, reference: &str) {
        loop {
            if let UiEvent::Improvement(ImprovementEvent::IssueSubmissionChanged { draft_ref }) =
                self.events.recv().await.unwrap().event
                && draft_ref.as_str() == reference
            {
                return;
            }
        }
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
                None,
            )?
            .state
            .expect("settled"))
    }

    fn auth_ok(&self) {
        self.signed_in("alice");
    }

    /// `gh auth status --json hosts` of a working login (the shape 2.106.0 printed).
    fn signed_in(&self, login: &str) {
        self.fake
            .results
            .lock()
            .unwrap()
            .push_back(ProcessResult::Completed(signed_in_json(login)));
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
    w.auth_ok();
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
        [
            "auth",
            "status",
            "--active",
            "--hostname",
            "github.com",
            "--json",
            "hosts"
        ]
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
async fn issue_submission_mode_change_does_not_upgrade_confirmation_and_auto_still_asks() {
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
    // `auto` is no longer a way past the confirmation: a new report waits for a person, shows
    // the same text a confirmation-mode report shows, and sends exactly those bytes.
    w.report("a", "candidate", "auto", Some(actor.clone()))
        .unwrap();
    w.event("auto").await;
    let SubmissionState::AwaitingConfirmation { preview } =
        w.status("a", "auto", Some(actor.clone())).unwrap()
    else {
        panic!("auto must still ask for a confirmation")
    };
    assert!(w.fake.seen.lock().unwrap().is_empty());
    assert!(preview.body.contains("Excerpt (local evidence)"));
    w.auth_ok();
    w.create_response("https://github.com/Example/Chosen/issues/1");
    w.confirm("a", "auto", &preview.digest, Some(actor.clone()))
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
    assert_eq!(calls[1].input.as_deref(), Some(preview.body.as_str()));
}

/// Report a candidate and confirm what it shows, as a person would.
async fn report_and_confirm(
    w: &mut World,
    candidate: &str,
    reference: &str,
    actor: &VerifiedLocal,
) {
    let shown = preview(w, "a", candidate, reference, actor).await;
    w.confirm("a", reference, &shown.digest, Some(actor.clone()))
        .unwrap();
    w.event(reference).await;
}

#[tokio::test]
async fn issue_submission_preflight_failure_and_ambiguous_create_are_not_replayed() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    w.config(Some("auto"), None);
    w.seed("a", "candidate", "AgentRunPanicked", "local only");
    *w.fake.version.lock().unwrap() = Some(ProcessResult::NotFound);
    report_and_confirm(&mut w, "candidate", "not-installed", &actor).await;
    assert!(
        matches!(w.status("a", "not-installed", Some(actor.clone())).unwrap(), SubmissionState::NeedsAttention { message } if message.contains("Install GitHub CLI"))
    );
    assert!(w.fake.seen.lock().unwrap().is_empty());
    w.report("a", "candidate", "not-installed", Some(actor.clone()))
        .unwrap();
    assert!(w.fake.seen.lock().unwrap().is_empty());
    w.fake
        .results
        .lock()
        .unwrap()
        .push_back(ProcessResult::Unconfirmed);
    report_and_confirm(&mut w, "candidate", "unauthenticated", &actor).await;
    let SubmissionState::NeedsAttention { message } = w
        .status("a", "unauthenticated", Some(actor.clone()))
        .unwrap()
    else {
        panic!("invalid active account must stop submission");
    };
    assert!(message.contains("not signed in as the account shown on the confirmation screen"));
    {
        let seen = w.fake.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "invalid auth must not fall back or create");
        assert_eq!(
            seen[0].args,
            [
                "auth",
                "status",
                "--active",
                "--hostname",
                "github.com",
                "--json",
                "hosts"
            ]
        );
        assert!(seen[0].input.is_none());
    }
    w.auth_ok();
    w.create_response("https://github.com/unexpected/destination/issues/1");
    report_and_confirm(&mut w, "candidate", "bad-receipt", &actor).await;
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
    assert_eq!(w.fake.seen.lock().unwrap().len(), 3);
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
    report_and_confirm(&mut w, "candidate", "faulted", &actor).await;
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

fn resolution(
    project: &str,
    reference: &str,
    operation: &str,
    attempt: &str,
    decision: ResolutionDecision,
) -> ResolveIssueSubmission {
    ResolveIssueSubmission {
        operation_id: id(operation),
        project: pid(project),
        draft_ref: id(reference),
        expected_attempt_id: id(attempt),
        decision,
    }
}

fn fences(conn: &rusqlite::Connection) -> Vec<String> {
    conn.prepare("SELECT json_array(producer, problem_key, draft_ref, attempt_id, core_epoch, status, repository, issue_number, issue_url, failure) FROM issue_submissions ORDER BY producer, problem_key").unwrap()
        .query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
}

fn audit_count(conn: &rusqlite::Connection) -> usize {
    conn.query_row(
        "SELECT count(*) FROM issue_submission_resolutions",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

async fn preview(
    w: &mut World,
    project: &str,
    candidate: &str,
    reference: &str,
    actor: &VerifiedLocal,
) -> IssuePreview {
    w.report(project, candidate, reference, Some(actor.clone()))
        .unwrap();
    w.event(reference).await;
    let SubmissionState::AwaitingConfirmation { preview } =
        w.status(project, reference, Some(actor.clone())).unwrap()
    else {
        panic!("expected preview")
    };
    preview
}

#[tokio::test]
async fn issue_submission_replacement_refuses_old_confirm_and_preserves_claimed_attempt() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    w.seed("a", "candidate", "AgentRunPanicked", "local only");
    let first = preview(&mut w, "a", "candidate", "first", &actor).await;
    let next = preview(&mut w, "a", "candidate", "next", &actor).await;
    assert_eq!(
        w.confirm("a", "first", &first.digest, Some(actor.clone()))
            .unwrap()
            .state,
        Some(SubmissionState::Stale)
    );
    assert!(w.fake.seen.lock().unwrap().is_empty());
    let (entered, created) = tokio::sync::oneshot::channel();
    let (complete, release) = tokio::sync::oneshot::channel();
    *w.fake.create_gate.lock().unwrap() = Some(CreateGate { entered, release });
    w.auth_ok();
    w.create_response("https://github.com/turtton/evorch/issues/9");
    w.confirm("a", "next", &next.digest, Some(actor.clone()))
        .unwrap();
    created.await.unwrap();
    let conn = w.ledger_connection();
    let attempt: String = conn
        .query_row("SELECT attempt_id FROM issue_submissions", [], |r| r.get(0))
        .unwrap();
    let prior = fences(&conn);
    assert!(
        w.get("a", "next", Some(actor.clone()))
            .unwrap()
            .resolution
            .is_none()
    );
    assert_eq!(
        w.resolve(
            resolution(
                "a",
                "next",
                "active",
                &attempt,
                ResolutionDecision::NotCreated
            ),
            Some(actor.clone())
        )
        .unwrap_err()
        .code,
        ErrorCode::Conflict
    );
    assert_eq!(fences(&conn), prior);
    assert_eq!(audit_count(&conn), 0);
    assert_eq!(w.fake.seen.lock().unwrap().len(), 2);
    w.report("a", "candidate", "third", Some(actor.clone()))
        .unwrap();
    w.event("third").await;
    assert!(
        conn.query_row(
            "SELECT snapshot IS NULL FROM issue_submission_drafts WHERE draft_ref='next'",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap()
    );
    assert_eq!(fences(&conn), prior);
    complete.send(()).unwrap();
    w.event("next").await;
    assert!(matches!(
        w.status("a", "next", Some(actor.clone())).unwrap(),
        SubmissionState::Sent {
            issue_number: 9,
            ..
        }
    ));
    assert_eq!(
        w.status("a", "third", Some(actor)).unwrap(),
        SubmissionState::AlreadySent
    );
    assert_eq!(
        w.fake
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|spec| spec.args[0] == "issue")
            .count(),
        1
    );
}

#[tokio::test]
async fn issue_submission_reopens_pruned_fences_and_never_recreates_replayed_previews() {
    let (actor, _lease) = actor();
    for outcome in ["sending", "unknown", "sent"] {
        let mut w = World::new();
        for (project, candidate) in [("a", "candidate-a"), ("b", "candidate-b")] {
            w.seed(project, candidate, "AgentRunPanicked", "local only");
        }
        let original = preview(&mut w, "a", "candidate-a", "original", &actor).await;
        let conn = w.ledger_connection();
        conn.execute("INSERT INTO issue_submissions (producer,problem_key,draft_ref,attempt_id,core_epoch,status,repository,issue_number,issue_url) SELECT producer,problem_key,draft_ref,'saved','epoch-test',?1,'turtton/evorch',?2,?3 FROM issue_submission_drafts WHERE draft_ref='original'",
            rusqlite::params![outcome, (outcome == "sent").then_some("10"), (outcome == "sent").then_some("https://github.com/turtton/evorch/issues/10")]).unwrap();
        w.report("a", "candidate-a", "replacement", Some(actor.clone()))
            .unwrap();
        w.event("replacement").await;
        assert!(
            conn.query_row(
                "SELECT snapshot IS NULL FROM issue_submission_drafts WHERE draft_ref='original'",
                [],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
        );
        let mut w = w.restart();
        w.config(Some("auto"), Some("changed/repo"));
        let expected = if outcome == "sent" {
            SubmissionState::AlreadySent
        } else {
            unknown()
        };
        for replayed in [
            w.report("a", "candidate-a", "original", Some(actor.clone())),
            w.confirm("a", "original", &original.digest, Some(actor.clone())),
        ] {
            let state = replayed.unwrap().state.unwrap();
            assert!(
                state == unknown()
                    || matches!(
                        state,
                        SubmissionState::Sent {
                            issue_number: 10,
                            ..
                        }
                    )
            );
        }
        w.report("b", "candidate-b", "cross-scope", Some(actor.clone()))
            .unwrap();
        w.event("cross-scope").await;
        let cross_scope = w.get("b", "cross-scope", Some(actor.clone())).unwrap();
        assert_eq!(cross_scope.state, Some(expected));
        assert!(cross_scope.resolution.is_none());
        assert!(
            conn.query_row(
                "SELECT snapshot IS NULL FROM issue_submission_drafts WHERE draft_ref='original'",
                [],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
        );
        assert!(w.fake.seen.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn issue_submission_migration_preserves_all_fences_scope_and_report_replay() {
    let w = World::new();
    let (actor, _lease) = actor();
    let owner = scope(&actor, &pid("a"));
    w.seed("a", "candidate", "AgentRunPanicked", "local only");
    let World {
        dir,
        _storage,
        service,
        ..
    } = w;
    drop(service);
    _storage.close();
    let conn = rusqlite::Connection::open(dir.path().join("test.sqlite")).unwrap();
    conn.execute_batch(concat!(
        include_str!("../../../../storage/undo/undo_v138.sql"),
        include_str!("../../../../storage/undo/undo_v137.sql"),
        include_str!("../../../../storage/undo/undo_v135.sql"),
        include_str!("../../../../storage/undo/undo_v134.sql"),
        include_str!("../../../../storage/undo/undo_v133.sql"),
        include_str!("../../../../storage/undo/undo_v132.sql"),
        include_str!("../../../../storage/undo/undo_v131.sql"),
        include_str!("../../../../storage/undo/undo_v130.sql"),
        include_str!("../../../../storage/undo/undo_v129.sql"),
        include_str!("../../../../storage/undo/undo_v128.sql"),
        include_str!("../../../../storage/undo/undo_v127.sql"),
        include_str!("../../../../storage/undo/undo_v126.sql"),
        include_str!("../../../../storage/undo/undo_v125.sql"),
        include_str!("../../../../storage/undo/undo_v124.sql"),
        include_str!("../../../../storage/undo/undo_v123.sql"),
        include_str!("../../../../storage/undo/undo_v122.sql"),
        include_str!("../../../../storage/undo/undo_v121.sql"),
        include_str!("../../../../storage/undo/undo_v120.sql"),
        include_str!("../../../../storage/undo/undo_v119.sql"),
        include_str!("../../../../storage/undo/undo_v118.sql"),
        include_str!("../../../../storage/undo/undo_v117.sql"),
        include_str!("../../../../storage/undo/undo_v116.sql"),
        include_str!("../../../../storage/undo/undo_v115.sql"),
        include_str!("../../../../storage/undo/undo_v114.sql"),
        include_str!("../../../../storage/undo/undo_v113.sql"),
        include_str!("../../../../storage/undo/undo_v112.sql"),
        include_str!("../../../../storage/undo/undo_v111.sql"),
        include_str!("../../../../storage/undo/undo_v110.sql"),
        include_str!("../../../../storage/undo/undo_v109.sql"),
        include_str!("../../../../storage/undo/undo_v108.sql"),
        include_str!("../../../../storage/undo/undo_v107.sql")
    ))
    .unwrap();
    conn.execute_batch(include_str!("../../../../storage/undo/undo_v106.sql"))
        .unwrap();
    conn.execute_batch(include_str!("../../../../storage/undo/undo_v105.sql"))
        .unwrap();
    conn.execute_batch(include_str!("../../../../storage/undo/undo_v104.sql"))
        .unwrap();
    conn.execute_batch(include_str!("../../../../storage/undo/undo_v103.sql"))
        .unwrap();
    conn.execute_batch(include_str!("../../../../storage/undo/undo_v102.sql"))
        .unwrap();
    conn.execute_batch(include_str!("../../../../storage/undo/undo_v101.sql"))
        .unwrap();
    conn.execute_batch(include_str!("../../../../storage/undo/undo_v100.sql"))
        .unwrap();
    conn.execute_batch(include_str!("../../../../storage/undo/undo_v99.sql"))
        .unwrap();
    conn.pragma_update(None, "user_version", 98).unwrap();
    let statuses = ["sending", "unknown", "sent", "not_sent"];
    for status in statuses {
        conn.execute("INSERT INTO issue_submission_drafts (draft_ref,principal_method,principal_subject,project_scope,producer,problem_key,digest,snapshot,attempted) VALUES (?1,?2,?3,'a','migration-fixture',?1,'digest','legacy preview',1)", rusqlite::params![status, owner.principal_method, owner.principal_subject]).unwrap();
        conn.execute("INSERT INTO issue_submissions (producer,problem_key,draft_ref,attempt_id,core_epoch,status,repository,issue_number,issue_url,failure) VALUES ('migration-fixture',?1,?1,?1,'old',?1,'owner/repo',?2,?3,?4)", rusqlite::params![status, (status == "sent").then_some("4"), (status == "sent").then_some("https://github.com/owner/repo/issues/4"), (status == "not_sent").then_some("stale")]).unwrap();
    }
    let before = fences(&conn);
    let w = World::open(dir, "new-epoch");
    w.config(Some("auto"), None);
    for (index, status) in statuses.iter().enumerate() {
        let same = w.get("a", status, Some(actor.clone())).unwrap();
        let replay = w
            .report("a", "candidate", status, Some(actor.clone()))
            .unwrap();
        assert_eq!(same, replay);
        assert_ne!(replay.state, None);
        assert_eq!(
            w.get("b", status, Some(actor.clone())).unwrap_err().code,
            ErrorCode::NotFound
        );
        assert!(conn.query_row("SELECT snapshot IS NULL AND attempted=1 AND creation_order=?2 FROM issue_submission_drafts WHERE draft_ref=?1", rusqlite::params![status, index + 1], |r| r.get::<_, bool>(0)).unwrap());
    }
    assert_eq!(fences(&conn), before);
    assert!(w.fake.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn issue_submission_resolves_either_old_epoch_outcome_without_claim_or_runner() {
    let (actor, _lease) = actor();
    for created in [true, false] {
        let mut w = World::new();
        w.seed("a", "candidate", "AgentRunPanicked", "local only");
        w.seed(
            "b",
            "candidate-b",
            "AgentRunPanicked",
            "different local detail",
        );
        let original = preview(&mut w, "a", "candidate", "original", &actor).await;
        let other = preview(&mut w, "b", "candidate-b", "other", &actor).await;
        let conn = w.ledger_connection();
        let stored = w
            .service
            .0
            .load(&scope(&actor, &pid("a")), &id("original"))
            .unwrap()
            .unwrap();
        let draft = stored.draft.unwrap();
        assert_eq!(
            w.service
                .0
                .storage
                .claim_issue(ledger::ClaimRequest {
                    scope: draft.scope,
                    draft_ref: draft.draft_ref,
                    digest: draft.digest,
                    attempt: ledger::Attempt {
                        id: "old-attempt".into(),
                        epoch: w.service.0.epoch.clone()
                    },
                    setup: None,
                })
                .unwrap(),
            ledger::Claim::Acquired
        );
        w.report("a", "candidate", "replacement", Some(actor.clone()))
            .unwrap();
        w.event("replacement").await;
        assert!(
            conn.query_row(
                "SELECT snapshot IS NULL FROM issue_submission_drafts WHERE draft_ref='original'",
                [],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
        );
        let mut w = w.restart();
        w.config(Some("confirm"), Some("changed/repo"));
        let target = w
            .get("a", "original", Some(actor.clone()))
            .unwrap()
            .resolution
            .unwrap();
        assert_eq!(target.attempt_id, id("old-attempt"));
        assert_eq!(target.repository, "github.com/turtton/evorch");
        assert_eq!(
            w.get("a", "replacement", Some(actor.clone()))
                .unwrap()
                .resolution,
            Some(target)
        );
        assert!(
            w.get("b", "other", Some(actor.clone()))
                .unwrap()
                .resolution
                .is_none()
        );
        let decision = if created {
            ResolutionDecision::Created {
                issue_url: "https://github.com/turtton/evorch/issues/13".into(),
            }
        } else {
            ResolutionDecision::NotCreated
        };
        let command = resolution("a", "replacement", "resolved", "old-attempt", decision);
        let prior = fences(&conn);
        let (revoked, lease) = self::actor();
        lease.revoke();
        for unverified in [None, Some(revoked)] {
            assert_eq!(
                w.resolve(command.clone(), unverified).unwrap_err().code,
                ErrorCode::PermissionDenied
            );
        }
        let (authority, _lease) = test_support::local();
        for context in [
            IngressContext::system(person()),
            IngressContext::unverified(person()),
            IngressContext::new(Provenance::agent(RunId::new("agent").unwrap()), authority),
        ] {
            assert_eq!(
                w.resolve(command.clone(), verified_local(&context))
                    .unwrap_err()
                    .code,
                ErrorCode::PermissionDenied
            );
        }
        assert_eq!(
            w.resolve(
                resolution(
                    "b",
                    "other",
                    "elsewhere",
                    "old-attempt",
                    ResolutionDecision::NotCreated
                ),
                Some(actor.clone())
            )
            .unwrap_err()
            .code,
            ErrorCode::NotFound
        );
        assert_eq!(
            w.resolve(
                resolution(
                    "a",
                    "original",
                    "old-screen",
                    "obsolete-attempt",
                    ResolutionDecision::NotCreated
                ),
                Some(actor.clone())
            )
            .unwrap_err()
            .code,
            ErrorCode::Conflict
        );
        for url in [
            "https://github.com/changed/repo/issues/1",
            "https://github.com/turtton/evorch/pull/1",
            "https://github.com/turtton/evorch/issues/2?hello",
            "https://github.com/turtton/evorch/issues/0",
        ] {
            assert_eq!(
                w.resolve(
                    resolution(
                        "a",
                        "original",
                        "bad-url",
                        "old-attempt",
                        ResolutionDecision::Created {
                            issue_url: url.into()
                        }
                    ),
                    Some(actor.clone())
                )
                .unwrap_err()
                .code,
                ErrorCode::InvalidRequest
            );
        }
        assert_eq!(fences(&conn), prior);
        assert_eq!(audit_count(&conn), 0);
        w.resolve(command.clone(), Some(actor.clone())).unwrap();
        w.resolution_event("replacement").await;
        assert_eq!(audit_count(&conn), 1);
        let state = w.get("a", "replacement", Some(actor.clone())).unwrap();
        assert!(state.resolution.is_none());
        assert_eq!(w.resolve(command, Some(actor.clone())).unwrap(), state);
        if created {
            assert_eq!(state.state, Some(SubmissionState::AlreadySent));
            assert!(matches!(
                w.get("a", "original", Some(actor.clone())).unwrap().state,
                Some(SubmissionState::Sent {
                    issue_number: 13,
                    ..
                })
            ));
            assert_eq!(
                w.status("b", "other", Some(actor.clone())).unwrap(),
                SubmissionState::AlreadySent
            );
            assert_eq!(
                w.resolve(
                    resolution(
                        "a",
                        "original",
                        "already-sent",
                        "old-attempt",
                        ResolutionDecision::NotCreated
                    ),
                    Some(actor.clone())
                )
                .unwrap_err()
                .code,
                ErrorCode::Conflict
            );
            assert!(conn.query_row("SELECT repository='turtton/evorch' AND issue_number='13' AND issue_url='https://github.com/turtton/evorch/issues/13' FROM issue_submission_resolutions", [], |r| r.get::<_, bool>(0)).unwrap());
        } else {
            assert_eq!(state.state, Some(SubmissionState::Stale));
            for (project, candidate, reference, digest) in [
                ("a", "candidate", "original", &original.digest),
                ("b", "candidate-b", "other", &other.digest),
            ] {
                assert_eq!(
                    w.report(project, candidate, reference, Some(actor.clone()))
                        .unwrap()
                        .state,
                    Some(SubmissionState::Stale)
                );
                assert_eq!(
                    w.confirm(project, reference, digest, Some(actor.clone()))
                        .unwrap()
                        .state,
                    Some(SubmissionState::Stale)
                );
            }
            assert!(w.fake.seen.lock().unwrap().is_empty());
            let fresh = preview(&mut w, "a", "candidate", "fresh", &actor).await;
            assert_eq!(fresh.repository, "github.com/changed/repo");
            w.auth_ok();
            w.create_response("https://github.com/changed/repo/issues/14");
            w.confirm("a", "fresh", &fresh.digest, Some(actor.clone()))
                .unwrap();
            w.event("fresh").await;
            assert!(matches!(
                w.status("a", "fresh", Some(actor.clone())).unwrap(),
                SubmissionState::Sent {
                    issue_number: 14,
                    ..
                }
            ));
        }
        assert_eq!(
            w.fake.seen.lock().unwrap().len(),
            if created { 0 } else { 2 }
        );
    }
}

#[tokio::test]
async fn issue_submission_failed_finish_and_fallback_keep_current_epoch_fence() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    let conn = w.ledger_connection();
    conn.execute_batch(
        "CREATE TABLE finish_attempts (status TEXT);
        CREATE TRIGGER fail_finish BEFORE UPDATE ON issue_submissions BEGIN
            INSERT INTO finish_attempts VALUES (NEW.status);
            SELECT RAISE(IGNORE);
        END",
    )
    .unwrap();
    w.config(Some("auto"), None);
    w.seed("a", "candidate", "AgentRunPanicked", "local only");
    w.auth_ok();
    w.create_response("https://github.com/turtton/evorch/issues/15");
    report_and_confirm(&mut w, "candidate", "faulted", &actor).await;
    let attempts = || {
        conn.prepare("SELECT status FROM finish_attempts ORDER BY rowid")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(attempts(), ["sent", "unknown"]);
    let prior = fences(&conn);
    let attempt: String = conn.query_row("SELECT attempt_id FROM issue_submissions WHERE status='sending' AND core_epoch='epoch-test'", [], |r| r.get(0)).unwrap();
    let view = w.get("a", "faulted", Some(actor.clone())).unwrap();
    assert_eq!(view.state, Some(unknown()));
    assert!(view.resolution.is_none());
    assert_eq!(
        w.resolve(
            resolution(
                "a",
                "faulted",
                "resolve",
                &attempt,
                ResolutionDecision::NotCreated
            ),
            Some(actor)
        )
        .unwrap_err()
        .code,
        ErrorCode::Conflict
    );
    assert_eq!(fences(&conn), prior);
    assert_eq!(audit_count(&conn), 0);
    assert_eq!(w.fake.seen.lock().unwrap().len(), 2);
}

mod manual;
mod setup;
