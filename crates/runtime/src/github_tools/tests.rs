use std::sync::{Mutex, atomic::AtomicBool, atomic::Ordering};

use tokio::sync::oneshot;

use event_bus::EventBus;
use providers::{
    ChatResponse, ContentBlock, FinishReason, Message, ToolResultContent, ToolSpec, Usage,
};
use tokio::sync::mpsc;

use super::*;
use crate::github_intake::tests::{
    Authority, THREAD, generation, github_config, stub_executor_with_tools,
};
use crate::{AgentModel, Role, RunConfig, RuntimeError};

const LINE: &str = r#"{"content_type":"data_not_instructions","number":12}"#;
const UNAVAILABLE: &str = r#"{"status":"unavailable"}"#;

/// Records what reaches the host and answers with a fixed answer.
struct Sink {
    calls: Mutex<Vec<(GithubCaller, GithubReadRequest)>>,
    answer: Mutex<GithubToolAnswer>,
    comments: Mutex<Vec<(GithubCaller, GithubCommentRequest)>>,
    comment_answer: Mutex<GithubCommentAnswer>,
    /// Set by a test that holds a comment open.
    gate: Mutex<Option<CommentGate>>,
}

impl Sink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::default(),
            answer: Mutex::new(GithubToolAnswer::Json(LINE.into())),
            comments: Mutex::default(),
            comment_answer: Mutex::new(GithubCommentAnswer::OutcomeUnknown),
            gate: Mutex::default(),
        })
    }

    fn calls(&self) -> Vec<(GithubCaller, GithubReadRequest)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl GithubToolSink for Sink {
    async fn read(&self, caller: &GithubCaller, request: GithubReadRequest) -> GithubToolAnswer {
        self.calls.lock().unwrap().push((caller.clone(), request));
        self.answer.lock().unwrap().clone()
    }

    async fn comment(
        &self,
        caller: &GithubCaller,
        request: GithubCommentRequest,
    ) -> GithubCommentAnswer {
        self.comments
            .lock()
            .unwrap()
            .push((caller.clone(), request));
        let gate = self.gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.entered.send(()).unwrap();
            gate.release.await.unwrap();
            gate.finished.send(()).unwrap();
        }
        self.comment_answer.lock().unwrap().clone()
    }
}

/// Holds a sink's `comment` open between two signals.
struct CommentGate {
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
    finished: oneshot::Sender<()>,
}

/// Hands every request to the test. The first request of the intake run is answered with the
/// given call, every other one ends the turn.
struct Reader {
    sent: mpsc::UnboundedSender<(String, Vec<Message>)>,
    call: Mutex<Option<(&'static str, Value)>>,
}

#[async_trait::async_trait]
impl AgentModel for Reader {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }

    async fn complete(
        &self,
        context: &crate::AgentInvocationContext,
        _: Role,
        messages: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        let _ = self.sent.send((context.run_id.clone(), messages.to_vec()));
        let call = self.call.lock().unwrap().take();
        let (content, finish_reason) = if let Some((name, input)) = call {
            (
                ContentBlock::ToolUse {
                    id: "call-read".into(),
                    name: name.into(),
                    input,
                },
                FinishReason::ToolUse,
            )
        } else {
            (
                ContentBlock::Text {
                    text: "done".into(),
                },
                FinishReason::Stop,
            )
        };
        Ok(ChatResponse {
            usage_reported: true,
            message: Message {
                role: providers::Role::Assistant,
                content: vec![content],
            },
            finish_reason,
            usage: Usage::default(),
        })
    }
}

struct Fixture {
    runtime: AgentRuntime,
    tool: Arc<GithubReadTool>,
    comment: Arc<GithubCommentTool>,
    sink: Arc<Sink>,
    authority: Arc<Authority>,
    sent: mpsc::UnboundedReceiver<(String, Vec<Message>)>,
    _storage: storage::Storage,
    _dir: test_socket_dir::SplitDir,
}

impl Fixture {
    /// A runtime whose registry holds the real `github_read` and `github_comment`, bound to a
    /// recording sink.
    fn new(model_calls_read: bool) -> Self {
        Self::calling(model_calls_read.then(|| (GITHUB_READ, valid_args())))
    }

    fn calling(first_call: Option<(&'static str, Value)>) -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let config = storage::StorageConfig {
            db_path: dir.path().join("github.sqlite3"),
            ..storage::StorageConfig::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(128));
        let tool = Arc::new(GithubReadTool::new());
        let comment = Arc::new(GithubCommentTool::new());
        let (sender, sent) = mpsc::unbounded_channel();
        let model = Reader {
            sent: sender,
            call: Mutex::new(first_call),
        };
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(stub_executor_with_tools(bus, tool.clone(), comment.clone())),
            Arc::new(model),
        )
        .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        let authority = Arc::new(Authority(AtomicBool::new(true)));
        runtime.declare_github_intake(authority.clone());
        let sink = Sink::new();
        assert!(tool.bind(&runtime, sink.clone()));
        assert!(comment.bind(&runtime, sink.clone()));
        Self {
            runtime,
            tool,
            comment,
            sink,
            authority,
            sent,
            _storage: storage,
            _dir: dir,
        }
    }

    /// A live intake root, once its first request was sent.
    async fn intake(&mut self) -> RunId {
        let run = self.start(THREAD, github_config());
        self.request_of(run).await;
        run
    }

    fn start(&self, thread: &str, config: RunConfig) -> RunId {
        self.runtime
            .delegate_chat(thread, Role::Orchestrator, "hi".into(), config)
            .unwrap()
    }

    /// The next request of `run`; requests of other runs are passed over.
    async fn request_of(&mut self, run: RunId) -> Vec<Message> {
        loop {
            let (sender, messages) = self.sent.recv().await.expect("the model is alive");
            if sender == run.to_string() {
                return messages;
            }
        }
    }

    async fn call(&self, run: &str, thread: Option<&str>, args: Value) -> ToolResult {
        call(&self.tool, run, thread, args).await
    }
}

async fn call(tool: &GithubReadTool, run: &str, thread: Option<&str>, args: Value) -> ToolResult {
    let context = ToolExecutionContext {
        run_id: run.into(),
        thread_id: thread.map(str::to_owned),
        ..ToolExecutionContext::default()
    };
    tool.execute_with_context(&context, args).await.unwrap()
}

fn valid_args() -> Value {
    json!({"repo": "Owner/Name", "kind": "issue", "number": 12})
}

#[test]
fn read_spec_is_fixed_and_stateless() {
    let tool = GithubReadTool::new();
    assert_eq!(tool.name(), "github_read");
    assert_eq!(tool.description(), DESCRIPTION);
    assert_eq!(
        tool.schema(),
        json!({
            "type": "object", "additionalProperties": false,
            "required": ["repo", "kind", "number"],
            "properties": {
                "repo": {"type": "string", "minLength": 3, "maxLength": 140},
                "kind": {"type": "string", "enum": ["issue", "pull_request", "discussion"]},
                "number": {"type": "integer", "minimum": 1, "maximum": 2_147_483_647_u32},
                "comments_page": {"type": "string", "minLength": 1, "maxLength": 256}
            }
        })
    );
    assert_eq!(tool.permissions(), Permissions::read_only());
    assert_eq!(tool.execution_mode(), tools::ToolExecutionMode::Exclusive);
    assert!(!tool.fixed_host_description());
}

#[tokio::test]
async fn arguments_refuse_unknown_fields_and_bad_values() {
    let mut fixture = Fixture::new(false);
    let run = fixture.intake().await.to_string();
    let with = |key: &str, value: Value| {
        let mut args = valid_args();
        args[key] = value;
        args
    };
    let bad = [
        with("extra", json!(true)),
        with("kind", json!("commit")),
        with("number", json!(0)),
        with("number", json!(2_147_483_648_u32)),
        with("repo", json!("owner")),
        with("repo", json!("owner/name/more")),
        with("repo", json!("-owner/name")),
        with("repo", json!("own_er/name")),
        with("repo", json!("owner/..")),
        with("repo", json!("owner/na me")),
        with("repo", json!(format!("{}/name", "o".repeat(40)))),
        with("repo", json!(format!("owner/{}", "n".repeat(101)))),
        with("comments_page", json!("@file")),
        with("comments_page", json!("")),
        with("comments_page", json!("c".repeat(257))),
    ];
    for args in bad {
        let result = fixture.call(&run, Some(THREAD), args.clone()).await;
        assert!(result.is_error, "{args}");
        assert_eq!(result.content, "invalid arguments", "{args}");
    }
    assert!(fixture.sink.calls().is_empty());

    let longest = with("comments_page", json!("c".repeat(256)));
    assert_eq!(
        fixture.call(&run, Some(THREAD), longest).await.content,
        LINE
    );
}

#[tokio::test]
async fn unbound_or_dropped_runtime_answers_unavailable() {
    let unbound = GithubReadTool::new();
    let result = call(&unbound, "run-1", Some(THREAD), valid_args()).await;
    assert_eq!(result.content, UNAVAILABLE);
    assert_eq!(
        unbound.execute(valid_args()).await.unwrap().content,
        UNAVAILABLE
    );

    let bus = Arc::new(EventBus::new(8));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        Arc::new(Reader {
            sent: mpsc::unbounded_channel().0,
            call: Mutex::default(),
        }),
    );
    let orphan = GithubReadTool::new();
    let sink = Sink::new();
    assert!(orphan.bind(&runtime, sink.clone()));
    assert!(!orphan.bind(&runtime, Sink::new()), "a tool is bound once");
    let weak = runtime.downgrade();
    drop(runtime);
    assert!(weak.upgrade().is_none(), "the runtime must be gone");
    let result = call(&orphan, "run-1", Some(THREAD), valid_args()).await;
    assert_eq!(result.content, UNAVAILABLE);
    assert!(sink.calls().is_empty());
}

#[tokio::test]
async fn live_current_intake_call_reaches_sink_with_runtime_stamped_caller() {
    let mut fixture = Fixture::new(true);
    let run = fixture.start(THREAD, github_config());
    let first = fixture.request_of(run).await;
    let second = fixture.request_of(run).await;

    let calls = fixture.sink.calls();
    let [(caller, request)] = calls.as_slice() else {
        panic!("expected one call, got {calls:?}");
    };
    assert_eq!(caller.run, run);
    assert_eq!(caller.thread, THREAD);
    assert_eq!(caller.generation, generation());
    assert_eq!(
        request,
        &GithubReadRequest {
            owner: "owner".into(),
            name: "name".into(),
            kind: GithubItemKind::Issue,
            number: 12,
            comments_page: None,
        }
    );

    // Appended at the end: the first request, the assistant's call, then the result.
    assert_eq!(second.len(), first.len() + 2);
    assert_eq!(second[..first.len()], first[..]);
    assert!(matches!(
        second[first.len()].content.as_slice(),
        [ContentBlock::ToolUse { name, .. }] if name == GITHUB_READ
    ));
    assert_eq!(
        second[first.len() + 1].content,
        [ContentBlock::ToolResult {
            tool_call_id: "call-read".into(),
            content: vec![ToolResultContent::Text { text: LINE.into() }],
            is_error: false,
        }]
    );
}

#[tokio::test]
async fn not_current_wrong_thread_or_non_intake_caller_never_reaches_sink() {
    let mut fixture = Fixture::new(false);
    let run = fixture.intake().await.to_string();
    let ordinary = fixture.start(
        "thread-chat",
        RunConfig {
            interactive: true,
            keep_alive: true,
            conversation: true,
            ..RunConfig::default()
        },
    );
    fixture.request_of(ordinary).await;
    let ordinary = ordinary.to_string();

    let cases = [
        (run.as_str(), None),
        (run.as_str(), Some("thread-chat")),
        (ordinary.as_str(), Some("thread-chat")),
        (ordinary.as_str(), Some(THREAD)),
        ("run-999999", Some(THREAD)),
        ("not-a-run", Some(THREAD)),
    ];
    for (run, thread) in cases {
        let result = fixture.call(run, thread, valid_args()).await;
        assert_eq!(result.content, UNAVAILABLE, "{run} {thread:?}");
    }

    fixture.authority.0.store(false, Ordering::SeqCst);
    let result = fixture.call(&run, Some(THREAD), valid_args()).await;
    assert_eq!(result.content, UNAVAILABLE);
    fixture.authority.0.store(true, Ordering::SeqCst);

    let id = run.parse().unwrap();
    fixture
        .runtime
        .stop(id, crate::StopScope::SelfOnly)
        .unwrap();
    fixture.runtime.wait(id).await.unwrap();
    let result = fixture.call(&run, Some(THREAD), valid_args()).await;
    assert_eq!(result.content, UNAVAILABLE);
    assert!(fixture.sink.calls().is_empty());
}

#[tokio::test]
async fn caller_live_follows_authority() {
    let mut fixture = Fixture::new(false);
    let run = fixture.intake().await;
    fixture
        .call(&run.to_string(), Some(THREAD), valid_args())
        .await;
    let live = fixture.sink.calls()[0].0.live.clone();
    assert!(live.is_live());
    fixture.authority.0.store(false, Ordering::SeqCst);
    assert!(!live.is_live());
    fixture.authority.0.store(true, Ordering::SeqCst);
    assert!(live.is_live());
    fixture
        .runtime
        .stop(run, crate::StopScope::SelfOnly)
        .unwrap();
    assert!(!live.is_live(), "a stopped run is not live");
}

#[tokio::test]
async fn answers_map_to_fixed_status_lines() {
    let mut fixture = Fixture::new(false);
    let run = fixture.intake().await.to_string();
    let longest = "x".repeat(16_384);
    let cases = [
        (GithubToolAnswer::Unavailable, UNAVAILABLE),
        (
            GithubToolAnswer::GhUnavailable,
            r#"{"status":"gh_unavailable"}"#,
        ),
        (
            GithubToolAnswer::RateLimited,
            r#"{"status":"rate_limited"}"#,
        ),
        (GithubToolAnswer::Json(longest.clone()), longest.as_str()),
        (GithubToolAnswer::Json("x".repeat(16_385)), UNAVAILABLE),
    ];
    for (answer, expected) in cases {
        *fixture.sink.answer.lock().unwrap() = answer;
        let result = fixture.call(&run, Some(THREAD), valid_args()).await;
        assert!(!result.is_error);
        assert_eq!(result.content, expected);
    }

    // The line is marked as structured: a credential written with a JSON escape is found in
    // the decoded string.
    let credential = format!(r"gh\u0070_{}", "a".repeat(36));
    *fixture.sink.answer.lock().unwrap() =
        GithubToolAnswer::Json(format!(r#"{{"t":"{credential}"}}"#));
    let mut result = fixture.call(&run, Some(THREAD), valid_args()).await;
    result.redact_for_agent();
    assert!(result.has_agent_redactions());
    assert!(!result.content.contains(&credential));
}

impl Fixture {
    async fn post(&self, run: &str, thread: Option<&str>, args: Value) -> ToolResult {
        self.comment
            .execute_with_context(&context(run, thread), args)
            .await
            .unwrap()
    }
}

fn context(run: &str, thread: Option<&str>) -> ToolExecutionContext {
    ToolExecutionContext {
        run_id: run.into(),
        thread_id: thread.map(str::to_owned),
        ..ToolExecutionContext::default()
    }
}

fn comment_args() -> Value {
    json!({"repo": "Owner/Name", "kind": "issue", "number": 12, "body": "Thanks."})
}

const OUTCOME_UNKNOWN: &str = r#"{"status":"outcome_unknown"}"#;

#[test]
fn comment_spec_is_fixed_and_stateless() {
    let tool = GithubCommentTool::new();
    assert_eq!(tool.name(), "github_comment");
    assert_eq!(tool.description(), COMMENT_DESCRIPTION);
    assert_eq!(
        tool.schema(),
        json!({
            "type": "object", "additionalProperties": false,
            "required": ["repo", "kind", "number", "body"],
            "properties": {
                "repo": {"type": "string", "minLength": 3, "maxLength": 140},
                "kind": {"type": "string", "enum": ["issue", "pull_request", "discussion"]},
                "number": {"type": "integer", "minimum": 1, "maximum": 2_147_483_647_u32},
                "body": {"type": "string", "minLength": 1, "maxLength": 1000}
            }
        })
    );
    assert_eq!(tool.permissions(), Permissions::read_only());
    assert_eq!(tool.execution_mode(), tools::ToolExecutionMode::Exclusive);
    assert!(!tool.fixed_host_description());
}

#[tokio::test]
async fn comment_arguments_refused_before_sink() {
    let mut fixture = Fixture::new(false);
    let run = fixture.intake().await.to_string();
    let with = |key: &str, value: Value| {
        let mut args = comment_args();
        args[key] = value;
        args
    };
    let mut missing = comment_args();
    missing.as_object_mut().unwrap().remove("body");
    let bad = [
        missing,
        // The fields in order are not the object the schema asks for.
        json!(["Owner/Name", "issue", 12, "Thanks."]),
        with("extra", json!(true)),
        with("kind", json!("commit")),
        with("number", json!(0)),
        with("number", json!(2_147_483_648_u32)),
        with("repo", json!("owner")),
        with("body", json!("")),
        with("body", json!("  \n \u{3000}")),
        with("body", json!("é".repeat(1_001))),
        with("body", json!("a\rb")),
        with("body", json!("a\tb")),
        with("body", json!("a\u{7}b")),
        with("body", json!("a\u{85}b")),
    ];
    for args in bad {
        let result = fixture.post(&run, Some(THREAD), args.clone()).await;
        assert!(result.is_error, "{args}");
        assert_eq!(result.content, "invalid arguments", "{args}");
    }
    assert!(fixture.sink.comments.lock().unwrap().is_empty());

    let longest = format!("é\n{}", "é".repeat(998));
    let result = fixture
        .post(&run, Some(THREAD), with("body", json!(longest)))
        .await;
    assert_eq!(result.content, OUTCOME_UNKNOWN);
    assert_eq!(fixture.sink.comments.lock().unwrap()[0].1.body, longest);
}

#[tokio::test]
async fn comment_caller_stamped_by_runtime() {
    let mut fixture = Fixture::new(false);
    let run = fixture.intake().await;

    fixture
        .post(&run.to_string(), Some(THREAD), comment_args())
        .await;

    let calls = fixture.sink.comments.lock().unwrap().clone();
    let [(caller, request)] = calls.as_slice() else {
        panic!("expected one comment, got {calls:?}");
    };
    assert_eq!(caller.run, run);
    assert_eq!(caller.thread, THREAD);
    assert_eq!(caller.generation, generation());
    assert_eq!(
        caller.incarnation,
        fixture.runtime.run_incarnation(run).unwrap()
    );
    assert!(caller.live.is_live());
    assert_eq!(
        request,
        &GithubCommentRequest {
            owner: "owner".into(),
            name: "name".into(),
            kind: GithubItemKind::Issue,
            number: 12,
            body: "Thanks.".into(),
        }
    );
}

#[tokio::test]
async fn comment_not_current_never_reaches_sink() {
    let unbound = GithubCommentTool::new();
    let result = unbound
        .execute_with_context(&context("run-1", Some(THREAD)), comment_args())
        .await
        .unwrap();
    assert_eq!(result.content, UNAVAILABLE);
    assert_eq!(
        unbound.execute(comment_args()).await.unwrap().content,
        UNAVAILABLE
    );

    let mut fixture = Fixture::new(false);
    let run = fixture.intake().await;
    let text = run.to_string();
    for (run, thread) in [
        (text.as_str(), None),
        (text.as_str(), Some("thread-chat")),
        ("run-999999", Some(THREAD)),
    ] {
        let result = fixture.post(run, thread, comment_args()).await;
        assert_eq!(result.content, UNAVAILABLE, "{run} {thread:?}");
    }
    fixture.authority.0.store(false, Ordering::SeqCst);
    let result = fixture.post(&text, Some(THREAD), comment_args()).await;
    assert_eq!(result.content, UNAVAILABLE);
    fixture.authority.0.store(true, Ordering::SeqCst);
    fixture
        .runtime
        .stop(run, crate::StopScope::SelfOnly)
        .unwrap();
    fixture.runtime.wait(run).await.unwrap();
    let result = fixture.post(&text, Some(THREAD), comment_args()).await;
    assert_eq!(result.content, UNAVAILABLE);
    assert!(fixture.sink.comments.lock().unwrap().is_empty());
}

// Given: the caller recorded for a call of a live intake
// When: the run is stopped and explicitly resumed under the same run id
// Then: that caller stays dead although the run is a current intake again
#[tokio::test]
async fn caller_live_false_after_stop_and_resume_same_run() {
    let mut fixture = Fixture::new(false);
    let run = fixture.intake().await;
    let text = run.to_string();
    fixture.call(&text, Some(THREAD), valid_args()).await;
    let recorded = fixture.sink.calls()[0].0.clone();
    assert!(recorded.live.is_live());

    fixture
        .runtime
        .stop(run, crate::StopScope::SelfOnly)
        .unwrap();
    fixture.runtime.wait(run).await.unwrap();
    assert_eq!(
        fixture.runtime.resume_chat(run, github_config()).unwrap(),
        run
    );

    assert_eq!(
        fixture.runtime.github_intake_caller(run, THREAD),
        Some(generation())
    );
    assert!(!recorded.live.is_live());
    fixture.post(&text, Some(THREAD), comment_args()).await;
    let resumed = fixture.sink.comments.lock().unwrap()[0].0.clone();
    assert!(resumed.live.is_live());
    assert_ne!(resumed.incarnation, recorded.incarnation);
}

#[tokio::test]
async fn comment_answers_map_to_fixed_lines() {
    let mut fixture = Fixture::new(false);
    let run = fixture.intake().await.to_string();
    let posted = |url: Option<&str>| GithubCommentAnswer::Posted {
        url: url.map(str::to_owned),
    };
    let url = "https://github.com/owner/name/issues/12#issuecomment-9";
    let longest = format!("https://github.com/{}", "a".repeat(281));
    let no_url = r#"{"status":"posted","url":null}"#;
    let cases = [
        (
            posted(Some(url)),
            format!(r#"{{"status":"posted","url":"{url}"}}"#),
        ),
        (
            posted(Some(&longest)),
            format!(r#"{{"status":"posted","url":"{longest}"}}"#),
        ),
        (posted(Some(&format!("{longest}a"))), no_url.into()),
        (
            posted(Some("https://example.com/owner/name")),
            no_url.into(),
        ),
        (
            posted(Some("https://github.com/owner/name?token=1")),
            no_url.into(),
        ),
        (posted(Some("https://github.com/a b")), no_url.into()),
        (posted(None), no_url.into()),
        (GithubCommentAnswer::OutcomeUnknown, OUTCOME_UNKNOWN.into()),
        (
            GithubCommentAnswer::RateLimited,
            r#"{"status":"rate_limited"}"#.into(),
        ),
        (
            GithubCommentAnswer::GhUnavailable,
            r#"{"status":"gh_unavailable"}"#.into(),
        ),
        (
            GithubCommentAnswer::TextRejected,
            r#"{"status":"text_rejected"}"#.into(),
        ),
        (GithubCommentAnswer::Unavailable, UNAVAILABLE.into()),
    ];
    for (answer, expected) in cases {
        *fixture.sink.comment_answer.lock().unwrap() = answer;
        let result = fixture.post(&run, Some(THREAD), comment_args()).await;
        assert!(!result.is_error);
        assert_eq!(result.content, expected);
    }
}

// Given: a comment the host is still working on
// When: the tool future is dropped, as a stopping run drops it
// Then: the host's call still runs to its end
#[tokio::test]
async fn comment_completes_after_tool_future_dropped() {
    let mut fixture = Fixture::new(false);
    let run = fixture.intake().await.to_string();
    let (entered_tx, entered) = oneshot::channel();
    let (release, release_rx) = oneshot::channel();
    let (finished_tx, finished) = oneshot::channel();
    *fixture.sink.gate.lock().unwrap() = Some(CommentGate {
        entered: entered_tx,
        release: release_rx,
        finished: finished_tx,
    });

    let mut call = Box::pin(fixture.post(&run, Some(THREAD), comment_args()));
    tokio::select! {
        result = &mut call => panic!("the comment is held open: {result:?}"),
        entered = entered => entered.unwrap(),
    }
    drop(call);
    release.send(()).unwrap();

    finished.await.unwrap();
}

#[tokio::test]
async fn comment_round_trip_appended_at_end() {
    let mut fixture = Fixture::calling(Some((GITHUB_COMMENT, comment_args())));
    *fixture.sink.comment_answer.lock().unwrap() = GithubCommentAnswer::Posted {
        url: Some("https://github.com/owner/name/issues/12#issuecomment-1".into()),
    };

    let run = fixture.start(THREAD, github_config());
    let first = fixture.request_of(run).await;
    let second = fixture.request_of(run).await;

    assert_eq!(second.len(), first.len() + 2);
    assert_eq!(second[..first.len()], first[..]);
    assert!(matches!(
        second[first.len()].content.as_slice(),
        [ContentBlock::ToolUse { name, .. }] if name == GITHUB_COMMENT
    ));
    assert_eq!(
        second[first.len() + 1].content,
        [ContentBlock::ToolResult {
            tool_call_id: "call-read".into(),
            content: vec![ToolResultContent::Text {
                text: r#"{"status":"posted","url":"https://github.com/owner/name/issues/12#issuecomment-1"}"#.into(),
            }],
            is_error: false,
        }]
    );
}
