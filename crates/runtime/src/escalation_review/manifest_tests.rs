//! The record of what each review was given: it names the inputs by ID and
//! hash, matches what the model received, and never changes the review.

use super::*;
use crate::escalation_review::support::SingleQuestion as _;
use crate::rules::{ProjectTrust, RulesSettings, RulesSource};
use crate::skill::SkillScope;
use event_bus::event::diagnostic_codes;
use event_bus::{DiagnosticEvent, Event, EventBus, EventKind, EventReceiver};
use providers::FinishReason;
use support::{ScriptedModel, text_response};
use tools::tools::shell_escalation::{FileAccessRequest, ShellAccess};

const USER_WORDS: &str = "USER-WORDS-needle: CI通ったらマージしていいよ";
const SKILL_BODY: &str = "SKILL-BODY-needle: remove the task worktree after merging.";
const RULES_TEXT: &str = "RULES-TEXT-needle: sign every commit.";
const APPROVE: &str = r#"{"approve":true,"reason":"fine","risk_level":"low","scope_match":"full"}"#;
const EVIDENCE_ID: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn rules_source(project: &std::path::Path) -> RulesSource {
    RulesSource::new(
        ProjectTrust::Approved,
        RulesSettings {
            context_window_tokens: 0,
            response_headroom_tokens: 0,
            max_injection_bytes: 0,
        },
        None,
        Some(project.to_path_buf()),
        None,
    )
}

fn request(text: &str, id: &str) -> UserRequest {
    UserRequest {
        target_run_id: "run-1".into(),
        text: text.into(),
        in_reply_to: None,
        reference_context: None,
        evidence: EvidenceRef {
            id: Some(id.into()),
            kind: Some("host_chat".into()),
        },
        attachments: Vec::new(),
    }
}

struct Fixture {
    bus: Arc<EventBus>,
    events: EventReceiver,
    _project: tempfile::TempDir,
}

impl Fixture {
    fn new(rules: &str) -> Self {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("AGENTS.md"), rules).unwrap();
        let bus = Arc::new(EventBus::new(64));
        Self {
            events: bus.subscribe(),
            bus,
            _project: project,
        }
    }

    fn context(&self, run: ReviewRunContext) -> ReviewContext {
        let rules = rules_source(self._project.path());
        let (context, _) = review_context(run, Some(&rules)).unwrap();
        context.recorded_to(self.sink())
    }

    fn sink(&self) -> ManifestSink {
        ManifestSink::new(
            self.bus.clone(),
            "run-1",
            Some("thread-1".into()),
            Some("call-1".into()),
        )
    }

    fn diagnostics(&mut self) -> Vec<DiagnosticEvent> {
        self.events
            .drain_pending_snapshot()
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::Diagnostic(diagnostic)
                    if diagnostic.code == diagnostic_codes::ESCALATION_REVIEW_MANIFEST =>
                {
                    Some(diagnostic)
                }
                _ => None,
            })
            .collect()
    }

    fn manifest(&mut self) -> ReviewManifest {
        let mut records = self.diagnostics();
        assert_eq!(records.len(), 1, "one review leaves one record");
        let record = records.remove(0);
        assert_eq!(record.source, "sandbox");
        assert_eq!(record.severity, event_bus::DiagnosticSeverity::Info);
        assert_eq!(record.run_id.as_deref(), Some("run-1"));
        assert_eq!(record.call_id.as_deref(), Some("call-1"));
        serde_json::from_str(&record.detail).unwrap()
    }
}

fn run_with(skills: &[(&str, SkillScope, &str)]) -> ReviewRunContext {
    let mut run = ReviewRunContext::empty("run-1");
    run.add_request(request(USER_WORDS, EVIDENCE_ID));
    for (name, scope, text) in skills {
        run.record_loaded_skill(LoadedSkill {
            name: (*name).into(),
            scope: *scope,
            loaded_by: LoadedBy::SkillLoad,
            text: (*text).into(),
            truncated: false,
        });
    }
    run
}

fn scripted(answer: &str) -> Arc<ScriptedModel> {
    Arc::new(ScriptedModel::new([Ok(text_response(
        answer,
        FinishReason::Stop,
    ))]))
}

/// The system and user text the model received.
async fn received(model: &ScriptedModel) -> (String, String) {
    let observed = model.observed().await;
    assert_eq!(observed.len(), 1, "one review is one model request");
    let [system, user] = observed[0].as_slice() else {
        panic!("a review sends exactly a system and a user message");
    };
    let text = |message: &Message| match message.content.as_slice() {
        [ContentBlock::Text { text }] => text.clone(),
        other => panic!("expected one text block, got {other:?}"),
    };
    assert_eq!(system.role, MessageRole::System);
    assert_eq!(user.role, MessageRole::User);
    (text(system), text(user))
}

fn digest_of(text: &str) -> Digest {
    Digest {
        sha256: sha256_hex(text.as_bytes()),
        bytes: text.len() as u64,
    }
}

async fn review_each_kind(fixture: &Fixture, model: &Arc<ScriptedModel>, kind: &str) {
    review_each_kind_by(fixture, QuickModelReviewer::new(model.clone()), kind).await;
}

async fn review_each_kind_by(fixture: &Fixture, reviewer: QuickModelReviewer, kind: &str) {
    let context = Some(fixture.context(run_with(&[(
        "worktree-pr",
        SkillScope::Builtin,
        SKILL_BODY,
    )])));
    let verdict = match kind {
        "shell_host" => {
            reviewer
                .review_scoped_with_context(
                    "run-1",
                    "git status",
                    "check",
                    context,
                    ShellAccess::Host,
                )
                .await
        }
        "shell_network" => {
            reviewer
                .review_scoped_with_context(
                    "run-1",
                    "git fetch",
                    "sync",
                    context,
                    ShellAccess::Network,
                )
                .await
        }
        "file_read" | "file_write" => {
            let request = FileAccessRequest {
                tool: "read".into(),
                paths: vec!["/outside/notes.txt".into()],
                write: kind == "file_write",
                justification: "docs".into(),
                change: None,
                read_range: None,
                search: None,
            };
            reviewer
                .review_file_access("run-1", &request, context)
                .await
        }
        "web" => {
            reviewer
                .review_web_request(
                    "run-1",
                    "web_fetch",
                    &serde_json::json!({"url": "https://example.com/docs"}),
                    context,
                )
                .await
        }
        "upload" => {
            reviewer
                .review_upload(
                    "run-1",
                    serde_json::json!({"form_origin": "https://example.com", "files": []}),
                    context,
                )
                .await
        }
        other => panic!("unknown kind {other}"),
    };
    assert_eq!(verdict, Ok(ReviewVerdict::Approve), "{kind}");
}

#[tokio::test]
async fn every_review_kind_records_a_manifest_matching_what_the_model_received() {
    let cases = [
        (
            "shell_host",
            ManifestKind::Shell,
            "host_unsandboxed",
            "shell",
        ),
        (
            "shell_network",
            ManifestKind::Shell,
            "network_only",
            "shell",
        ),
        ("file_read", ManifestKind::FileAccess, "file_read", "read"),
        ("file_write", ManifestKind::FileAccess, "file_write", "read"),
        ("web", ManifestKind::Web, "web", "web_fetch"),
        (
            "upload",
            ManifestKind::Upload,
            "upload",
            crate::network::UPLOAD_TOOL,
        ),
    ];
    for (name, kind, scope, tool) in cases {
        let mut fixture = Fixture::new(RULES_TEXT);
        let model = scripted(APPROVE);
        review_each_kind(&fixture, &model, name).await;
        let manifest = fixture.manifest();
        let (system, user) = received(&model).await;

        assert_eq!(manifest.version, MANIFEST_VERSION, "{name}");
        assert_eq!(manifest.kind, kind, "{name}");
        assert_eq!(manifest.scope, scope, "{name}");
        assert_eq!(manifest.tool.as_deref(), Some(tool), "{name}");
        assert_eq!(manifest.instruction, Some(digest_of(&system)), "{name}");
        assert_eq!(manifest.payload, Some(digest_of(&user)), "{name}");
        assert!(manifest.schema.is_some(), "{name}");
        let request = manifest.model_request.as_ref().unwrap();
        assert_eq!(
            (request.category.as_str(), request.role.as_str()),
            match kind {
                ManifestKind::Shell | ManifestKind::FileAccess => ("tool-execution", "Reviewer"),
                ManifestKind::Web | ManifestKind::Upload => ("quick", "Worker"),
            },
            "{name}"
        );
        assert!(request.finished_at_ns.is_some(), "{name}: ended");
        assert!(manifest.review_id.is_some(), "{name}");
        let verdict = manifest.outcome.verdict.as_ref().unwrap();
        assert_eq!(manifest.outcome.status, OutcomeStatus::Decided, "{name}");
        assert_eq!(verdict.risk_level, RiskLevel::Low, "{name}");
        assert_eq!(verdict.scope_match, ScopeMatch::Full);
        assert_eq!(verdict.reason, digest_of("fine"));
        assert_eq!(verdict.decision, Decision::Approve, "{name}");
        let context = manifest.context.as_ref().unwrap();
        assert_eq!(context.root_run_id, "run-1");
        assert_eq!(context.lineage_run_ids, ["run-1"]);
    }
}

#[tokio::test]
async fn the_instruction_digest_names_which_instruction_was_used() {
    let digests = |instruction: &str| digest_of(instruction);
    let mut seen = Vec::new();
    for kind in ["shell_host", "file_read", "web", "upload"] {
        let mut fixture = Fixture::new(RULES_TEXT);
        let model = scripted(APPROVE);
        review_each_kind(&fixture, &model, kind).await;
        let manifest = fixture.manifest();
        let expected = match kind {
            "shell_host" => digests(REVIEW_INSTRUCTION),
            "file_read" => digests(FILE_ACCESS_REVIEW_INSTRUCTION),
            "web" => digests(WEB_REVIEW_INSTRUCTION),
            _ => digests(UPLOAD_REVIEW_INSTRUCTION),
        };
        assert_eq!(manifest.instruction, Some(expected), "{kind}");
        seen.push(manifest.instruction.unwrap().sha256);
    }
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 4, "each instruction has its own digest");
}

#[tokio::test]
async fn the_instruction_digest_covers_the_whole_text_with_the_guidance_appended() {
    for kind in ["shell_host", "file_read", "web", "upload"] {
        let mut fixture = Fixture::new(RULES_TEXT);
        let model = scripted(APPROVE);
        let settings =
            crate::sandbox_settings::ReviewSettings::fixed(config::EscalationApproval::Auto, false);
        settings.set_review_prompt(Some(Arc::from(review_prompt_tests::COUNTEREXAMPLE)));
        let reviewer = QuickModelReviewer::new(model.clone()).with_review_settings(settings);
        review_each_kind_by(&fixture, reviewer, kind).await;
        let manifest = fixture.manifest();
        let (system, _) = received(&model).await;
        assert!(
            system.contains(review_prompt_tests::COUNTEREXAMPLE),
            "{kind}"
        );
        assert!(system.contains("</user_guidance>"), "{kind}");
        assert_eq!(manifest.instruction, Some(digest_of(&system)), "{kind}");
    }
}

#[tokio::test]
async fn user_words_are_named_by_evidence_id_and_no_body_is_stored() {
    let mut fixture = Fixture::new(RULES_TEXT);
    let run = run_with(&[("worktree-pr", SkillScope::Builtin, SKILL_BODY)]);
    run.add_request(UserRequest {
        in_reply_to: Some(UserQuestionContext {
            id: "q-9".into(),
            title: "QUESTION-TITLE-needle".into(),
        }),
        evidence: EvidenceRef {
            id: Some("answer-id".into()),
            kind: Some("user_answer".into()),
        },
        ..request("ANSWER-needle: yes, proceed", "unused")
    });
    let model = scripted(APPROVE);
    QuickModelReviewer::new(model)
        .review_scoped_with_context(
            "run-1",
            "git status",
            "check",
            Some(fixture.context(run)),
            ShellAccess::Host,
        )
        .await
        .unwrap();

    let records = fixture.diagnostics();
    let detail = &records[0].detail;
    for body in ["needle", "git status", "QUESTION-TITLE", "yes, proceed"] {
        assert!(!detail.contains(body), "{body} leaked into the record");
    }
    let manifest: ReviewManifest = serde_json::from_str(detail).unwrap();
    let context = manifest.context.unwrap();
    assert_eq!(context.user_request_count, 2);
    assert_eq!(context.user_request_parts, 0);
    assert_eq!(
        context.user_requests,
        [
            UserRequestRef {
                evidence_id: Some(EVIDENCE_ID.into()),
                kind: Some("host_chat".into()),
                target_run_id: "run-1".into(),
                answers_question_id: None,
            },
            UserRequestRef {
                evidence_id: Some("answer-id".into()),
                kind: Some("user_answer".into()),
                target_run_id: "run-1".into(),
                answers_question_id: Some("q-9".into()),
            },
        ]
    );
}

#[tokio::test]
async fn skill_and_rules_digests_are_the_text_the_reviewer_received() {
    let mut fixture = Fixture::new(RULES_TEXT);
    let model = scripted(APPROVE);
    review_each_kind(&fixture, &model, "shell_host").await;
    let manifest = fixture.manifest();
    let (_, user) = received(&model).await;
    let sent: serde_json::Value = serde_json::from_str(&user).unwrap();
    let context = manifest.context.unwrap();

    let rules = context.project_rules.unwrap();
    let sent_rules = sent["context"]["project_rules"]["text"].as_str().unwrap();
    assert_eq!(sent_rules, RULES_TEXT);
    assert_eq!(rules.text.digest, digest_of(sent_rules));
    assert!(!rules.text.truncated);
    assert!(rules.path.ends_with("AGENTS.md"));
    assert_eq!(rules.trust, "approved");

    let [skill] = context.loaded_skills.as_slice() else {
        panic!("one skill");
    };
    let sent_skill = &sent["context"]["loaded_skills"][0];
    assert_eq!(sent_skill["text"], SKILL_BODY);
    assert_eq!(skill.text.digest, digest_of(SKILL_BODY));
    assert!(!skill.text.truncated);
    assert_eq!(
        (
            skill.name.as_str(),
            skill.scope.as_str(),
            skill.trust.as_str()
        ),
        ("worktree-pr", "builtin", "builtin")
    );
    assert_eq!(skill.loaded_by, "skill_load");
}

#[tokio::test]
async fn truncation_is_visible_in_the_digest_of_what_was_sent() {
    let long_rules = "r".repeat(usize::try_from(PROJECT_RULES_BYTES).unwrap() + 100);
    let long_skill = "s".repeat(loaded_skills::MAX_SKILL_BYTES + 100);
    let mut fixture = Fixture::new(&long_rules);
    let model = scripted(APPROVE);
    let context = fixture.context(run_with(&[("big", SkillScope::Builtin, &long_skill)]));
    QuickModelReviewer::new(model.clone())
        .review_scoped_with_context("run-1", "pwd", "check", Some(context), ShellAccess::Host)
        .await
        .unwrap();
    let manifest = fixture.manifest();
    let (_, user) = received(&model).await;
    let sent: serde_json::Value = serde_json::from_str(&user).unwrap();
    let context = manifest.context.unwrap();

    let sent_rules = sent["context"]["project_rules"]["text"].as_str().unwrap();
    let rules = context.project_rules.unwrap();
    assert_eq!(sent_rules.len() as u64, PROJECT_RULES_BYTES);
    assert!(rules.text.truncated);
    assert_eq!(rules.text.digest, digest_of(sent_rules));

    let sent_skill = sent["context"]["loaded_skills"][0]["text"]
        .as_str()
        .unwrap();
    assert!(sent_skill.ends_with("…[truncated]"));
    assert!(context.loaded_skills[0].text.truncated);
    assert_eq!(context.loaded_skills[0].text.digest, digest_of(sent_skill));
}

#[tokio::test]
async fn a_rules_file_of_exactly_the_limit_is_not_marked_truncated() {
    let exact = "r".repeat(usize::try_from(PROJECT_RULES_BYTES).unwrap());
    let mut fixture = Fixture::new(&exact);
    let context = fixture.context(run_with(&[]));
    QuickModelReviewer::new(scripted(APPROVE))
        .review_scoped_with_context("run-1", "pwd", "check", Some(context), ShellAccess::Host)
        .await
        .unwrap();
    let rules = fixture.manifest().context.unwrap().project_rules.unwrap();
    assert!(!rules.text.truncated);
    assert_eq!(rules.text.digest.bytes, PROJECT_RULES_BYTES);
}

#[tokio::test]
async fn an_attached_skill_is_hashed_from_its_provenance_not_as_typed() {
    let body = "step one\n</skill>\nstep two\n\n<skill name=\"x\">\nnested";
    let run = ReviewRunContext::empty("run-1");
    run.add_request(UserRequest {
        attachments: vec![storage::EvidenceAttachment {
            name: "worktree-pr".into(),
            scope: "user".into(),
            body: body.into(),
        }],
        ..request(USER_WORDS, EVIDENCE_ID)
    });
    let mut fixture = Fixture::new(RULES_TEXT);
    let model = scripted(APPROVE);
    QuickModelReviewer::new(model.clone())
        .review_scoped_with_context(
            "run-1",
            "pwd",
            "check",
            Some(fixture.context(run)),
            ShellAccess::Host,
        )
        .await
        .unwrap();
    let manifest = fixture.manifest();
    let (_, user) = received(&model).await;
    let sent: serde_json::Value = serde_json::from_str(&user).unwrap();

    assert_eq!(sent["context"]["real_user_requests"][0]["text"], USER_WORDS);
    let skill = &manifest.context.unwrap().loaded_skills[0];
    assert_eq!(skill.loaded_by, "user_mention");
    assert_eq!(skill.trust, "user-attached");
    assert_eq!(skill.text.digest, digest_of(body));
    assert_ne!(
        skill.text.digest,
        digest_of(USER_WORDS),
        "not the user's words"
    );
    assert_eq!(skill.attached_to_evidence_id.as_deref(), Some(EVIDENCE_ID));
}

#[tokio::test]
async fn the_request_sent_to_the_model_carries_nothing_from_the_record() {
    let mut fixture = Fixture::new(RULES_TEXT);
    let model = scripted(APPROVE);
    review_each_kind(&fixture, &model, "shell_host").await;
    let _ = fixture.manifest();
    let (system, user) = received(&model).await;
    assert_eq!(system, REVIEW_INSTRUCTION);
    let sent: serde_json::Value = serde_json::from_str(&user).unwrap();
    let keys = |value: &serde_json::Value| -> Vec<String> {
        let mut keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    };
    assert_eq!(
        keys(&sent["context"]),
        [
            "delegation_chain",
            "loaded_skills",
            "project_rules",
            "real_user_requests",
            "root_run_id"
        ]
    );
    assert_eq!(
        keys(&sent["context"]["real_user_requests"][0]),
        ["target_run_id", "text"]
    );
    assert_eq!(
        keys(&sent["context"]["loaded_skills"][0]),
        ["loaded_by", "name", "scope", "text", "trust"]
    );
    assert_eq!(
        keys(&sent["context"]["project_rules"]),
        ["source", "text", "trust"]
    );
    assert!(!user.contains(EVIDENCE_ID));
}

#[tokio::test]
async fn a_record_that_cannot_be_made_leaves_a_warning_and_the_review_is_unchanged() {
    fn refuse(_: &str) -> Result<String, String> {
        Err("disk on fire".into())
    }
    let mut fixture = Fixture::new(RULES_TEXT);
    let run = run_with(&[]);
    let rules = rules_source(fixture._project.path());
    let (context, _) = review_context(run, Some(&rules)).unwrap();
    let context = context.recorded_to(fixture.sink().with_seal(refuse));
    let model = scripted(APPROVE);
    let verdict = QuickModelReviewer::new(model.clone())
        .review_scoped_with_context("run-1", "pwd", "check", Some(context), ShellAccess::Host)
        .await;
    assert_eq!(verdict, Ok(ReviewVerdict::Approve));

    let (_, user) = received(&model).await;
    let records = fixture.diagnostics();
    let [warning] = records.as_slice() else {
        panic!("one warning");
    };
    assert_eq!(warning.severity, event_bus::DiagnosticSeverity::Warning);
    assert!(warning.detail.contains("disk on fire"));
    assert!(
        warning
            .detail
            .contains(&format!("payload_sha256={}", digest_of(&user).sha256))
    );
}

#[tokio::test]
async fn failed_reviews_are_recorded_with_the_payload_that_was_sent() {
    for (script, expected) in [
        (
            Err(crate::RuntimeError::Model {
                reason: "down".into(),
            }),
            OutcomeStatus::ModelError,
        ),
        (
            Ok(text_response("not json", FinishReason::Stop)),
            OutcomeStatus::InvalidVerdict,
        ),
        (
            // A verdict without risk and authorization is invalid in a run context.
            Ok(text_response(r#"{"approve":true}"#, FinishReason::Stop)),
            OutcomeStatus::InvalidVerdict,
        ),
    ] {
        let mut fixture = Fixture::new(RULES_TEXT);
        let model = Arc::new(ScriptedModel::new([script]));
        let context = fixture.context(run_with(&[]));
        let verdict = QuickModelReviewer::new(model.clone())
            .review_scoped_with_context("run-1", "pwd", "check", Some(context), ShellAccess::Host)
            .await;
        assert!(verdict.is_err());
        let manifest = fixture.manifest();
        let (_, user) = received(&model).await;
        assert_eq!(manifest.outcome.status, expected);
        assert_eq!(manifest.outcome.verdict, None);
        assert_eq!(manifest.payload, Some(digest_of(&user)));
    }
}

#[tokio::test]
async fn a_denial_decided_by_the_threshold_records_both_the_verdict_and_the_decision() {
    let mut fixture = Fixture::new(RULES_TEXT);
    let context = fixture.context(run_with(&[]));
    let critical_approval =
        r#"{"approve":true,"reason":"push","risk_level":"critical","scope_match":"full"}"#;
    let verdict = QuickModelReviewer::new(scripted(critical_approval))
        .review_scoped_with_context(
            "run-1",
            "git push",
            "ship",
            Some(context),
            ShellAccess::Host,
        )
        .await
        .unwrap();
    assert!(matches!(verdict, ReviewVerdict::Deny { .. }));
    let verdict = fixture.manifest().outcome.verdict.unwrap();
    assert!(verdict.approve, "the model approved");
    assert_eq!(verdict.risk_level, RiskLevel::Critical);
    assert_eq!(verdict.decision, Decision::Deny);
}

#[tokio::test]
async fn reviews_that_never_reach_the_model_leave_no_record() {
    let mut fixture = Fixture::new(RULES_TEXT);
    let model = Arc::new(ScriptedModel::new([]));
    let empty = review_context(ReviewRunContext::empty("run-1"), None)
        .unwrap()
        .0;
    let verdict = QuickModelReviewer::new(model.clone())
        .review_scoped_with_context(
            "run-1",
            "pwd",
            "check",
            Some(empty.recorded_to(fixture.sink())),
            ShellAccess::Host,
        )
        .await;
    assert!(matches!(verdict, Ok(ReviewVerdict::Deny { .. })));
    assert!(model.observed().await.is_empty());
    assert!(fixture.diagnostics().is_empty());
}

#[tokio::test]
async fn a_review_dropped_after_sending_is_recorded_as_cancelled() {
    let mut fixture = Fixture::new(RULES_TEXT);
    let gate = Arc::new(tokio::sync::Notify::new());
    let model = Arc::new(ScriptedModel::gated([], gate));
    let context = fixture.context(run_with(&[]));
    let reviewer = QuickModelReviewer::new(model.clone());
    {
        let review = reviewer.review_scoped_with_context(
            "run-1",
            "pwd",
            "check",
            Some(context),
            ShellAccess::Host,
        );
        tokio::select! {
            biased;
            _ = model.wait_for_request(0) => {}
            _ = review => panic!("the gated model never answers"),
        }
    }
    let (_, user) = received(&model).await;
    let manifest = fixture.manifest();
    assert_eq!(manifest.outcome.status, OutcomeStatus::Cancelled);
    assert_eq!(manifest.payload, Some(digest_of(&user)));
}

#[tokio::test]
async fn a_live_answer_has_the_evidence_id_storage_gave_it() {
    struct Pending;
    #[async_trait::async_trait]
    impl crate::AgentModel for Pending {
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "pending".into()
        }
        async fn complete(
            &self,
            _: &AgentInvocationContext,
            _: Role,
            _: &[Message],
            _: &[providers::ToolSpec],
        ) -> Result<providers::ChatResponse, crate::RuntimeError> {
            std::future::pending().await
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("answer.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(32));
    let runtime = crate::AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        Arc::new(Pending),
    )
    .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
    let root = runtime.reserve_run_id();
    runtime
        .spawn_reserved(
            root,
            None,
            Role::Orchestrator,
            "Investigate",
            crate::RunConfig::default(),
        )
        .unwrap();
    let question = runtime
        .request_user_question(root, "May I clean up?".into(), vec![], true)
        .unwrap();
    runtime
        .answer_user_question(&question.id, "Yes, clean up")
        .unwrap();

    let live = {
        let runs = runtime.shared.review_runs.lock().unwrap();
        runs[&root].requests().0
    };
    let answer = live
        .iter()
        .find(|request| request.in_reply_to.is_some())
        .unwrap();
    let stored = runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .review_evidence_for_lineage(&[root.to_string()])
        .unwrap();
    let row = stored.iter().find(|row| row.kind == "user_answer").unwrap();
    assert_eq!(answer.evidence.id.as_deref(), Some(row.id.as_str()));
    assert_eq!(answer.evidence.kind.as_deref(), Some("user_answer"));
    let _ = runtime.cancel(root);
}

#[tokio::test]
async fn the_gate_records_a_shell_review_with_the_call_it_decided() {
    use tools::tools::shell_escalation::{EscalationDecision, ShellEscalationGate};
    let bus = Arc::new(EventBus::new(64));
    let model = scripted(APPROVE);
    let runtime = crate::AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus.clone())),
        model.clone(),
    );
    let id = runtime.reserve_run_id();
    let run = ReviewRunContext::empty(&id.to_string());
    run.add_user_request(&id.to_string(), "Check the repository status");
    runtime.shared.review_runs.lock().unwrap().insert(id, run);
    let gate = SandboxEscalationGate::new(
        crate::sandbox_settings::ReviewSettings::fixed(config::EscalationApproval::Auto, false),
        Some(Arc::new(QuickModelReviewer::new(model.clone()))),
        bus.clone(),
    )
    .with_runtime(Arc::downgrade(&runtime.shared));
    let mut events = bus.subscribe();
    let ctx = tools::ToolExecutionContext {
        run_id: id.to_string(),
        thread_id: Some("thread-7".into()),
        call_id: Some("call-7".into()),
        ..Default::default()
    };

    let decision = gate.decide(&ctx, "git status", "inspect").await;
    assert!(matches!(decision, EscalationDecision::Approve));

    let diagnostics: Vec<_> = events
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Diagnostic(diagnostic) => Some(diagnostic),
            _ => None,
        })
        .collect();
    let codes: Vec<_> = diagnostics.iter().map(|d| d.code.as_str()).collect();
    assert_eq!(
        codes,
        [
            diagnostic_codes::ESCALATION_REVIEW_MANIFEST,
            diagnostic_codes::ESCALATION_REVIEW
        ],
        "the record precedes the decision"
    );
    for diagnostic in &diagnostics {
        assert_eq!(diagnostic.call_id.as_deref(), Some("call-7"));
        assert_eq!(diagnostic.thread_id.as_deref(), Some("thread-7"));
    }
    let manifest: ReviewManifest = serde_json::from_str(&diagnostics[0].detail).unwrap();
    assert_eq!(manifest.scope, "host_unsandboxed");
    let (_, user) = received(&model).await;
    assert_eq!(manifest.payload, Some(digest_of(&user)));
    assert_eq!(manifest.context.unwrap().lineage_run_ids, [id.to_string()]);
}

#[tokio::test]
async fn delegation_prompts_are_stored_as_hashes_not_text() {
    const DELEGATED: &str = "DELEGATION-needle: refactor the module and push it";
    let mut run = run_with(&[]);
    run.delegation_chain = vec![DELEGATED.into()];
    let mut fixture = Fixture::new(RULES_TEXT);
    let model = scripted(APPROVE);
    QuickModelReviewer::new(model.clone())
        .review_scoped_with_context(
            "run-1",
            "pwd",
            "check",
            Some(fixture.context(run)),
            ShellAccess::Host,
        )
        .await
        .unwrap();
    let records = fixture.diagnostics();
    assert!(!records[0].detail.contains("needle"));
    let manifest: ReviewManifest = serde_json::from_str(&records[0].detail).unwrap();
    let (_, user) = received(&model).await;
    let sent: serde_json::Value = serde_json::from_str(&user).unwrap();
    let sent_prompt = sent["context"]["delegation_chain"][0].as_str().unwrap();
    assert_eq!(sent_prompt, DELEGATED);
    assert_eq!(
        manifest.context.unwrap().delegation_chain,
        [digest_of(sent_prompt)]
    );
}

#[tokio::test]
async fn every_user_input_the_payload_carried_is_recoverable_from_the_events() {
    const COUNT: usize = 700;
    let mut fixture = Fixture::new(RULES_TEXT);
    let run = ReviewRunContext::empty("run-1");
    for index in 0..COUNT {
        run.add_request(request(
            &format!("input {index}"),
            &format!("ev-{index:04}"),
        ));
    }
    let model = scripted(APPROVE);
    QuickModelReviewer::new(model.clone())
        .review_scoped_with_context(
            "run-1",
            "pwd",
            "check",
            Some(fixture.context(run)),
            ShellAccess::Host,
        )
        .await
        .unwrap();
    let records = fixture.diagnostics();
    assert!(
        records
            .iter()
            .all(|record| record.detail.len() < 128 * 1024)
    );
    let manifest: ReviewManifest = serde_json::from_str(&records[0].detail).unwrap();
    let context = manifest.context.unwrap();
    assert_eq!(context.user_request_count, COUNT);
    assert_eq!(context.user_request_parts, records.len() - 1);
    assert!(context.user_request_parts >= 2);

    let mut ids: Vec<_> = context
        .user_requests
        .iter()
        .map(|r| r.evidence_id.clone())
        .collect();
    for (index, record) in records[1..].iter().enumerate() {
        let part: serde_json::Value = serde_json::from_str(&record.detail).unwrap();
        let part: ManifestPart = serde_json::from_value(part["manifest_part"].clone()).unwrap();
        assert_eq!(Some(&part.review_id), manifest.review_id.as_ref());
        assert_eq!(
            (part.index, part.count),
            (index, context.user_request_parts)
        );
        ids.extend(part.user_requests.iter().map(|r| r.evidence_id.clone()));
    }
    let expected: Vec<_> = (0..COUNT)
        .map(|index| Some(format!("ev-{index:04}")))
        .collect();
    assert_eq!(ids, expected, "all inputs, in payload order");
    let (_, user) = received(&model).await;
    let sent: serde_json::Value = serde_json::from_str(&user).unwrap();
    assert_eq!(
        sent["context"]["real_user_requests"]
            .as_array()
            .unwrap()
            .len(),
        COUNT
    );
}

/// A model that, like a provider adapter, notes its attempts in the log it is given.
struct AttemptingModel;

#[async_trait::async_trait]
impl crate::AgentModel for AttemptingModel {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "attempting".into()
    }

    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        let log = invocation.attempts.as_ref().expect("a review passes a log");
        for (request_id, model, fails) in [("req-1", "primary", true), ("req-2", "fallback", false)]
        {
            log.started(AttemptRecord {
                request_id: request_id.into(),
                provider: "stub".into(),
                profile: Some("stub-profile".into()),
                protocol: "stub-protocol".into(),
                model: model.into(),
                streaming: false,
                outcome: AttemptOutcome::Pending,
            });
            log.finished(
                request_id,
                if fails {
                    AttemptOutcome::Failed {
                        failure: event_bus::ProviderFailureKind::Timeout,
                    }
                } else {
                    AttemptOutcome::Completed {
                        finish_reason: "stop".into(),
                    }
                },
            );
        }
        Ok(text_response(APPROVE, FinishReason::Stop))
    }
}

#[tokio::test]
async fn the_manifest_names_each_provider_attempt_and_its_model() {
    let mut fixture = Fixture::new(RULES_TEXT);
    let verdict = QuickModelReviewer::new(Arc::new(AttemptingModel))
        .review_scoped_with_context(
            "run-1",
            "pwd",
            "check",
            Some(fixture.context(run_with(&[]))),
            ShellAccess::Host,
        )
        .await;
    assert_eq!(verdict, Ok(ReviewVerdict::Approve));
    let attempts = fixture.manifest().attempts;
    let summary: Vec<_> = attempts
        .iter()
        .map(|attempt| (attempt.request_id.as_str(), attempt.model.as_str()))
        .collect();
    assert_eq!(summary, [("req-1", "primary"), ("req-2", "fallback")]);
    assert_eq!(
        attempts[0].outcome,
        AttemptOutcome::Failed {
            failure: event_bus::ProviderFailureKind::Timeout
        }
    );
}

/// Waits for its sibling inside the model call, so both reviews are in flight
/// together, then notes one attempt whose ID is derived from its own payload.
struct OverlappingModel(Arc<tokio::sync::Barrier>);

#[async_trait::async_trait]
impl crate::AgentModel for OverlappingModel {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "overlapping".into()
    }

    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        _: Role,
        messages: &[Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        self.0.wait().await;
        let ContentBlock::Text { text } = &messages[1].content[0] else {
            panic!("a review sends its payload as text");
        };
        let request_id = format!("req-{}", &sha256_hex(text.as_bytes())[..8]);
        let log = invocation.attempts.as_ref().expect("a review passes a log");
        log.started(AttemptRecord {
            request_id: request_id.clone(),
            provider: "stub".into(),
            profile: None,
            protocol: "stub-protocol".into(),
            model: "overlapping".into(),
            streaming: false,
            outcome: AttemptOutcome::Pending,
        });
        // Let the sibling note its attempt before either review finishes.
        self.0.wait().await;
        log.finished(
            &request_id,
            AttemptOutcome::Completed {
                finish_reason: "stop".into(),
            },
        );
        Ok(text_response(APPROVE, FinishReason::Stop))
    }
}

#[tokio::test]
async fn overlapping_reviews_of_one_run_keep_their_own_attempts() {
    let mut fixture = Fixture::new(RULES_TEXT);
    let model = Arc::new(OverlappingModel(Arc::new(tokio::sync::Barrier::new(2))));
    let review = |command: &'static str| {
        let context = fixture.context(run_with(&[]));
        let reviewer = QuickModelReviewer::new(model.clone());
        async move {
            reviewer
                .review_scoped_with_context(
                    "run-1",
                    command,
                    "check",
                    Some(context),
                    ShellAccess::Host,
                )
                .await
        }
    };
    let (first, second) = tokio::join!(review("pwd"), review("ls"));
    assert_eq!(
        (first, second),
        (Ok(ReviewVerdict::Approve), Ok(ReviewVerdict::Approve))
    );
    let records = fixture.diagnostics();
    assert_eq!(records.len(), 2);
    let mut seen = Vec::new();
    for record in records {
        let manifest: ReviewManifest = serde_json::from_str(&record.detail).unwrap();
        let payload = manifest.payload.as_ref().unwrap();
        let [attempt] = manifest.attempts.as_slice() else {
            panic!("exactly its own attempt, got {:?}", manifest.attempts);
        };
        assert_eq!(
            attempt.request_id,
            format!("req-{}", &payload.sha256[..8]),
            "the attempt belongs to this review's payload"
        );
        assert!(matches!(attempt.outcome, AttemptOutcome::Completed { .. }));
        seen.push(attempt.request_id.clone());
    }
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 2, "the two reviews have different attempts");
}

#[tokio::test]
async fn credential_shaped_metadata_is_redacted_and_the_event_still_reaches_storage() {
    let secret_name = "sk-proj-abcdefghijklmnopqrstuvwxyz0123456789ABCD";
    assert!(
        secret_guard::SecretRedactor::from_env()
            .detect(secret_name)
            .is_some()
    );
    let mut fixture = Fixture::new(RULES_TEXT);
    let context = fixture.context(run_with(&[(secret_name, SkillScope::Builtin, SKILL_BODY)]));
    QuickModelReviewer::new(scripted(APPROVE))
        .review_scoped_with_context("run-1", "pwd", "check", Some(context), ShellAccess::Host)
        .await
        .unwrap();
    let record = fixture.diagnostics().remove(0);
    assert!(!record.detail.contains(secret_name));
    serde_json::from_str::<ReviewManifest>(&record.detail).expect("still valid JSON");

    // The real storage guard accepts the event, so the record is not lost.
    let dir = tempfile::tempdir().unwrap();
    let storage = storage::Storage::open(storage::StorageConfig {
        db_path: dir.path().join("secret.db"),
        ..Default::default()
    })
    .unwrap();
    storage
        .handle()
        .append_event(Some("test"), &Event::new(record))
        .expect("storage accepts the redacted record");
    storage.close();
}

// Given: a manifest recorded by an earlier build, before the final-review item existed / When:
// its JSON is read / Then: the missing item is absent, and a fresh manifest with no item omits
// the key rather than sending null
#[tokio::test]
async fn an_older_manifest_without_the_final_review_item_still_reads() {
    let mut fixture = Fixture::new(RULES_TEXT);
    let model = scripted(APPROVE);
    QuickModelReviewer::new(model)
        .review_scoped_with_context(
            "run-1",
            "pwd",
            "check",
            Some(fixture.context(run_with(&[]))),
            ShellAccess::Host,
        )
        .await
        .unwrap();
    let recorded = serde_json::to_value(fixture.manifest()).unwrap();
    assert!(
        recorded["context"].get("evorch_final_reviews").is_none(),
        "a payload with no item omits the key"
    );
    assert!(recorded["context"].get("run_verification").is_none());
    // A record written before either field existed has neither key and still reads.
    let mut old = recorded.clone();
    old["context"]
        .as_object_mut()
        .unwrap()
        .remove("evorch_final_reviews");
    old["context"]
        .as_object_mut()
        .unwrap()
        .remove("run_verification");
    let read: ReviewManifest = serde_json::from_value(old).unwrap();
    assert!(
        read.context
            .as_ref()
            .unwrap()
            .evorch_final_reviews
            .is_none()
    );
    assert!(read.context.as_ref().unwrap().run_verification.is_none());
    assert!(read.context.as_ref().unwrap().root_run_id == "run-1");
}
