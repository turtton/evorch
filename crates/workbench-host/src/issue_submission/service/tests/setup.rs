use super::*;
use crate::issue_submission::SetupIdentity;
use issue_report::{
    IssueDraftInput, PublicFacts, ReportTopic, Severity, TopicFacts, registry::SetupProblemClass,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use workbench_protocol::namespaces::improvement::submission::PrepareSetupIssue;

pub(super) const SUMMARY: &str = "summary-1";
pub(super) const SUMMARY_TEXT: &str = "evorch 0.1.0\nProvider: none configured";

/// Stands in for the host's setup diagnostics: it knows one summary, and the
/// test decides whether its evidence is still current.
pub(super) struct FakeSource {
    current: AtomicBool,
    live: Arc<AtomicBool>,
    reportable: AtomicBool,
    grants: AtomicUsize,
}

impl FakeSource {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            current: AtomicBool::new(true),
            live: Arc::new(AtomicBool::new(true)),
            reportable: AtomicBool::new(true),
            grants: AtomicUsize::new(0),
        })
    }

    fn grant(&self) -> SetupGrant {
        self.grants.fetch_add(1, Ordering::SeqCst);
        let input = self.reportable.load(Ordering::SeqCst).then(|| {
            IssueDraftInput::new(
                ReportTopic::SetupDiagnostic {
                    class: SetupProblemClass::ProviderAuth,
                },
                PublicFacts {
                    severity: Severity::Error,
                    occurrences: std::num::NonZeroU64::MIN,
                    topic_facts: TopicFacts::None {},
                },
                None,
            )
            .unwrap()
        });
        let live = self.live.clone();
        SetupGrant::new(
            SetupIdentity {
                summary_ref: SUMMARY.into(),
                fingerprint: "fingerprint".into(),
                selected: false,
            },
            input,
            Arc::new(move || live.load(Ordering::SeqCst)),
            None,
        )
    }
}

impl SetupSource for FakeSource {
    fn summary_text(
        &self,
        _: &VerifiedConnection,
        summary_ref: &OperationId,
    ) -> Result<String, WorkbenchError> {
        if summary_ref.as_str() != SUMMARY {
            return Err(not_found());
        }
        Ok(SUMMARY_TEXT.into())
    }

    fn grant(
        &self,
        _: &VerifiedConnection,
        summary_ref: &OperationId,
    ) -> Result<Option<SetupGrant>, WorkbenchError> {
        if summary_ref.as_str() != SUMMARY {
            return Err(not_found());
        }
        Ok(self.current.load(Ordering::SeqCst).then(|| self.grant()))
    }

    fn verify(&self, _: &VerifiedConnection, binding: &SetupBinding) -> Option<SetupGrant> {
        (binding.summary_ref == SUMMARY && self.current.load(Ordering::SeqCst))
            .then(|| self.grant())
            .filter(|grant| grant.identity.fingerprint == binding.fingerprint)
    }
}

impl World {
    fn setup_config(&self, collector: bool, mode: Option<&str>) {
        let mut text = format!("version = 3\n[self_improvement]\nenabled = {collector}\n");
        if let Some(mode) = mode {
            text.push_str(&format!("[issue_submission]\nmode = '{mode}'\n"));
        }
        std::fs::write(self.dir.path().join("config.toml"), text).unwrap();
    }

    fn setup_settings(&self) -> String {
        self.service.setup_reporting().unwrap().settings_digest
    }

    fn prepare_request(&self, reference: &str, summary: &str, expected: &str) -> PrepareSetupIssue {
        PrepareSetupIssue {
            operation_id: id(reference),
            summary_ref: id(summary),
            expected_settings: expected.into(),
        }
    }

    fn prepare(
        &self,
        source: &Arc<FakeSource>,
        request: PrepareSetupIssue,
        actor: Option<VerifiedLocal>,
    ) -> Result<SubmissionView, WorkbenchError> {
        let source: Arc<dyn SetupSource> = source.clone();
        self.service
            .prepare_only(request, actor, source, self.permit())
    }

    fn setup_status(
        &self,
        source: &Arc<FakeSource>,
        reference: &str,
        actor: &VerifiedLocal,
    ) -> Result<SubmissionView, WorkbenchError> {
        let source: Arc<dyn SetupSource> = source.clone();
        self.service.status(
            &GetIssueSubmission {
                project: crate::setup::project(),
                draft_ref: id(reference),
            },
            Some(actor.clone()),
            Some(source),
        )
    }

    fn setup_confirm(
        &self,
        source: &Arc<FakeSource>,
        reference: &str,
        digest: &str,
        actor: &VerifiedLocal,
    ) -> Result<SubmissionView, WorkbenchError> {
        let source: Arc<dyn SetupSource> = source.clone();
        self.service.confirm(
            ConfirmIssueSubmission {
                operation_id: id("setup-confirm"),
                project: crate::setup::project(),
                draft_ref: id(reference),
                expected_digest: digest.into(),
                expected_account: None,
            },
            Some(actor.clone()),
            Some(source),
            self.permit(),
        )
    }
}

async fn prepared(
    w: &mut World,
    source: &Arc<FakeSource>,
    actor: &VerifiedLocal,
    reference: &str,
) -> IssuePreview {
    let expected = w.setup_settings();
    let request = w.prepare_request(reference, SUMMARY, &expected);
    assert_eq!(
        w.prepare(source, request, Some(actor.clone()))
            .unwrap()
            .state,
        None
    );
    w.event(reference).await;
    let SubmissionState::AwaitingConfirmation { preview } = w
        .setup_status(source, reference, actor)
        .unwrap()
        .state
        .unwrap()
    else {
        panic!("expected a setup preview");
    };
    preview
}

fn no_process(w: &World) {
    assert!(w.fake.seen.lock().unwrap().is_empty());
}

#[test]
fn the_setup_producer_name_is_the_ledgers_setup_producer() {
    assert_eq!(
        issue_report::registry::Producer::SetupSupport.as_str(),
        SETUP_PRODUCER
    );
}

#[tokio::test]
async fn setup_prepare_under_auto_settings_saves_a_confirmation_draft_and_runs_no_process() {
    let mut w = World::new();
    w.setup_config(true, Some("auto"));
    let (actor, _lease) = actor();
    let source = FakeSource::new();
    let _ = prepared(&mut w, &source, &actor, "setup-draft").await;
    no_process(&w);
    let conn = w.ledger_connection();
    assert!(fences(&conn).is_empty());
    let drafts = |conn: &rusqlite::Connection| -> i64 {
        conn.query_row("SELECT count(*) FROM issue_submission_drafts", [], |r| {
            r.get(0)
        })
        .unwrap()
    };
    assert_eq!(drafts(&conn), 1);
    // Asking again, in any number, changes nothing and runs nothing.
    let expected = w.setup_settings();
    for _ in 0..3 {
        let again = w
            .prepare(
                &source,
                w.prepare_request("setup-draft", SUMMARY, &expected),
                Some(actor.clone()),
            )
            .unwrap();
        assert!(matches!(
            again.state,
            Some(SubmissionState::AwaitingConfirmation { .. })
        ));
        assert!(w.setup_status(&source, "setup-draft", &actor).is_ok());
    }
    assert_eq!(drafts(&conn), 1);
    no_process(&w);
    assert!(fences(&conn).is_empty());
}

#[tokio::test]
async fn only_the_confirmed_exact_preview_is_sent_and_only_once() {
    let mut w = World::new();
    w.setup_config(false, Some("auto"));
    let (actor, _lease) = actor();
    let source = FakeSource::new();
    let preview = prepared(&mut w, &source, &actor, "setup-draft").await;
    assert_eq!(
        w.setup_confirm(&source, "setup-draft", &"0".repeat(64), &actor)
            .unwrap()
            .state,
        Some(SubmissionState::Stale)
    );
    no_process(&w);
    let (entered, created) = tokio::sync::oneshot::channel();
    let (complete, release) = tokio::sync::oneshot::channel();
    *w.fake.create_gate.lock().unwrap() = Some(CreateGate { entered, release });
    w.auth_ok();
    w.create_response("https://github.com/turtton/evorch/issues/41");
    w.setup_confirm(&source, "setup-draft", &preview.digest, &actor)
        .unwrap();
    created.await.unwrap();
    // A second, concurrent confirmation of the same preview cannot send again.
    w.setup_confirm(&source, "setup-draft", &preview.digest, &actor)
        .unwrap();
    complete.send(()).unwrap();
    w.event("setup-draft").await;
    assert!(matches!(
        w.setup_status(&source, "setup-draft", &actor)
            .unwrap()
            .state,
        Some(SubmissionState::Sent {
            issue_number: 41,
            ..
        })
    ));
    let calls = w.fake.seen.lock().unwrap();
    assert_eq!(calls.len(), 2, "one auth check and one create");
    assert_eq!(calls[0].args[0], "auth");
    assert_eq!(calls[1].args[0], "issue");
    assert_eq!(calls[1].args[3], preview.repository);
    assert_eq!(calls[1].args[5], preview.title);
    assert_eq!(calls[1].input.as_deref(), Some(preview.body.as_str()));
}

#[tokio::test]
async fn setup_evidence_that_changed_withdraws_the_preview_and_blocks_every_send_step() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    let source = FakeSource::new();
    let preview = prepared(&mut w, &source, &actor, "stale-status").await;

    source.current.store(false, Ordering::SeqCst);
    let SubmissionView { state, .. } = w.setup_status(&source, "stale-status", &actor).unwrap();
    assert_eq!(
        state,
        Some(SubmissionState::Stale),
        "a transient preview must not outlive the evidence"
    );
    assert_eq!(
        w.setup_confirm(&source, "stale-status", &preview.digest, &actor)
            .unwrap()
            .state,
        Some(SubmissionState::Stale)
    );
    no_process(&w);
    assert!(fences(&w.ledger_connection()).is_empty());

    // The evidence is still known, but the ledger-side proof has lapsed: the
    // claim is refused, so no process starts either.
    source.current.store(true, Ordering::SeqCst);
    source.live.store(false, Ordering::SeqCst);
    w.setup_confirm(&source, "stale-status", &preview.digest, &actor)
        .unwrap();
    w.event("stale-status").await;
    no_process(&w);
    assert!(fences(&w.ledger_connection()).is_empty());
}

#[tokio::test]
async fn setup_evidence_lost_while_waiting_for_auth_never_reaches_create() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    let source = FakeSource::new();
    let preview = prepared(&mut w, &source, &actor, "auth-wait").await;
    let (entered, auth_started) = tokio::sync::oneshot::channel();
    let (complete, release) = tokio::sync::oneshot::channel();
    *w.fake.auth_gate.lock().unwrap() = Some(CreateGate { entered, release });
    w.auth_ok();
    w.setup_confirm(&source, "auth-wait", &preview.digest, &actor)
        .unwrap();
    auth_started.await.unwrap();
    source.current.store(false, Ordering::SeqCst);
    complete.send(()).unwrap();
    w.event("auth-wait").await;
    let calls = w.fake.seen.lock().unwrap();
    assert_eq!(calls.len(), 1, "auth ran once and create never started");
    assert_eq!(calls[0].args[0], "auth");
    drop(calls);
    assert_eq!(
        w.setup_status(&source, "auth-wait", &actor).unwrap().state,
        Some(SubmissionState::Stale)
    );
}

#[tokio::test]
async fn setup_prepare_refuses_foreign_unreportable_and_mismatched_requests() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    let source = FakeSource::new();
    let expected = w.setup_settings();
    assert_eq!(
        w.prepare(&source, w.prepare_request("p", SUMMARY, &expected), None)
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    assert_eq!(
        w.prepare(
            &source,
            w.prepare_request("p", "not-a-summary", &expected),
            Some(actor.clone())
        )
        .unwrap_err()
        .code,
        ErrorCode::NotFound
    );
    // Settings the user was not shown are stale, whatever the evidence.
    w.prepare(
        &source,
        w.prepare_request("p", SUMMARY, &"1".repeat(64)),
        Some(actor.clone()),
    )
    .unwrap();
    w.event("p").await;
    assert_eq!(
        w.setup_status(&source, "p", &actor).unwrap().state,
        Some(SubmissionState::Stale)
    );
    // Evidence that is not a product problem leaves no draft.
    source.reportable.store(false, Ordering::SeqCst);
    w.prepare(
        &source,
        w.prepare_request("unsupported", SUMMARY, &expected),
        Some(actor.clone()),
    )
    .unwrap();
    w.event("unsupported").await;
    assert_eq!(
        w.setup_status(&source, "unsupported", &actor)
            .unwrap()
            .state,
        Some(SubmissionState::Unsupported)
    );
    let count: i64 = w
        .ledger_connection()
        .query_row("SELECT count(*) FROM issue_submission_drafts", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count, 0);
    no_process(&w);
}

#[tokio::test]
async fn a_reused_operation_id_for_another_summary_or_settings_shows_nothing() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    let source = FakeSource::new();
    prepared(&mut w, &source, &actor, "reused").await;
    let expected = w.setup_settings();
    for request in [
        w.prepare_request("reused", "summary-2", &expected),
        w.prepare_request("reused", SUMMARY, &"2".repeat(64)),
    ] {
        let error = w
            .prepare(&source, request, Some(actor.clone()))
            .unwrap_err();
        assert!(
            matches!(error.code, ErrorCode::NotFound | ErrorCode::Conflict),
            "{:?}",
            error.code
        );
    }
    no_process(&w);
}

#[tokio::test]
async fn setup_mode_follows_user_settings_alone_and_never_auto_sends() {
    // (configured mode, collector on at startup, collector on now, expect a
    // setup preview). A candidate report is compared in the same settings.
    let table = [
        ("disabled", true, true, false),
        ("confirm", true, true, true),
        ("confirm", false, true, true),
        ("confirm", true, false, true),
        ("auto", true, true, true),
        ("auto", false, true, true),
        ("auto", true, false, true),
    ];
    for (mode, started, now, preview_expected) in table {
        let mut w = World::open_with(tempfile::tempdir().unwrap(), "epoch-table", started);
        w.setup_config(now, Some(mode));
        let (actor, _lease) = actor();
        let source = FakeSource::new();
        let expected = w.setup_settings();
        w.prepare(
            &source,
            w.prepare_request("setup", SUMMARY, &expected),
            Some(actor.clone()),
        )
        .unwrap();
        w.event("setup").await;
        let state = w.setup_status(&source, "setup", &actor).unwrap().state;
        if preview_expected {
            assert!(
                matches!(state, Some(SubmissionState::AwaitingConfirmation { .. })),
                "{mode} {started} {now}: {state:?}"
            );
        } else {
            assert_eq!(
                state,
                Some(SubmissionState::Disabled),
                "{mode} {started} {now}"
            );
        }
        no_process(&w);

        w.seed("a", "candidate", "AgentRunPanicked", "local only");
        let both = started && now;
        w.report("a", "candidate", "candidate-report", Some(actor.clone()))
            .unwrap();
        w.event("candidate-report").await;
        let candidate = w
            .status("a", "candidate-report", Some(actor.clone()))
            .unwrap();
        if mode == "disabled" || !both {
            assert_eq!(candidate, SubmissionState::Disabled);
        } else {
            // `auto` waits for a confirmation like `confirm` does.
            assert!(matches!(
                candidate,
                SubmissionState::AwaitingConfirmation { .. }
            ));
        }
        no_process(&w);
    }
}

#[tokio::test]
async fn auto_candidate_report_waits_for_a_confirmation_like_the_setup_draft() {
    let mut w = World::new();
    w.setup_config(true, Some("auto"));
    let (actor, _lease) = actor();
    let source = FakeSource::new();
    let preview = prepared(&mut w, &source, &actor, "setup-draft").await;
    no_process(&w);
    w.seed("a", "candidate", "AgentRunPanicked", "local only");
    w.report("a", "candidate", "auto-report", Some(actor.clone()))
        .unwrap();
    w.event("auto-report").await;
    let SubmissionState::AwaitingConfirmation { preview: candidate } =
        w.status("a", "auto-report", Some(actor.clone())).unwrap()
    else {
        panic!("the candidate must wait for a confirmation, as `auto` is not a way past it")
    };
    no_process(&w);
    w.auth_ok();
    w.create_response("https://github.com/turtton/evorch/issues/50");
    w.confirm("a", "auto-report", &candidate.digest, Some(actor.clone()))
        .unwrap();
    w.event("auto-report").await;
    assert!(matches!(
        w.status("a", "auto-report", Some(actor.clone())).unwrap(),
        SubmissionState::Sent {
            issue_number: 50,
            ..
        }
    ));
    assert_eq!(w.fake.seen.lock().unwrap().len(), 2);
    // The setup draft is still waiting, and has still not been sent.
    assert!(matches!(
        w.setup_status(&source, "setup-draft", &actor)
            .unwrap()
            .state,
        Some(SubmissionState::AwaitingConfirmation { .. })
    ));
    assert_eq!(w.fake.seen.lock().unwrap().len(), 2);
    drop(preview);
}

#[tokio::test]
async fn changing_the_configured_mode_or_destination_withdraws_a_setup_preview() {
    for (mode, repository) in [
        (Some("auto"), None),
        (Some("disabled"), None),
        (None, Some("Example/Chosen")),
    ] {
        let mut w = World::new();
        let (actor, _lease) = actor();
        let source = FakeSource::new();
        let preview = prepared(&mut w, &source, &actor, "setup-draft").await;
        w.config(mode, repository);
        assert_eq!(
            w.setup_status(&source, "setup-draft", &actor)
                .unwrap()
                .state,
            Some(SubmissionState::Stale)
        );
        assert_eq!(
            w.setup_confirm(&source, "setup-draft", &preview.digest, &actor)
                .unwrap()
                .state,
            Some(SubmissionState::Stale)
        );
        no_process(&w);
    }
}

#[tokio::test]
async fn setup_drafts_do_not_survive_a_core_restart_and_the_scope_refuses_candidate_operations() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    let source = FakeSource::new();
    let preview = prepared(&mut w, &source, &actor, "before-restart").await;
    assert_eq!(
        w.service
            .report(
                ReportImprovement {
                    operation_id: id("x"),
                    project: crate::setup::project(),
                    candidate: ImprovementCandidateId::new("candidate").unwrap(),
                    expected_revision: Revision(1),
                    expected_settings: w.service.reporting().unwrap().settings_digest,
                },
                w.dir.path().join("evorch-support"),
                Some(actor.clone()),
                w.permit(),
            )
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    assert_eq!(
        w.resolve(
            resolution(
                "evorch-support",
                "before-restart",
                "resolve",
                "attempt",
                ResolutionDecision::NotCreated
            ),
            Some(actor.clone())
        )
        .unwrap_err()
        .code,
        ErrorCode::PermissionDenied
    );
    let w = w.restart();
    assert_eq!(
        w.setup_status(&source, "before-restart", &actor)
            .unwrap()
            .state,
        Some(SubmissionState::Stale)
    );
    assert_eq!(
        w.setup_confirm(&source, "before-restart", &preview.digest, &actor)
            .unwrap()
            .state,
        Some(SubmissionState::Stale)
    );
    no_process(&w);
}

#[tokio::test]
async fn an_unreadable_setup_snapshot_blocks_only_its_own_ref() {
    for unreadable in [
        r#"{"binding":{"storage_project":"p","candidate":"c","revision":1,"latest_candidate":"c","latest_revision":1,"occurrences":1},"mode":"Confirm","repository":"o/r","title":"T","body":"B"}"#,
        r#"{"binding":{"Future":{}},"mode":"Confirm","repository":"o/r","title":"T","body":"B"}"#,
    ] {
        let mut w = World::new();
        let (actor, _lease) = actor();
        let source = FakeSource::new();
        let first = prepared(&mut w, &source, &actor, "unreadable").await;
        let conn = w.ledger_connection();
        conn.execute(
            "UPDATE issue_submission_drafts SET snapshot=?1 WHERE draft_ref='unreadable'",
            [unreadable],
        )
        .unwrap();
        let before = fences(&conn);
        let view = w.setup_status(&source, "unreadable", &actor).unwrap();
        assert_eq!(view.state, Some(SubmissionState::Stale));
        assert_eq!(
            w.setup_confirm(&source, "unreadable", &first.digest, &actor)
                .unwrap()
                .state,
            Some(SubmissionState::Stale)
        );
        no_process(&w);
        assert_eq!(fences(&conn), before);

        // A new draft for the same problem still prepares, shows and sends.
        let preview = prepared(&mut w, &source, &actor, "valid").await;
        w.auth_ok();
        w.create_response("https://github.com/turtton/evorch/issues/60");
        w.setup_confirm(&source, "valid", &preview.digest, &actor)
            .unwrap();
        w.event("valid").await;
        assert!(matches!(
            w.setup_status(&source, "valid", &actor).unwrap().state,
            Some(SubmissionState::Sent { .. })
        ));
    }
}
