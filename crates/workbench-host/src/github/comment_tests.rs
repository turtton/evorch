//! The comment sink over the installed host: a real runtime, storage and settings file, a
//! scripted process runner and synthetic answers. No test runs `gh`.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use config::GithubGeneration;
use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event, EventKind, EventReceiver};
use providers::{
    ChatResponse, ContentBlock, FinishReason, Message, ToolResultContent, ToolSpec, Usage,
};
use runtime::discord_tools::CallerLive;
use runtime::github_intake::GITHUB_COMMENT;
use runtime::github_tools::{
    GithubCaller, GithubCommentAnswer, GithubCommentRequest, GithubCommentTool, GithubItemKind,
    GithubReadRequest, GithubToolAnswer, GithubToolSink,
};
use runtime::pull_requests::{ProcessError, ProcessOutput, ProcessRunner, ProcessSpec, ReapedRun};
use runtime::{AgentInvocationContext, AgentModel, Role, RunId, RuntimeError};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use storage::github_comment::{CommentAttempt, CommentState};
use tokio::sync::{Notify, mpsc, oneshot};
use tools::{Tool, ToolExecutionContext};

use super::*;
use crate::commands::{HostCommand, StopExpectation};
use crate::github::gh::{COMMENT_STDOUT_LIMIT, graphql_arguments};
use crate::github::host;
use crate::github::ingress_tests::{Harness, T, run_of};
use crate::github::read::GithubReadSink;

const OTHER: &str = "thread-other";
const NOW: i64 = 1_800_000_000_000;
const HOUR_MS: i64 = 3_600_000;

/// Answers a lookup and a POST from their own arguments unless a test queued something else,
/// and can hold either until the test lets it go on.
#[derive(Default)]
struct GatedRunner {
    lookups: Mutex<Vec<ProcessSpec>>,
    posts: Mutex<Vec<ProcessSpec>>,
    answers: Mutex<VecDeque<Result<ProcessOutput, ProcessError>>>,
    outcomes: Mutex<VecDeque<ReapedRun>>,
    hold_lookup: AtomicBool,
    hold_post: AtomicBool,
    arrived: Notify,
    release: Notify,
}

fn argument<'a>(spec: &'a ProcessSpec, name: &str) -> &'a str {
    let prefix = format!("{name}=");
    spec.args
        .iter()
        .find_map(|argument| argument.strip_prefix(&prefix))
        .unwrap()
}

fn exited(code: i32, stdout: &str, stderr: &str) -> ProcessOutput {
    ProcessOutput {
        exit_code: Some(code),
        stdout: stdout.as_bytes().to_vec(),
        stdout_truncated: false,
        stderr: stderr.as_bytes().to_vec(),
        stderr_truncated: false,
    }
}

fn item_url(path: &str, number: u32) -> String {
    format!("https://github.com/octo/app/{path}/{number}")
}

fn comment_url(path: &str, number: u32) -> String {
    let anchor = if path == "discussions" {
        "discussioncomment"
    } else {
        "issuecomment"
    };
    format!("{}#{anchor}-1", item_url(path, number))
}

/// The answer of a lookup about `octo/app`, whose item `author` wrote and `alice` asks about.
fn found(field: &str, path: &str, number: u32, author: Value) -> Value {
    let mut repository = serde_json::Map::new();
    repository.insert(
        field.into(),
        json!({
            "id": format!("I_{path}_{number}"), "number": number,
            "url": item_url(path, number), "author": author,
        }),
    );
    json!({"data": {"viewer": {"login": "alice"}, "repository": repository}})
}

fn issue_by(author: &str) -> Value {
    found(
        "issue",
        "issues",
        12,
        json!({"__typename": "User", "login": author}),
    )
}

/// The answer of a mutation that created a comment at `url`.
fn created(mutation: &str, url: &str) -> String {
    let data = if mutation.contains("addDiscussionComment") {
        json!({"addDiscussionComment": {"comment": {"url": url}}})
    } else {
        json!({"addComment": {"commentEdge": {"node": {"url": url}}}})
    };
    json!({ "data": data }).to_string()
}

#[async_trait::async_trait]
impl ProcessRunner for GatedRunner {
    async fn run(&self, spec: ProcessSpec) -> Result<ProcessOutput, ProcessError> {
        self.lookups.lock().unwrap().push(spec.clone());
        if self.hold_lookup.load(Ordering::SeqCst) {
            self.arrived.notify_one();
            self.release.notified().await;
        }
        if let Some(answer) = self.answers.lock().unwrap().pop_front() {
            return answer;
        }
        let query = argument(&spec, "query");
        let (field, path) = if query.contains("pullRequest(") {
            ("pullRequest", "pull")
        } else if query.contains("discussion(") {
            ("discussion", "discussions")
        } else {
            ("issue", "issues")
        };
        let number = argument(&spec, "number").parse().unwrap();
        let author = json!({"__typename": "User", "login": "carol"});
        let answer = found(field, path, number, author).to_string();
        Ok(exited(0, &answer, ""))
    }

    async fn run_reaped(&self, spec: ProcessSpec, deadline: Duration) -> ReapedRun {
        assert_eq!(deadline, Duration::from_secs(30));
        self.posts.lock().unwrap().push(spec.clone());
        if self.hold_post.load(Ordering::SeqCst) {
            self.arrived.notify_one();
            self.release.notified().await;
        }
        if let Some(outcome) = self.outcomes.lock().unwrap().pop_front() {
            return outcome;
        }
        let (_, item) = argument(&spec, "id").split_once('_').unwrap();
        let (path, number) = item.split_once('_').unwrap();
        let url = comment_url(path, number.parse().unwrap());
        ReapedRun::Exited(exited(0, &created(argument(&spec, "query"), &url), ""))
    }
}

/// Hands every request to the test. The first one is answered with the scripted
/// `github_comment` call, if there is one; every other one ends the turn.
struct Scripted {
    sent: mpsc::UnboundedSender<Vec<Message>>,
    call: Mutex<Option<Value>>,
}

#[async_trait::async_trait]
impl AgentModel for Scripted {
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        messages: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        let _ = self.sent.send(messages.to_vec());
        let (content, finish_reason) = match self.call.lock().unwrap().take() {
            Some(input) => (
                ContentBlock::ToolUse {
                    id: "call-comment".into(),
                    name: GITHUB_COMMENT.into(),
                    input,
                },
                FinishReason::ToolUse,
            ),
            None => (
                ContentBlock::Text {
                    text: "done".into(),
                },
                FinishReason::Stop,
            ),
        };
        Ok(ChatResponse {
            usage_reported: true,
            message: Message {
                role: providers::Role::Assistant,
                content: vec![content],
            },
            usage: Usage::default(),
            finish_reason,
        })
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "github-comment-test".into()
    }
}

/// The configuration of the one binding of `octo/app`, with lines added to `[github]` and to
/// the binding.
fn config_of(harness: &Harness, github: &str, binding: &str) -> String {
    let base = harness.enabled_github(T).replacen(
        "version = 3\n",
        &format!("version = 3\n[github]\n{github}"),
        1,
    );
    format!("{base}{binding}")
}

/// `octo/app` moved from the binding `app` to a second one, on [`OTHER`].
fn moved_to_other(harness: &Harness) -> String {
    let base = harness.enabled_github(T).replace("octo/app", "octo/unused");
    format!(
        "{base}[github.bindings.other]\nenabled = true\nproject_root = \"/work/other\"\nintake_thread = \"{OTHER}\"\nrepos = [\"octo/app\"]\n"
    )
}

struct Core {
    harness: Harness,
    host: Arc<GithubHost>,
    runner: Arc<GatedRunner>,
    gh: GhClient,
    sink: Arc<GithubCommentSink>,
    clock: Arc<AtomicI64>,
    tool: Arc<GithubCommentTool>,
    sent: mpsc::UnboundedReceiver<Vec<Message>>,
}

fn manual(clock: &Arc<AtomicI64>) -> Clock {
    let clock = clock.clone();
    Arc::new(move || clock.load(Ordering::SeqCst))
}

impl Core {
    /// An installed host over the configuration `github` and `binding` give, with an unbound
    /// tool and a model that makes `call`.
    fn unbound(github: &str, binding: &str, call: Option<Value>) -> Self {
        let tool = Arc::new(GithubCommentTool::new());
        let (sender, sent) = mpsc::unbounded_channel();
        let model = Arc::new(Scripted {
            sent: sender,
            call: Mutex::new(call),
        });
        let harness = Harness::with(tool.clone(), model, Arc::new(AtomicUsize::new(0)));
        harness.intake_thread(T);
        harness.write_config(&config_of(&harness, github, binding));
        let host = harness.install();
        let runner = Arc::new(GatedRunner::default());
        let gh = GhClient::new(runner.clone());
        let clock = Arc::new(AtomicI64::new(NOW));
        let sink = Arc::new(GithubCommentSink::new(
            host.clone(),
            gh.clone(),
            manual(&clock),
        ));
        Self {
            harness,
            host,
            runner,
            gh,
            sink,
            clock,
            tool,
            sent,
        }
    }

    fn with(github: &str, binding: &str) -> Self {
        let core = Self::unbound(github, binding, None);
        assert!(core.tool.bind(&core.harness.runtime, core.sink.clone()));
        core
    }

    fn new() -> Self {
        Self::with("", "")
    }

    fn configure(&self, github: &str, binding: &str) {
        self.harness
            .write_config(&config_of(&self.harness, github, binding));
    }

    fn save(&self, github: &str, binding: &str) {
        self.harness
            .save(&config_of(&self.harness, github, binding));
    }

    /// A caller of the intake on `thread`, whose authority always holds.
    fn caller_of(&self, thread: &str, key: &str) -> GithubCaller {
        self.host.observe().unwrap();
        let row = self
            .harness
            .runtime
            .with_storage_reader(|db| db.github_binding_row(key))
            .unwrap()
            .unwrap()
            .unwrap();
        GithubCaller {
            run: "run-1".parse().unwrap(),
            thread: thread.into(),
            generation: GithubGeneration::from_u64(row.generation),
            incarnation: "incarnation".into(),
            live: CallerLive::new(|| true),
        }
    }

    fn caller(&self) -> GithubCaller {
        self.caller_of(T, "app")
    }

    async fn send(&self, request: GithubCommentRequest) -> GithubCommentAnswer {
        self.sink.comment(&self.caller(), request).await
    }

    /// `body` on issue `number`.
    async fn post(&self, number: u32, body: &str) -> GithubCommentAnswer {
        self.send(request(number, body)).await
    }

    /// [`Self::post`] of `hello` on issue 12, on its own task.
    fn spawn_post(&self) -> tokio::task::JoinHandle<GithubCommentAnswer> {
        let (sink, caller) = (self.sink.clone(), self.caller());
        tokio::spawn(async move { sink.comment(&caller, request(12, "hello")).await })
    }

    fn lookups(&self) -> usize {
        self.runner.lookups.lock().unwrap().len()
    }

    fn posts(&self) -> usize {
        self.runner.posts.lock().unwrap().len()
    }

    fn rows(&self) -> Vec<CommentAttempt> {
        self.host.storage.github_comment_attempts().unwrap()
    }

    fn states(&self) -> Vec<Option<CommentState>> {
        self.rows().iter().map(|row| row.state).collect()
    }

    /// A row as another host left it, with the columns given as SQL literals.
    fn insert(&self, repo: &str, number: &str, digest: &str, state: &str, started: &str) {
        self.harness
            .database()
            .execute(
                &format!(
                    "INSERT INTO github_comment_attempts (attempt_id, binding_key, generation, \
                     config_revision, repo, kind, number, body_sha256, state, core_epoch, \
                     started_at) VALUES ('gcom-damaged', 'app', 1, 1, {repo}, 'issue', {number}, \
                     {digest}, {state}, 'gcore-earlier', {started})"
                ),
                [],
            )
            .unwrap();
    }

    fn sql(&self, statements: &str) {
        self.harness.database().execute_batch(statements).unwrap();
    }

    fn events(&self) -> EventReceiver {
        self.harness.runtime.event_bus().subscribe()
    }

    /// The details of the diagnostics with `code` published since `events` was taken.
    async fn published(&self, events: &mut EventReceiver, code: &str) -> Vec<String> {
        self.harness
            .runtime
            .event_bus()
            .emit(Event::new(DiagnosticEvent {
                source: "test".into(),
                severity: DiagnosticSeverity::Warning,
                code: "marker".into(),
                detail: String::new(),
                run_id: None,
                thread_id: None,
                call_id: None,
            }));
        let mut details = Vec::new();
        loop {
            if let EventKind::Diagnostic(event) = events.recv().await.unwrap().kind {
                if event.code == "marker" {
                    return details;
                }
                if event.code == code {
                    assert_eq!(event.source, "github_intake");
                    details.push(event.detail);
                }
            }
        }
    }

    /// A live GitHub intake root on [`T`], once its first turn ended.
    async fn intake(&mut self) -> RunId {
        let run = run_of(&self.harness.send_text(T, "s1").unwrap());
        self.harness.waiting(run).await;
        run
    }

    /// The tool's call of `run` for `hello` on issue 12, on its own task.
    fn spawn_call(&self, run: RunId) -> tokio::task::JoinHandle<String> {
        let tool = self.tool.clone();
        tokio::spawn(async move {
            let context = ToolExecutionContext {
                run_id: run.to_string(),
                thread_id: Some(T.into()),
                ..ToolExecutionContext::default()
            };
            tool.execute_with_context(&context, arguments())
                .await
                .unwrap()
                .content
        })
    }

    /// Stops `run` and continues it with another message of the owner.
    async fn stop_and_resume(&mut self, run: RunId) {
        self.harness
            .host
            .service_mut()
            .submit_authorized(HostCommand::StopChat {
                thread_id: T.into(),
                expected_root: run.to_string(),
                expected: StopExpectation::RootOnly,
            });
        self.harness.runtime.wait(run).await.unwrap();
        let next = run_of(&self.harness.send_text(T, "s2").unwrap());
        assert_eq!(next, run);
        self.harness.waiting(next).await;
    }

    /// A new host and sink over the same storage, as the next core has.
    fn next_core(&mut self) {
        host::forget_host_for_test(&self.harness.config_dir(), &self.host);
        self.harness.restart();
        self.host = self.harness.install();
        self.sink = Arc::new(GithubCommentSink::new(
            self.host.clone(),
            self.gh.clone(),
            manual(&self.clock),
        ));
    }
}

fn gate(slot: &Mutex<Option<Gate>>) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
    let (arrived, arrival) = oneshot::channel();
    let (release, released) = oneshot::channel();
    *slot.lock().unwrap() = Some(Gate {
        arrived,
        release: released,
    });
    (arrival, release)
}

fn arguments() -> Value {
    json!({"repo": "octo/app", "kind": "issue", "number": 12, "body": "hello"})
}

fn request(number: u32, body: &str) -> GithubCommentRequest {
    GithubCommentRequest {
        owner: "octo".into(),
        name: "app".into(),
        kind: GithubItemKind::Issue,
        number,
        body: body.into(),
    }
}

fn posted(path: &str, number: u32) -> GithubCommentAnswer {
    GithubCommentAnswer::Posted {
        url: Some(comment_url(path, number)),
    }
}

fn digest(body: &str) -> String {
    format!("'{:x}'", Sha256::digest(body.as_bytes()))
}

use GithubCommentAnswer::{GhUnavailable, OutcomeUnknown, RateLimited, TextRejected, Unavailable};

// The lookup, the POST and the policy

#[tokio::test]
async fn lookup_and_mutation_argv_pinned() {
    assert_eq!(
        LOOKUP_ISSUE,
        "query($owner:String!,$name:String!,$number:Int!){viewer{login} repository(owner:$owner,name:$name){issue(number:$number){id number url author{__typename login}}}}"
    );
    assert_eq!(
        LOOKUP_PULL_REQUEST,
        "query($owner:String!,$name:String!,$number:Int!){viewer{login} repository(owner:$owner,name:$name){pullRequest(number:$number){id number url author{__typename login}}}}"
    );
    assert_eq!(
        LOOKUP_DISCUSSION,
        "query($owner:String!,$name:String!,$number:Int!){viewer{login} repository(owner:$owner,name:$name){discussion(number:$number){id number url author{__typename login}}}}"
    );
    assert_eq!(
        ADD_COMMENT,
        "mutation($id:ID!,$body:String!){addComment(input:{subjectId:$id,body:$body}){commentEdge{node{url}}}}"
    );
    assert_eq!(
        ADD_DISCUSSION_COMMENT,
        "mutation($id:ID!,$body:String!){addDiscussionComment(input:{discussionId:$id,body:$body}){comment{url}}}"
    );
    let core = Core::new();
    let body = "@file\nsecond line";

    assert_eq!(core.post(12, body).await, posted("issues", 12));

    let lookup = core.runner.lookups.lock().unwrap()[0].clone();
    assert_eq!(
        lookup.args,
        graphql_arguments(
            LOOKUP_ISSUE,
            &[("owner", "octo"), ("name", "app")],
            &[("number", 12)]
        )
    );
    let post = core.runner.posts.lock().unwrap()[0].clone();
    assert_eq!(
        post.args,
        graphql_arguments(ADD_COMMENT, &[("id", "I_issues_12"), ("body", body)], &[])
    );
    for spec in [lookup, post] {
        assert_eq!(spec.stdout_limit, COMMENT_STDOUT_LIMIT);
    }
    let row = &core.rows()[0];
    assert_eq!(row.state, Some(CommentState::Posted));
    assert_eq!(
        row.body_sha256,
        Some(digest(body).trim_matches('\'').into())
    );
}

#[tokio::test]
async fn unlisted_repo_disabled_or_unobservable_refused_without_gh() {
    let core = Core::new();
    let mut unlisted = request(12, "hello");
    unlisted.name = "other".into();
    assert_eq!(core.send(unlisted).await, Unavailable);

    let caller = core.caller();
    let disabled = config_of(&core.harness, "", "").replace("enabled = true", "enabled = false");
    core.harness.write_config(&disabled);
    let answer = core.sink.comment(&caller, request(12, "hello")).await;
    assert_eq!(answer, Unavailable);

    std::fs::remove_file(core.harness.main_file()).unwrap();
    std::fs::create_dir(core.harness.main_file()).unwrap();
    let answer = core.sink.comment(&caller, request(12, "hello")).await;
    assert_eq!(answer, Unavailable);

    assert_eq!((core.lookups(), core.posts(), core.rows().len()), (0, 0, 0));
}

#[tokio::test]
async fn secret_shaped_body_text_rejected_without_gh() {
    let core = Core::new();
    // Built here, so that no source line holds anything shaped like a key.
    let body = format!("use sk-{}", "A".repeat(20));

    assert_eq!(core.post(12, &body).await, TextRejected);

    assert_eq!((core.lookups(), core.posts(), core.rows().len()), (0, 0, 0));
}

#[tokio::test]
async fn blocked_or_unknown_author_unavailable_ignored_and_bot_post() {
    let core = Core::with("", "ignore = [\"erin\"]\nblocked = [\"mallory\"]\n");
    for author in [
        json!({"__typename": "User", "login": "Mallory"}),
        Value::Null,
    ] {
        let answer = found("issue", "issues", 12, author).to_string();
        core.runner
            .answers
            .lock()
            .unwrap()
            .push_back(Ok(exited(0, &answer, "")));
        assert_eq!(core.post(12, "hello").await, Unavailable);
    }
    assert_eq!((core.posts(), core.rows().len()), (0, 0));

    for (author, body) in [
        (json!({"__typename": "User", "login": "erin"}), "one"),
        (json!({"__typename": "Bot", "login": "renovate"}), "two"),
    ] {
        let answer = found("issue", "issues", 12, author).to_string();
        core.runner
            .answers
            .lock()
            .unwrap()
            .push_back(Ok(exited(0, &answer, "")));
        assert_eq!(core.post(12, body).await, posted("issues", 12));
    }
}

#[tokio::test]
async fn lookup_url_mismatch_or_graphql_errors_refused_without_row() {
    let core = Core::new();
    let edited = |pointer: &str, value: Value| {
        let mut answer = issue_by("carol");
        *answer.pointer_mut(pointer).unwrap() = value;
        Ok(exited(0, &answer.to_string(), ""))
    };
    let mut with_errors = issue_by("carol");
    with_errors["errors"] = json!([{"message": "partial"}]);
    let refused = [
        edited(
            "/data/repository/issue/url",
            "https://github.com/octo/moved/issues/12".into(),
        ),
        edited("/data/repository/issue/number", 13.into()),
        edited("/data/repository/issue/id", "I bad".into()),
        edited("/data/repository/issue", Value::Null),
        edited("/data/viewer/login", Value::Null),
        Ok(exited(0, &with_errors.to_string(), "")),
        Ok(exited(1, &with_errors.to_string(), "gh: partial")),
    ];
    for answer in refused {
        core.runner.answers.lock().unwrap().push_back(answer);
        assert_eq!(core.post(12, "hello").await, Unavailable);
    }
    core.runner
        .answers
        .lock()
        .unwrap()
        .push_back(Err(ProcessError::NotFound));
    assert_eq!(core.post(12, "hello").await, GhUnavailable);

    assert_eq!((core.posts(), core.rows().len()), (0, 0));
}

#[tokio::test]
async fn issue_pr_and_discussion_posted_with_url() {
    let core = Core::new();
    for (kind, path, mutation) in [
        (GithubItemKind::Issue, "issues", ADD_COMMENT),
        (GithubItemKind::PullRequest, "pull", ADD_COMMENT),
        (
            GithubItemKind::Discussion,
            "discussions",
            ADD_DISCUSSION_COMMENT,
        ),
    ] {
        let mut asked = request(12, "hello");
        asked.kind = kind;

        assert_eq!(core.send(asked).await, posted(path, 12));

        let sent = core.runner.posts.lock().unwrap().last().unwrap().clone();
        assert_eq!(argument(&sent, "query"), mutation);
    }
    assert_eq!(core.states(), [Some(CommentState::Posted); 3]);
}

// The slot, the permits and the windows

#[tokio::test]
async fn second_comment_while_first_in_flight_rate_limited_at_once() {
    let core = Core::new();
    core.runner.hold_post.store(true, Ordering::SeqCst);
    let first = core.spawn_post();
    core.runner.arrived.notified().await;

    assert_eq!(core.post(13, "other").await, RateLimited);

    assert_eq!((core.posts(), core.rows().len()), (1, 1));
    core.runner.release.notify_one();
    assert_eq!(first.await.unwrap(), posted("issues", 12));
}

#[tokio::test(start_paused = true)]
async fn permit_wait_timeout_rate_limited_without_row() {
    let core = Core::new();
    let held = [
        core.gh.tool_permit().await.unwrap(),
        core.gh.tool_permit().await.unwrap(),
        core.gh.tool_permit().await.unwrap(),
    ];

    assert_eq!(core.post(12, "hello").await, RateLimited);

    assert_eq!((core.lookups(), core.rows().len()), (0, 0));
    drop(held);

    // The second permit, for the POST: others take every permit the lookup leaves.
    core.runner.hold_lookup.store(true, Ordering::SeqCst);
    let call = core.spawn_post();
    core.runner.arrived.notified().await;
    let _others = [
        core.gh.tool_permit().await.unwrap(),
        core.gh.tool_permit().await.unwrap(),
    ];
    let gh = core.gh.clone();
    let (queued, waiting) = oneshot::channel();
    let third = tokio::spawn(async move {
        let permit = gh.tool_permit();
        tokio::pin!(permit);
        // Polled once, so that it is ahead of the POST in the semaphore's queue.
        let pending = std::future::poll_fn(|context| {
            std::task::Poll::Ready(permit.as_mut().poll(context).is_pending())
        });
        assert!(pending.await);
        queued.send(()).unwrap();
        permit.await.unwrap()
    });
    waiting.await.unwrap();
    core.runner.release.notify_one();
    let _third = third.await.unwrap();

    assert_eq!(call.await.unwrap(), RateLimited);
    assert_eq!((core.posts(), core.rows().len()), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn lookup_window_full_rate_limited_without_gh() {
    let core = Core::new();
    for _ in 0..120 {
        core.runner
            .answers
            .lock()
            .unwrap()
            .push_back(Ok(exited(0, "{}", "")));
        assert_eq!(core.post(12, "hello").await, Unavailable);
    }

    assert_eq!(core.post(12, "hello").await, RateLimited);
    assert_eq!(core.lookups(), 120);

    tokio::time::advance(Duration::from_secs(3_600)).await;
    assert_eq!(core.post(12, "hello").await, posted("issues", 12));
}

#[tokio::test]
async fn absent_comments_per_hour_means_five() {
    let core = Core::new();
    for number in 1..=5 {
        assert_eq!(core.post(number, "hello").await, posted("issues", number));
    }

    assert_eq!(core.post(6, "hello").await, RateLimited);
    assert_eq!(core.posts(), 5);
    core.clock.store(NOW + HOUR_MS, Ordering::SeqCst);
    assert_eq!(core.post(6, "hello").await, posted("issues", 6));
}

// Revocation and stale observations

#[tokio::test(flavor = "multi_thread")]
async fn binding_off_saved_after_obs1_refuses_without_row() {
    let core = Core::new();
    let (arrived, release) = gate(&core.sink.hooks.after_obs1);
    let call = core.spawn_post();
    arrived.await.unwrap();
    let off = config_of(&core.harness, "", "").replace("enabled = true", "enabled = false");
    core.harness.save(&off);
    release.send(()).unwrap();

    assert_eq!(call.await.unwrap(), Unavailable);
    assert_eq!((core.posts(), core.rows().len()), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn manual_edit_before_permit_observed_and_refuses() {
    let core = Core::new();
    let (arrived, release) = gate(&core.sink.hooks.before_permit);
    let call = core.spawn_post();
    arrived.await.unwrap();
    let edited = config_of(&core.harness, "", "").replace("octo/app", "octo/other");
    core.harness.write_config(&edited);
    release.send(()).unwrap();

    assert_eq!(call.await.unwrap(), Unavailable);
    assert_eq!((core.posts(), core.rows().len()), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn cap_lowered_to_zero_before_permit_refuses() {
    let core = Core::new();
    let (arrived, release) = gate(&core.sink.hooks.before_permit);
    let call = core.spawn_post();
    arrived.await.unwrap();
    core.configure("comments_per_hour = 0\n", "");
    release.send(()).unwrap();

    assert_eq!(call.await.unwrap(), RateLimited);
    assert_eq!((core.posts(), core.rows().len()), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn author_blocked_between_lookup_and_permit_refuses_without_row() {
    let core = Core::new();
    let (arrived, release) = gate(&core.sink.hooks.before_permit);
    let call = core.spawn_post();
    arrived.await.unwrap();
    core.configure("", "blocked = [\"carol\"]\n");
    release.send(()).unwrap();

    assert_eq!(call.await.unwrap(), Unavailable);
    assert_eq!((core.posts(), core.rows().len()), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn revocation_after_permit_settles_not_sent_and_counts() {
    let mut core = Core::with("comments_per_hour = 1\n", "");
    let run = core.intake().await;
    let (arrived, release) = gate(&core.sink.hooks.after_permit);
    let call = core.spawn_call(run);
    arrived.await.unwrap();
    let off = config_of(&core.harness, "comments_per_hour = 1\n", "")
        .replace("enabled = true", "enabled = false");
    core.harness.save(&off);
    release.send(()).unwrap();

    assert_eq!(call.await.unwrap(), r#"{"status":"unavailable"}"#);
    assert_eq!(core.posts(), 0);
    assert_eq!(core.states(), [Some(CommentState::NotSent)]);

    core.save("comments_per_hour = 1\n", "");
    assert_eq!(core.post(13, "other").await, RateLimited);
}

#[tokio::test(flavor = "multi_thread")]
async fn cap_lowered_after_permit_one_post_goes_out() {
    let core = Core::new();
    let (arrived, release) = gate(&core.sink.hooks.after_permit);
    let call = core.spawn_post();
    arrived.await.unwrap();
    core.save("comments_per_hour = 0\n", "");
    release.send(()).unwrap();

    assert_eq!(call.await.unwrap(), posted("issues", 12));
    assert_eq!(core.post(13, "other").await, RateLimited);
    assert_eq!(core.posts(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn save_success_waits_for_held_permit() {
    let core = Core::new();
    let (inside, entered) = oneshot::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    *core.sink.hooks.in_permit.lock().unwrap() = Some(Box::new(move || {
        inside.send(()).unwrap();
        released.recv().unwrap();
    }));
    let call = core.spawn_post();
    entered.await.unwrap();
    assert!(matches!(
        core.host.observe_lock.try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    ));

    let (reached, observing) = oneshot::channel();
    *core.host.hooks.before_lock.lock().unwrap() = Some(Box::new(move || {
        reached.send(()).unwrap();
    }));
    let dir = core.harness.config_dir();
    let off = config_of(&core.harness, "", "").replace("enabled = true", "enabled = false");
    let save = std::thread::spawn(move || {
        crate::areas::settings::save_as_owner_for_test(&dir, &off);
    });
    observing.await.unwrap();
    // The save's observation waits for the permit's.
    assert!(!save.is_finished());
    release.send(()).unwrap();
    save.join().unwrap();

    // The one post permitted before the save's commit may still go out.
    assert_eq!(call.await.unwrap(), posted("issues", 12));
}

// The viewer

#[tokio::test(flavor = "multi_thread")]
async fn viewer_change_after_lookup_refuses_without_row_or_mutation() {
    let core = Core::with("", "blocked = [\"@me\"]\n");
    let answer = issue_by("bob").to_string();
    core.runner
        .answers
        .lock()
        .unwrap()
        .push_back(Ok(exited(0, &answer, "")));
    let (arrived, release) = gate(&core.sink.hooks.before_permit);
    let call = core.spawn_post();
    arrived.await.unwrap();
    core.host.set_viewer("bob");
    release.send(()).unwrap();

    assert_eq!(call.await.unwrap(), Unavailable);
    assert_eq!((core.posts(), core.rows().len()), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn known_viewer_blocks_author_even_without_epoch_move() {
    for (known, expected) in [(Some("bob"), Unavailable), (None, posted("issues", 12))] {
        let core = Core::with("", "blocked = [\"@me\"]\n");
        if let Some(login) = known {
            core.host.set_viewer(login);
        }
        let epoch = core.host.viewer_fence().expected();
        let answer = issue_by("bob").to_string();
        core.runner
            .answers
            .lock()
            .unwrap()
            .push_back(Ok(exited(0, &answer, "")));
        let (arrived, release) = gate(&core.sink.hooks.before_permit);
        let call = core.spawn_post();
        arrived.await.unwrap();
        if let Some(login) = known {
            core.host.set_viewer(login);
        }
        release.send(()).unwrap();

        assert_eq!(call.await.unwrap(), expected, "{known:?}");
        assert_eq!(core.host.viewer_fence().expected(), epoch);
        let sent = usize::from(known.is_none());
        assert_eq!((core.posts(), core.rows().len()), (sent, sent));
    }
}

// A stop and a resume

#[tokio::test(flavor = "multi_thread")]
async fn stop_resume_before_permit_no_row() {
    let mut core = Core::new();
    let run = core.intake().await;
    let (arrived, release) = gate(&core.sink.hooks.after_obs1);
    let call = core.spawn_call(run);
    arrived.await.unwrap();
    core.stop_and_resume(run).await;
    release.send(()).unwrap();

    assert_eq!(call.await.unwrap(), r#"{"status":"unavailable"}"#);
    assert_eq!((core.posts(), core.rows().len()), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_resume_after_permit_not_sent() {
    let mut core = Core::new();
    let run = core.intake().await;
    let (arrived, release) = gate(&core.sink.hooks.after_permit);
    let call = core.spawn_call(run);
    arrived.await.unwrap();
    core.stop_and_resume(run).await;
    release.send(()).unwrap();

    assert_eq!(call.await.unwrap(), r#"{"status":"unavailable"}"#);
    assert_eq!(core.posts(), 0);
    assert_eq!(core.states(), [Some(CommentState::NotSent)]);
}

// Results, the slot and the next core

#[tokio::test]
async fn mutation_results_without_proof_are_unknown_and_block_other_binding() {
    let url = format!("{}#issuecomment-1", item_url("issues", 12));
    let proof = created(ADD_COMMENT, &url);
    let refused = json!({"data": {"addComment": null}, "errors": [{"message": "no"}]}).to_string();
    let mut null_errors: Value = serde_json::from_str(&proof).unwrap();
    null_errors["errors"] = Value::Null;
    let output = |code, stdout: &str, stderr: &str| ReapedRun::Exited(exited(code, stdout, stderr));
    let mut cut = exited(0, &proof, "");
    cut.stdout_truncated = true;
    let mut signalled = exited(0, &proof, "");
    signalled.exit_code = None;
    let cases = [
        (
            "exit 1 with stderr",
            output(1, "", "your token has not been granted the required scopes"),
        ),
        ("proof beside stderr", output(0, &proof, "a warning")),
        ("exit 1 with errors", output(1, &refused, "")),
        ("errors", output(0, &refused, "")),
        ("null errors", output(0, &null_errors.to_string(), "")),
        ("no url", output(0, &created(ADD_COMMENT, ""), "")),
        (
            "another item",
            output(
                0,
                &created(
                    ADD_COMMENT,
                    &format!("{}#issuecomment-1", item_url("issues", 13)),
                ),
                "",
            ),
        ),
        (
            "a longer number",
            output(
                0,
                &created(
                    ADD_COMMENT,
                    &format!("{}#issuecomment-1", item_url("issues", 123)),
                ),
                "",
            ),
        ),
        (
            "no comment id",
            output(
                0,
                &created(
                    ADD_COMMENT,
                    &format!("{}#issuecomment-", item_url("issues", 12)),
                ),
                "",
            ),
        ),
        ("cut off", ReapedRun::Exited(cut)),
        ("signalled", ReapedRun::Exited(signalled)),
        (
            "spawn",
            ReapedRun::LaunchFailed(ProcessError::Spawn("no".into())),
        ),
        ("not found", ReapedRun::LaunchFailed(ProcessError::NotFound)),
        ("killed", ReapedRun::Killed),
    ];
    for (name, outcome) in cases {
        let core = Core::new();
        core.runner.outcomes.lock().unwrap().push_back(outcome);

        assert_eq!(core.post(12, "hello").await, OutcomeUnknown, "{name}");
        assert_eq!(core.states(), [Some(CommentState::Unknown)], "{name}");

        core.harness.write_config(&moved_to_other(&core.harness));
        let other = core.caller_of(OTHER, "other");
        let again = core.sink.comment(&other, request(12, "hello")).await;
        assert_eq!(again, Unavailable, "{name}");
        assert_eq!((core.posts(), core.rows().len()), (1, 1), "{name}");
    }
}

#[tokio::test(start_paused = true)]
async fn slot_stays_closed_until_run_reaped_returns() {
    let core = Core::new();
    core.runner.hold_post.store(true, Ordering::SeqCst);
    core.runner
        .outcomes
        .lock()
        .unwrap()
        .push_back(ReapedRun::Killed);
    let first = core.spawn_post();
    core.runner.arrived.notified().await;
    tokio::time::advance(Duration::from_secs(31)).await;
    core.runner.hold_post.store(false, Ordering::SeqCst);
    // The queued outcome is the held call's, not a later one's.
    let held = core.runner.outcomes.lock().unwrap().pop_front().unwrap();

    assert_eq!(core.post(13, "other").await, RateLimited);

    assert_eq!(core.posts(), 1);
    assert_eq!(core.states(), [Some(CommentState::Sending)]);
    assert_eq!(core.gh.free_permits(), 2);
    assert!(!first.is_finished());
    core.runner.outcomes.lock().unwrap().push_back(held);
    core.runner.release.notify_one();
    assert_eq!(first.await.unwrap(), OutcomeUnknown);
    assert_eq!(core.states(), [Some(CommentState::Unknown)]);
    assert_eq!(core.gh.free_permits(), 3);
    assert_eq!(core.post(13, "other").await, posted("issues", 13));
    assert_eq!(core.post(12, "hello").await, Unavailable);
}

#[tokio::test]
async fn unconfirmed_cleanup_keeps_slot_until_next_core() {
    let mut core = Core::new();
    let mut events = core.events();
    core.runner
        .outcomes
        .lock()
        .unwrap()
        .push_back(ReapedRun::Unconfirmed);

    assert_eq!(core.post(12, "hello").await, OutcomeUnknown);

    assert_eq!(core.states(), [Some(CommentState::Sending)]);
    let reported = core
        .published(&mut events, "github_comment_cleanup_unconfirmed")
        .await;
    assert_eq!(reported.len(), 1);
    assert_eq!(core.post(13, "other").await, RateLimited);
    core.clock.store(NOW + 2 * HOUR_MS, Ordering::SeqCst);
    assert_eq!(core.post(13, "other").await, RateLimited);

    core.next_core();

    assert_eq!(core.post(13, "other").await, posted("issues", 13));
    assert_eq!(
        core.states(),
        [Some(CommentState::Unknown), Some(CommentState::Posted)]
    );
}

#[tokio::test]
async fn permit_ack_lost_never_runs_and_abandons() {
    let core = Core::new();
    let mut events = core.events();
    core.sink
        .hooks
        .lose_permit_ack
        .store(true, Ordering::SeqCst);

    assert_eq!(core.post(12, "hello").await, Unavailable);

    assert_eq!(core.posts(), 0);
    assert_eq!(core.states(), [Some(CommentState::NotSent)]);
    let reported = core
        .published(&mut events, "github_comment_ledger_failed")
        .await;
    assert_eq!(reported, ["permit"]);
}

#[tokio::test]
async fn settle_failure_keeps_slot_closed_then_next_core_unknown() {
    let mut core = Core::new();
    let mut events = core.events();
    core.sql(
        "CREATE TRIGGER refuse_posted BEFORE UPDATE ON github_comment_attempts \
         WHEN NEW.state = 'posted' BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    );

    assert_eq!(core.post(12, "hello").await, posted("issues", 12));

    assert_eq!(core.states(), [Some(CommentState::Sending)]);
    let reported = core
        .published(&mut events, "github_comment_settle_failed")
        .await;
    assert_eq!(reported.len(), 1);
    assert_eq!(core.post(13, "other").await, RateLimited);

    core.next_core();

    assert_eq!(core.post(12, "hello").await, Unavailable);
    assert_eq!(core.states(), [Some(CommentState::Unknown)]);
}

#[tokio::test]
async fn orphan_from_earlier_core_unknown_at_install() {
    let mut core = Core::new();
    core.runner
        .outcomes
        .lock()
        .unwrap()
        .push_back(ReapedRun::Unconfirmed);
    assert_eq!(core.post(12, "hello").await, OutcomeUnknown);
    core.next_core();
    assert_eq!(core.states(), [Some(CommentState::Sending)]);

    assert!(host::install_comment(
        &core.host,
        &core.harness.runtime,
        &GithubCommentTool::new(),
        core.gh.clone()
    ));

    assert_eq!(core.states(), [Some(CommentState::Unknown)]);
}

// Damaged rows

#[tokio::test]
async fn cap_one_damaged_time_host_path() {
    let core = Core::with("comments_per_hour = 1\n", "");
    let mut events = core.events();
    core.insert("'octo/app'", "99", &digest("earlier"), "'posted'", "'soon'");

    assert_eq!(core.post(12, "hello").await, RateLimited);

    let repaired = core
        .published(&mut events, "github_comment_row_repaired")
        .await;
    assert_eq!(repaired.len(), 1);
    assert_eq!(core.posts(), 0);
    core.clock.store(NOW + HOUR_MS, Ordering::SeqCst);
    assert_eq!(core.post(12, "hello").await, posted("issues", 12));
}

#[tokio::test]
async fn damaged_state_refusal_reports_reason() {
    let core = Core::new();
    let mut events = core.events();
    core.insert("'octo/app'", "12", &digest("hello"), "'bogus'", "0");

    assert_eq!(core.post(12, "hello").await, Unavailable);

    let repaired = core
        .published(&mut events, "github_comment_row_repaired")
        .await;
    assert_eq!(repaired.len(), 1);
    assert_eq!(core.states(), [Some(CommentState::Unknown)]);
    assert_eq!(core.posts(), 0);
}

/// `github_read` of issue 12 answers, whatever the comment ledger holds.
async fn assert_read_works(core: &Core) {
    let item = json!({
        "number": 12, "url": item_url("issues", 12), "title": "t", "body": "b",
        "state": "OPEN", "createdAt": "2026-12-31T00:00:00Z", "author": null,
        "comments": {"pageInfo": {"hasNextPage": false, "endCursor": "last"}, "nodes": []},
    });
    let answer = json!({"data": {"viewer": {"login": "alice"}, "repository": {"issue": item}}});
    core.runner
        .answers
        .lock()
        .unwrap()
        .push_back(Ok(exited(0, &answer.to_string(), "")));
    let sink = GithubReadSink::new(core.host.clone(), core.gh.clone());
    let request = GithubReadRequest {
        owner: "octo".into(),
        name: "app".into(),
        kind: GithubItemKind::Issue,
        number: 12,
        comments_page: None,
    };

    let read = sink.read(&core.caller(), request).await;

    assert!(matches!(read, GithubToolAnswer::Json(_)), "{read:?}");
}

#[tokio::test]
async fn ledger_repair_failure_reports_and_blocks_posting_only() {
    let core = Core::new();
    core.insert("'octo/app'", "99", &digest("earlier"), "'posted'", "'soon'");
    core.sql(
        "CREATE TRIGGER refuse_repair BEFORE UPDATE OF started_at ON github_comment_attempts \
         BEGIN SELECT RAISE(ABORT, 'injected-database-text'); END;",
    );
    let before = core.rows();
    let mut events = core.events();

    assert_eq!(core.post(12, "hello").await, Unavailable);

    assert_eq!(core.posts(), 0);
    assert_eq!(core.rows(), before);
    let reported = core
        .published(&mut events, "github_comment_ledger_failed")
        .await;
    assert_eq!(reported, ["permit"]);
    assert_read_works(&core).await;

    core.sql("DROP TRIGGER refuse_repair;");
    assert_eq!(core.post(12, "hello").await, posted("issues", 12));
}

#[tokio::test]
async fn damaged_ledger_blocks_comments_only() {
    let core = Core::new();
    core.insert("NULL", "12", "NULL", "'posted'", "0");
    let mut events = core.events();

    assert_eq!(core.post(12, "hello").await, Unavailable);

    let reported = core
        .published(&mut events, "github_comment_ledger_damaged")
        .await;
    assert_eq!(reported, ["all"]);
    assert_eq!(core.posts(), 0);
    assert_read_works(&core).await;
}

#[tokio::test]
async fn r6_damaged_unknown_then_repo_moved_to_other_binding_cannot_repost() {
    let core = Core::new();
    core.insert("'octo/app'", "12", &digest("hello"), "x'00'", "0");
    assert_eq!(core.post(12, "hello").await, Unavailable);

    core.harness.write_config(&moved_to_other(&core.harness));
    let other = core.caller_of(OTHER, "other");

    let again = core.sink.comment(&other, request(12, "hello")).await;
    assert_eq!(again, Unavailable);
    assert_eq!(core.posts(), 0);
    let changed = core.sink.comment(&other, request(12, "changed")).await;
    assert_eq!(changed, posted("issues", 12));
}

// Locks and the round trip

#[tokio::test(flavor = "multi_thread")]
async fn no_lock_across_gh() {
    let mut core = Core::new();
    let run = core.intake().await;
    core.runner.hold_lookup.store(true, Ordering::SeqCst);
    core.runner.hold_post.store(true, Ordering::SeqCst);
    let call = core.spawn_call(run);

    // Once while the lookup is held and once while the POST is.
    for free in [2, 2] {
        core.runner.arrived.notified().await;
        assert_eq!(core.gh.free_permits(), free);
        let host = core.host.clone();
        let runtime = core.harness.runtime.clone();
        std::thread::spawn(move || {
            assert!(host.observe().is_ok());
            let _ = host.viewer_with_fence();
            assert!(runtime.github_intake_caller(run, T).is_some());
        })
        .join()
        .unwrap();
        core.runner.release.notify_one();
    }

    assert!(call.await.unwrap().contains("posted"));
}

#[tokio::test(flavor = "multi_thread")]
async fn comment_round_trip_end_to_end() {
    let mut core = Core::unbound("", "", Some(arguments()));
    assert!(host::install_comment(
        &core.host,
        &core.harness.runtime,
        &core.tool,
        core.gh.clone()
    ));

    core.intake().await;

    let first = core.sent.recv().await.unwrap();
    let second = core.sent.recv().await.unwrap();
    assert_eq!(second.len(), first.len() + 2);
    assert_eq!(second[..first.len()], first[..]);
    let line = json!({
        "status": "posted",
        "url": format!("{}#issuecomment-1", item_url("issues", 12)),
    })
    .to_string();
    assert_eq!(
        second[first.len() + 1].content,
        [ContentBlock::ToolResult {
            tool_call_id: "call-comment".into(),
            content: vec![ToolResultContent::Text { text: line }],
            is_error: false,
        }]
    );
    assert_eq!(core.posts(), 1);
    assert_eq!(core.states(), [Some(CommentState::Posted)]);

    // Nothing was said about Discord.
    let mut events = core.harness.events;
    core.harness
        .runtime
        .event_bus()
        .emit(Event::new(DiagnosticEvent {
            source: "test".into(),
            severity: DiagnosticSeverity::Warning,
            code: "marker".into(),
            detail: String::new(),
            run_id: None,
            thread_id: None,
            call_id: None,
        }));
    loop {
        if let EventKind::Diagnostic(event) = events.recv().await.unwrap().kind {
            if event.code == "marker" {
                break;
            }
            assert!(!event.source.contains("discord"), "{event:?}");
        }
    }
}
