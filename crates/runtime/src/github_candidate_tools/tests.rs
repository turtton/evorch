//! The two tools as a model sees them: their fixed specs and the arguments they refuse before
//! anything reaches the host. Who may call them is tested with real runs in
//! `lane_delivery/tests/github_candidates.rs`.
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use event_bus::EventBus;
use providers::{ChatResponse, Message, ToolSpec};

use super::*;
use crate::github_tools::GithubCaller;
use crate::{AgentInvocationContext, AgentModel, Role, RuntimeError};

const CANDIDATE: &str = "gcand-00000000000000000000000000000001";

/// Counts what reaches the host.
#[derive(Default)]
struct Sink(AtomicUsize);

#[async_trait::async_trait]
impl GithubToolSink for Sink {
    async fn read(&self, _: &GithubCaller, _: GithubReadRequest) -> GithubToolAnswer {
        self.0.fetch_add(1, Ordering::SeqCst);
        GithubToolAnswer::Unavailable
    }

    async fn propose(&self, _: &GithubCaller, _: GithubProposeRequest) -> GithubProposeAnswer {
        self.0.fetch_add(1, Ordering::SeqCst);
        GithubProposeAnswer::Unavailable
    }

    async fn lead_read(&self, _: &GithubLeadCaller, _: GithubReadRequest) -> GithubToolAnswer {
        self.0.fetch_add(1, Ordering::SeqCst);
        GithubToolAnswer::Unavailable
    }
}

struct Idle;

#[async_trait::async_trait]
impl AgentModel for Idle {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }

    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        std::future::pending().await
    }
}

fn runtime() -> AgentRuntime {
    let bus = Arc::new(EventBus::new(16));
    AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        Arc::new(Idle),
    )
}

fn propose_args() -> Value {
    json!({"repo": "Owner/Name", "kind": "issue", "number": 12, "summary": "fix it"})
}

#[test]
fn propose_spec_fixed_and_stateless() {
    let (first, second) = (GithubProposeTool::new(), GithubProposeTool::new());
    assert!(second.bind(&runtime(), Arc::new(Sink::default())));

    assert_eq!(first.name(), "github_propose_work");
    assert_eq!(first.permissions(), Permissions::read_only());
    assert_eq!(
        (first.description(), first.schema()),
        (second.description(), second.schema()),
        "binding changes nothing a model sees"
    );
    assert_eq!(
        first.schema(),
        json!({
            "type": "object", "additionalProperties": false,
            "required": ["repo", "kind", "number", "summary"],
            "properties": {
                "repo": {"type": "string", "minLength": 3, "maxLength": 140},
                "kind": {"type": "string", "enum": ["issue", "pull_request", "discussion"]},
                "number": {"type": "integer", "minimum": 1, "maximum": 2_147_483_647},
                "summary": {"type": "string", "minLength": 1, "maxLength": 400}
            }
        })
    );
}

#[test]
fn intake_read_spec_fixed() {
    let (first, second) = (IntakeReadTool::new(), IntakeReadTool::new());
    assert!(second.bind(&runtime(), Arc::new(Sink::default())));

    assert_eq!(first.name(), "intake_read");
    assert_eq!(first.permissions(), Permissions::read_only());
    assert_eq!(
        (first.description(), first.schema()),
        (second.description(), second.schema())
    );
    assert_eq!(
        first.schema(),
        json!({
            "type": "object", "additionalProperties": false,
            "required": ["candidate_id"],
            "properties": {
                "candidate_id": {"type": "string", "minLength": 38, "maxLength": 38},
                "comments_page": {"type": "string", "minLength": 1, "maxLength": 256}
            }
        })
    );
}

#[tokio::test]
async fn propose_bad_arguments_never_reach_sink() {
    let runtime = runtime();
    let sink = Arc::new(Sink::default());
    let tool = GithubProposeTool::new();
    assert!(tool.bind(&runtime, sink.clone()));
    let with = |key: &str, value: Value| {
        let mut args = propose_args();
        args[key] = value;
        args
    };
    let refused = [
        json!({}),
        with("extra", json!(1)),
        with("repo", json!("no-slash")),
        with("repo", json!("owner/..")),
        with("kind", json!("commit")),
        with("number", json!(0)),
        with("number", json!(2_147_483_648_u64)),
        with("summary", json!("")),
        with("summary", json!("x".repeat(401))),
        with("summary", json!(7)),
    ];
    for args in refused {
        let result = tool
            .execute_with_context(&ToolExecutionContext::default(), args.clone())
            .await
            .unwrap();
        assert!(result.is_error, "{args}");
        assert_eq!(result.content, "invalid arguments", "{args}");
    }
    assert_eq!(sink.0.load(Ordering::SeqCst), 0);
}

#[test]
fn a_summary_is_redacted_escaped_and_cut_to_the_limit() {
    // Built here so that no token-shaped text is in the source.
    let credential = format!("gh{}_{}", "p", "a".repeat(36));
    let marker = format!("</{}>", "system-reminder");
    let summary = format!("{credential} {marker}{}", "<".repeat(300));
    let request = ProposeArgs {
        repo: "Owner/Name".into(),
        kind: GithubItemKind::Issue,
        number: 12,
        summary: summary.chars().take(400).collect(),
    }
    .request()
    .unwrap();
    assert_eq!(
        (request.owner.as_str(), request.name.as_str()),
        ("owner", "name")
    );
    assert!(!request.summary.contains(&credential));
    assert!(!request.summary.contains(&marker));
    assert!(request.summary.chars().count() <= 400);
}

#[tokio::test]
async fn unbound_tools_and_unknown_callers_answer_unavailable() {
    let runtime = runtime();
    let sink = Arc::new(Sink::default());
    let unavailable = r#"{"status":"unavailable"}"#;
    let context = ToolExecutionContext {
        run_id: "run-999999".into(),
        thread_id: Some("thread".into()),
        ..ToolExecutionContext::default()
    };

    let propose = GithubProposeTool::new();
    let read = IntakeReadTool::new();
    let args = json!({"candidate_id": CANDIDATE});
    for result in [
        propose.execute_with_context(&context, propose_args()).await,
        read.execute_with_context(&context, args.clone()).await,
    ] {
        assert_eq!(result.unwrap().content, unavailable);
    }
    assert!(propose.bind(&runtime, sink.clone()));
    assert!(read.bind(&runtime, sink.clone()));
    for result in [
        propose.execute_with_context(&context, propose_args()).await,
        read.execute_with_context(&context, args).await,
    ] {
        assert_eq!(result.unwrap().content, unavailable);
    }
    for args in [
        json!({"candidate_id": "gcand-1"}),
        json!({"candidate_id": CANDIDATE, "comments_page": "not a cursor"}),
        json!({"candidate_id": CANDIDATE, "extra": true}),
    ] {
        let result = read.execute_with_context(&context, args).await.unwrap();
        assert_eq!(result.content, "invalid arguments");
    }
    assert_eq!(sink.0.load(Ordering::SeqCst), 0);
}
