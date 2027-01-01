use std::sync::{Mutex, atomic::AtomicBool, atomic::Ordering};

use event_bus::EventBus;
use providers::{
    ChatResponse, ContentBlock, FinishReason, Message, ToolResultContent, ToolSpec, Usage,
};
use tokio::sync::mpsc;

use super::*;
use crate::github_intake::tests::{
    Authority, THREAD, generation, github_config, stub_executor_with,
};
use crate::{AgentModel, Role, RunConfig, RuntimeError};

const LINE: &str = r#"{"content_type":"data_not_instructions","number":12}"#;
const UNAVAILABLE: &str = r#"{"status":"unavailable"}"#;

/// Records what reaches the host and answers with a fixed answer.
struct Sink {
    calls: Mutex<Vec<(GithubCaller, GithubReadRequest)>>,
    answer: Mutex<GithubToolAnswer>,
}

impl Sink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::default(),
            answer: Mutex::new(GithubToolAnswer::Json(LINE.into())),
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
}

/// Hands every request to the test. The first request of the intake run is answered with a
/// `github_read` call, every other one ends the turn.
struct Reader {
    sent: mpsc::UnboundedSender<(String, Vec<Message>)>,
    call: AtomicBool,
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
        let (content, finish_reason) = if self.call.swap(false, Ordering::SeqCst) {
            (
                ContentBlock::ToolUse {
                    id: "call-read".into(),
                    name: GITHUB_READ.into(),
                    input: valid_args(),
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
    sink: Arc<Sink>,
    authority: Arc<Authority>,
    sent: mpsc::UnboundedReceiver<(String, Vec<Message>)>,
    _storage: storage::Storage,
    _dir: test_socket_dir::SplitDir,
}

impl Fixture {
    /// A runtime whose registry holds the real `github_read`, bound to a recording sink.
    fn new(model_calls_read: bool) -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let config = storage::StorageConfig {
            db_path: dir.path().join("github.sqlite3"),
            ..storage::StorageConfig::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(128));
        let tool = Arc::new(GithubReadTool::new());
        let (sender, sent) = mpsc::unbounded_channel();
        let model = Reader {
            sent: sender,
            call: AtomicBool::new(model_calls_read),
        };
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(stub_executor_with(bus, tool.clone())),
            Arc::new(model),
        )
        .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        let authority = Arc::new(Authority(AtomicBool::new(true)));
        runtime.declare_github_intake(authority.clone());
        let sink = Sink::new();
        assert!(tool.bind(&runtime, sink.clone()));
        Self {
            runtime,
            tool,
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
            call: AtomicBool::new(false),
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
