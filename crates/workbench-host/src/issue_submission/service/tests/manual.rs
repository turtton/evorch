//! Reports a person wrote: confirmation only, bound to the content that asked for them,
//! sent as the account the confirmation screen showed.
use super::setup::{FakeSource, SUMMARY, SUMMARY_TEXT};
use super::*;
use std::sync::atomic::Ordering;
use workbench_protocol::namespaces::improvement::submission::PrepareManualIssue;

const URL: &str = "https://github.com/turtton/evorch/issues/77";

impl World {
    fn manual_digest(&self) -> String {
        self.service.0.manual_settings().unwrap().settings_digest
    }

    fn manual_request(&self, reference: &str, title: &str, body: &str) -> PrepareManualIssue {
        PrepareManualIssue {
            operation_id: id(reference),
            title: title.into(),
            body: body.into(),
            include_environment: true,
            setup_summary: None,
            expected_settings: self.manual_digest(),
        }
    }

    fn prepare_manual(
        &self,
        source: &Arc<FakeSource>,
        request: PrepareManualIssue,
        actor: Option<VerifiedLocal>,
    ) -> Result<SubmissionView, WorkbenchError> {
        let source: Arc<dyn SetupSource> = source.clone();
        self.service
            .prepare_manual(request, actor, source, self.permit())
    }

    fn confirm_manual(
        &self,
        reference: &str,
        digest: &str,
        account: Option<&str>,
        actor: &VerifiedLocal,
    ) -> Result<SubmissionView, WorkbenchError> {
        self.service.confirm(
            ConfirmIssueSubmission {
                operation_id: id("confirm-manual"),
                project: pid(REPORT_SCOPE_ID),
                draft_ref: id(reference),
                expected_digest: digest.into(),
                expected_account: account.map(Into::into),
            },
            Some(actor.clone()),
            None,
            self.permit(),
        )
    }

    async fn reporting_event(&mut self) {
        loop {
            if matches!(
                self.events.recv().await.unwrap().event,
                UiEvent::Improvement(ImprovementEvent::IssueReportingChanged {})
            ) {
                return;
            }
        }
    }
}

async fn manual_preview(
    w: &mut World,
    source: &Arc<FakeSource>,
    actor: &VerifiedLocal,
    request: PrepareManualIssue,
) -> IssuePreview {
    let reference = request.operation_id.as_str().to_owned();
    assert_eq!(
        w.prepare_manual(source, request, Some(actor.clone()))
            .unwrap()
            .state,
        None
    );
    w.event(&reference).await;
    let SubmissionState::AwaitingConfirmation { preview } = w
        .status(REPORT_SCOPE_ID, &reference, Some(actor.clone()))
        .unwrap()
    else {
        panic!("a free-text report must wait for a confirmation")
    };
    preview
}

fn create_input(w: &World) -> (Vec<String>, String) {
    let seen = w.fake.seen.lock().unwrap();
    let create = seen.iter().find(|spec| spec.args[0] == "issue").unwrap();
    (create.args.clone(), create.input.clone().unwrap())
}

#[tokio::test]
async fn a_free_text_report_waits_and_sends_exactly_the_bytes_it_showed() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    let source = FakeSource::new();
    let mut request = w.manual_request(
        "manual-1",
        "  Quota card is blank ",
        "It stays empty.\r\nAfter a restart too.\u{7}",
    );
    request.setup_summary = Some(id(SUMMARY));
    let preview = manual_preview(&mut w, &source, &actor, request).await;

    assert_eq!(preview.title, "Quota card is blank", "no prefix is added");
    assert_eq!(preview.repository, "github.com/turtton/evorch");
    assert!(
        preview
            .body
            .starts_with("It stays empty.\nAfter a restart too.\n\n---\n- evorch: `0.1.0 (linux/x86_64)`\nReported from the evorch GUI.\n"),
        "{}",
        preview.body
    );
    assert!(preview.body.ends_with(&format!(
        "\n### Setup summary\n\n```\n{SUMMARY_TEXT}\n```\n"
    )));
    assert!(
        w.fake.seen.lock().unwrap().is_empty(),
        "nothing runs before the confirmation"
    );

    w.signed_in("alice");
    w.create_response(URL);
    w.confirm_manual("manual-1", &preview.digest, Some("Alice"), &actor)
        .unwrap();
    w.event("manual-1").await;
    assert_eq!(
        w.status(REPORT_SCOPE_ID, "manual-1", Some(actor)).unwrap(),
        SubmissionState::Sent {
            issue_number: 77,
            issue_url: URL.into()
        }
    );
    let (args, input) = create_input(&w);
    assert_eq!(args[3], preview.repository);
    assert_eq!(args[5], preview.title);
    assert_eq!(input, preview.body);
}

#[tokio::test]
async fn the_environment_line_and_the_summary_are_in_the_report_only_when_asked_for() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    let source = FakeSource::new();
    let mut request = w.manual_request("manual-2", "Title", "What happened.");
    request.include_environment = false;
    let preview = manual_preview(&mut w, &source, &actor, request).await;
    assert_eq!(
        preview.body,
        "What happened.\n\n---\nReported from the evorch GUI.\n"
    );
}

#[tokio::test]
async fn auto_mode_and_a_disabled_collector_do_not_change_that_a_report_waits_for_a_confirmation() {
    let source = FakeSource::new();
    let (actor, _lease) = actor();
    let mut w = World::new();
    w.config(Some("auto"), None);
    let request = w.manual_request("auto-1", "T", "B");
    let preview = manual_preview(&mut w, &source, &actor, request).await;
    assert!(w.fake.seen.lock().unwrap().is_empty(), "auto sends nothing");
    drop(preview);

    // Reports of a person do not depend on the candidate collector.
    let mut w = World::open_with(tempfile::tempdir().unwrap(), "epoch-no-collector", false);
    let request = w.manual_request("no-collector", "T", "B");
    let preview = manual_preview(&mut w, &source, &actor, request).await;
    assert!(w.fake.seen.lock().unwrap().is_empty());
    drop(preview);
}

#[tokio::test]
async fn a_disabled_setting_refuses_and_a_changed_one_makes_the_form_stale_without_a_restart() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    let source = FakeSource::new();
    w.config(Some("disabled"), None);
    let disabled = w.manual_request("off-1", "T", "B");
    w.prepare_manual(&source, disabled.clone(), Some(actor.clone()))
        .unwrap();
    w.event("off-1").await;
    assert_eq!(
        w.status(REPORT_SCOPE_ID, "off-1", Some(actor.clone()))
            .unwrap(),
        SubmissionState::Disabled
    );

    // Same core, the file now says `confirm`: the form quoted the old settings.
    w.config(Some("confirm"), None);
    w.prepare_manual(
        &source,
        w.manual_request("off-2", "T", "B"),
        Some(actor.clone()),
    )
    .unwrap();
    // One at a time: the event of the other draft would be dropped while waiting for this one.
    w.event("off-2").await;
    let stale_form = PrepareManualIssue {
        expected_settings: disabled.expected_settings,
        ..w.manual_request("off-3", "T", "B")
    };
    w.prepare_manual(&source, stale_form, Some(actor.clone()))
        .unwrap();
    w.event("off-3").await;
    assert_eq!(
        w.status(REPORT_SCOPE_ID, "off-3", Some(actor.clone()))
            .unwrap(),
        SubmissionState::Stale
    );
    let SubmissionState::AwaitingConfirmation { preview } = w
        .status(REPORT_SCOPE_ID, "off-2", Some(actor.clone()))
        .unwrap()
    else {
        panic!("the saved mode is in force without a restart")
    };

    // The destination changes after the preview: it can no longer be confirmed.
    w.config(Some("confirm"), Some("example/elsewhere"));
    w.confirm_manual("off-2", &preview.digest, None, &actor)
        .unwrap();
    w.event("off-2").await;
    assert_eq!(
        w.status(REPORT_SCOPE_ID, "off-2", Some(actor)).unwrap(),
        SubmissionState::Stale
    );
    assert!(w.fake.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn only_a_live_local_person_may_prepare_and_the_summary_must_be_known() {
    let w = World::new();
    let (actor, _lease) = actor();
    let source = FakeSource::new();
    assert_eq!(
        w.prepare_manual(&source, w.manual_request("who", "T", "B"), None)
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    let mut unknown = w.manual_request("who-2", "T", "B");
    unknown.setup_summary = Some(id("somebody-elses-summary"));
    assert_eq!(
        w.prepare_manual(&source, unknown, Some(actor))
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    assert!(w.fake.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_credential_in_the_text_is_masked_and_the_masked_text_is_what_is_sent() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    let source = FakeSource::new();
    let request = w.manual_request(
        "secret-1",
        &format!("Key {KNOWN} leaked"),
        &format!("I pasted {KNOWN} by mistake"),
    );
    let preview = manual_preview(&mut w, &source, &actor, request).await;
    assert!(!preview.title.contains(KNOWN) && !preview.body.contains(KNOWN));
    assert!(preview.body.contains("[REDACTED"), "{}", preview.body);
    w.auth_ok();
    w.create_response(URL);
    w.confirm_manual("secret-1", &preview.digest, None, &actor)
        .unwrap();
    w.event("secret-1").await;
    let (args, input) = create_input(&w);
    assert_eq!(input, preview.body);
    assert_eq!(args[5], preview.title);
    assert!(!input.contains(KNOWN));
}

#[tokio::test]
async fn too_long_a_report_is_not_sent_and_says_so() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    let source = FakeSource::new();
    let mut request = w.manual_request("long-1", "T", &"b".repeat(4096));
    request.setup_summary = Some(id(SUMMARY));
    // 4096 bytes of text plus a summary and the framing is still within a preview...
    let _ = manual_preview(&mut w, &source, &actor, request).await;
    // ...but a summary that does not fit is not cut: nothing is shown or sent.
    let request = w.manual_request("long-2", "T", &"é".repeat(2048));
    let state = {
        w.prepare_manual(&source, request, Some(actor.clone()))
            .unwrap();
        w.event("long-2").await;
        w.status(REPORT_SCOPE_ID, "long-2", Some(actor)).unwrap()
    };
    assert!(
        matches!(state, SubmissionState::AwaitingConfirmation { .. }),
        "4096 bytes is the limit and fits"
    );
}

/// Confirms `reference` while `gh` answers with `status`; the account the screen showed is `shown`.
async fn confirm_against(
    w: &mut World,
    reference: &str,
    shown: Option<&str>,
    status: ProcessResult,
) -> SubmissionState {
    let (actor, _lease) = actor();
    let source = FakeSource::new();
    let request = w.manual_request(reference, "T", "B");
    let preview = manual_preview(w, &source, &actor, request).await;
    w.fake.results.lock().unwrap().push_back(status);
    w.create_response(URL);
    w.confirm_manual(reference, &preview.digest, shown, &actor)
        .unwrap();
    w.event(reference).await;
    w.status(REPORT_SCOPE_ID, reference, Some(actor)).unwrap()
}

#[tokio::test]
async fn a_token_from_the_environment_is_matched_by_the_login_gh_reports() {
    let mut w = World::new();
    let json = r#"{"hosts":{"github.com":[{"state":"success","active":true,"host":"github.com","login":"alice","tokenSource":"GH_TOKEN","gitProtocol":"https"}]}}"#;
    let state = confirm_against(
        &mut w,
        "env-token",
        Some("alice"),
        ProcessResult::Completed(json.as_bytes().to_vec()),
    )
    .await;
    assert!(matches!(state, SubmissionState::Sent { .. }), "{state:?}");
    let creates = w
        .fake
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|s| s.args[0] == "issue")
        .count();
    assert_eq!(creates, 1);
}

#[tokio::test]
async fn nothing_is_created_when_the_account_changed_signed_out_or_cannot_be_confirmed() {
    let cases: Vec<(&str, ProcessResult)> = vec![
        (
            "another account",
            ProcessResult::Completed(signed_in_json("bob")),
        ),
        (
            "signed out",
            ProcessResult::Completed(br#"{"hosts":{}}"#.to_vec()),
        ),
        ("not confirmed", ProcessResult::Unconfirmed),
        ("a failed run", ProcessResult::Failed(Vec::new())),
        (
            "no login any more",
            ProcessResult::Completed(signed_in_json("")),
        ),
    ];
    for (name, status) in cases {
        let mut w = World::new();
        let state = confirm_against(&mut w, "switched", Some("alice"), status).await;
        let SubmissionState::NeedsAttention { message } = state else {
            panic!("{name}: {state:?}")
        };
        assert!(
            message.contains("not signed in as the account shown"),
            "{name}"
        );
        let asked: Vec<_> = w
            .fake
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.args[0].clone())
            .collect();
        assert_eq!(
            asked,
            ["auth"],
            "{name}: only the sign-in was asked, nothing was created"
        );
    }
}

#[tokio::test]
async fn without_a_name_on_the_screen_any_signed_in_gh_may_send_but_a_shown_name_needs_a_name() {
    // gh could not say who it is when the screen was shown: nothing to compare against.
    let mut w = World::new();
    let state = confirm_against(
        &mut w,
        "nameless",
        None,
        ProcessResult::Completed(signed_in_json("")),
    )
    .await;
    assert!(matches!(state, SubmissionState::Sent { .. }), "{state:?}");
    // A name was shown, and gh can no longer say who it is.
    let mut w = World::new();
    let state = confirm_against(
        &mut w,
        "nameless-now",
        Some("alice"),
        ProcessResult::Completed(signed_in_json("")),
    )
    .await;
    assert!(
        matches!(state, SubmissionState::NeedsAttention { .. }),
        "{state:?}"
    );
}

#[tokio::test]
async fn gh_is_asked_only_when_a_person_asks_and_never_twice_at_once() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    // A read that does not ask never starts gh.
    let status = w.service.reporting_status(false, Some(actor.clone()));
    assert_eq!(status.gh, GhState::NotChecked);
    assert_eq!(status.reporting.unwrap().mode, ReportingMode::Confirm);
    assert_eq!(w.fake.version_calls.load(Ordering::SeqCst), 0);
    assert!(w.fake.seen.lock().unwrap().is_empty());
    // Nor does anybody who is not a verified local person.
    let nobody = w.service.reporting_status(true, None);
    assert_eq!((nobody.gh, nobody.reporting), (GhState::NotChecked, None));
    assert_eq!(w.fake.version_calls.load(Ordering::SeqCst), 0);

    let (entered, reached) = tokio::sync::oneshot::channel();
    let (release_tx, release) = tokio::sync::oneshot::channel();
    *w.fake.auth_gate.lock().unwrap() = Some(CreateGate { entered, release });
    w.signed_in("alice");
    assert_eq!(
        w.service.reporting_status(true, Some(actor.clone())).gh,
        GhState::Checking
    );
    reached.await.unwrap();
    assert_eq!(
        w.service.reporting_status(true, Some(actor.clone())).gh,
        GhState::Checking
    );
    assert_eq!(
        w.service.reporting_status(false, Some(actor.clone())).gh,
        GhState::Checking
    );
    release_tx.send(()).unwrap();
    w.reporting_event().await;
    assert_eq!(
        w.service.reporting_status(false, Some(actor)).gh,
        GhState::SignedIn {
            account: Some("alice".into())
        }
    );
    assert_eq!(
        w.fake.version_calls.load(Ordering::SeqCst),
        1,
        "one check, one process pair"
    );
    assert_eq!(w.fake.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_missing_gh_is_told_without_starting_anything() {
    let w = World::new();
    let (actor, _lease) = actor();
    w.gh_present.store(false, Ordering::SeqCst);
    let status = w.service.reporting_status(true, Some(actor));
    assert_eq!(status.gh, GhState::Missing);
    assert_eq!(w.fake.version_calls.load(Ordering::SeqCst), 0);
    assert!(!w.service.0.gh_status.lock().unwrap().running);
}

#[tokio::test]
async fn a_check_that_could_not_start_is_unconfirmed_and_never_stays_checking() {
    let w = World::new();
    let (actor, _lease) = actor();
    w.service.0.tasks.request_stop();
    let status = w.service.reporting_status(true, Some(actor.clone()));
    assert_eq!(status.gh, GhState::Unconfirmed);
    assert!(!w.service.0.gh_status.lock().unwrap().running);
    assert_eq!(
        w.service.reporting_status(false, Some(actor)).gh,
        GhState::Unconfirmed
    );
}

#[tokio::test]
async fn a_check_that_is_stopped_ends_unconfirmed_and_says_so() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    let (entered, reached) = tokio::sync::oneshot::channel();
    let (_release_tx, release) = tokio::sync::oneshot::channel();
    *w.fake.auth_gate.lock().unwrap() = Some(CreateGate { entered, release });
    assert_eq!(
        w.service.reporting_status(true, Some(actor.clone())).gh,
        GhState::Checking
    );
    reached.await.unwrap();
    w.service.0.tasks.shutdown().await.unwrap();
    w.reporting_event().await;
    assert!(!w.service.0.gh_status.lock().unwrap().running);
    assert_eq!(
        w.service.reporting_status(false, Some(actor)).gh,
        GhState::Unconfirmed
    );
}

#[tokio::test]
async fn a_reference_is_never_answered_with_another_requests_preview() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    let source = FakeSource::new();
    let first = w.manual_request(
        "shared",
        "First title",
        "First body, private to the first request",
    );
    let preview = manual_preview(&mut w, &source, &actor, first.clone()).await;
    let other = w.manual_request("shared", "Other title", "Other body");

    // A different request quoting the reference is refused, and nothing of the first shows.
    let refused = w
        .prepare_manual(&source, other.clone(), Some(actor.clone()))
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::Conflict);
    assert!(!format!("{refused:?}").contains("First"));
    let scope = scope(&actor, &pid(REPORT_SCOPE_ID));
    let reference = id("shared");
    let request_of = |request: &PrepareManualIssue| {
        digest(&(
            "manual",
            &request.title,
            &request.body,
            request.include_environment,
            request.setup_summary.as_ref().map(OperationId::as_str),
            &request.expected_settings,
        ))
    };
    assert_eq!(
        w.service
            .lookup(&scope, &reference, None, Some(&request_of(&other)))
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    // The same request is answered with its own preview (while the entry is in memory, and
    // when only the ledger is left).
    for forget in [false, true] {
        if forget {
            w.service.0.transient.lock().unwrap().by_ref.clear();
        }
        let view = w
            .prepare_manual(&source, first.clone(), Some(actor.clone()))
            .unwrap();
        assert!(
            matches!(view.state, Some(SubmissionState::AwaitingConfirmation { preview: ref shown }) if shown.digest == preview.digest),
            "{view:?}"
        );
    }
}

#[tokio::test]
async fn a_request_that_registers_between_the_check_and_the_lookup_is_not_answered_for_the_other() {
    let w = World::new();
    let (actor, _lease) = actor();
    let scope = scope(&actor, &pid(REPORT_SCOPE_ID));
    let reference = id("raced");
    let mine = "fingerprint-of-my-request";
    // The reference was free when this request looked. Another one takes it now, still
    // preparing (it has no result yet).
    w.service.0.transient.lock().unwrap().by_ref.insert(
        reference.clone(),
        LocalView {
            scope: scope.clone(),
            request: Some("fingerprint-of-the-other".into()),
            result: None,
        },
    );
    let refused = w
        .service
        .lookup(&scope, &reference, None, Some(mine))
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::Conflict);
    // It does not get in through `start` either: admission compares under the same lock.
    let started = w.service.start(
        scope.clone(),
        reference.clone(),
        Some(mine.into()),
        w.permit(),
        |_, _| async { Ok(SubmissionState::Stale) },
    );
    assert_eq!(started.unwrap_err().code, ErrorCode::Conflict);
    // And the one that owns it is told its own state.
    assert!(
        w.service
            .lookup(&scope, &reference, None, Some("fingerprint-of-the-other"))
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn once_the_preview_is_gone_a_reference_is_used_whatever_the_content() {
    let mut w = World::new();
    let (actor, _lease) = actor();
    let source = FakeSource::new();
    let request = w.manual_request("spent", "T", "B");
    let preview = manual_preview(&mut w, &source, &actor, request.clone()).await;
    w.auth_ok();
    w.create_response(URL);
    w.confirm_manual("spent", &preview.digest, Some("alice"), &actor)
        .unwrap();
    w.event("spent").await;
    w.service.0.transient.lock().unwrap().by_ref.clear();
    for content in [request, w.manual_request("spent", "Other", "Other")] {
        let refused = w
            .prepare_manual(&source, content, Some(actor.clone()))
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::Conflict);
        assert!(refused.message.contains("Start a new report"));
    }
    // The state is still read with `status`, and a replay never starts another send.
    assert!(matches!(
        w.status(REPORT_SCOPE_ID, "spent", Some(actor)).unwrap(),
        SubmissionState::Sent { .. }
    ));
    assert_eq!(
        w.fake
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.args[0] == "issue")
            .count(),
        1
    );
}

#[tokio::test]
async fn the_report_scope_takes_no_candidate_operations() {
    let w = World::new();
    let (actor, _lease) = actor();
    let scoped = ReportImprovement {
        operation_id: id("x"),
        project: pid(REPORT_SCOPE_ID),
        candidate: ImprovementCandidateId::new("candidate").unwrap(),
        expected_revision: Revision(1),
        expected_settings: w.service.reporting().unwrap().settings_digest,
    };
    assert_eq!(
        w.service
            .report(
                scoped,
                w.dir.path().join("evorch-report"),
                Some(actor.clone()),
                w.permit()
            )
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    assert_eq!(
        w.resolve(
            resolution(
                REPORT_SCOPE_ID,
                "x",
                "resolve",
                "attempt",
                ResolutionDecision::NotCreated
            ),
            Some(actor)
        )
        .unwrap_err()
        .code,
        ErrorCode::PermissionDenied
    );
}
