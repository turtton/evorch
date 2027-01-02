//! The read sink over the installed host: a real runtime, storage and settings file, a
//! scripted process runner and synthetic answers. No test runs `gh`.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use config::GithubGeneration;
use event_bus::EventKind;
use providers::{
    ChatResponse, ContentBlock, FinishReason, Message, ToolResultContent, ToolSpec, Usage,
};
use runtime::discord_tools::CallerLive;
use runtime::github_intake::GITHUB_READ;
use runtime::github_tools::{
    COMMENT_WINDOW, GithubCaller, GithubItemKind, GithubReadRequest, GithubReadTool,
    GithubToolAnswer, GithubToolSink, READ_MAX_BYTES,
};
use runtime::pull_requests::{
    FakeProcessRunner, ProcessError, ProcessOutput, ProcessRunner, ProcessSpec,
};
use runtime::{AgentInvocationContext, AgentModel, Role, RunId, RuntimeError};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;
use tools::{Tool, ToolExecutionContext};

use super::{
    COMMENT_MAX_BYTES, DISCUSSION_QUERY, GithubReadSink, ISSUE_QUERY, PULL_REQUEST_QUERY, encoded,
};
use crate::github::gh::{GhClient, TOOL_PERMIT_WAIT, graphql_arguments};
use crate::github::host::{self, GithubHost};
use crate::github::ingress_tests::{Harness, T, discord, run_of};

const OTHER: &str = "thread-other";
const UNAVAILABLE: &str = r#"{"status":"unavailable"}"#;

/// A scripted runner whose call can be held until the test lets it answer.
#[derive(Default)]
struct GatedRunner {
    script: FakeProcessRunner,
    hold: AtomicBool,
    arrived: Notify,
    release: Notify,
}

#[async_trait::async_trait]
impl ProcessRunner for GatedRunner {
    async fn run(&self, spec: ProcessSpec) -> Result<ProcessOutput, ProcessError> {
        let output = self.script.run(spec).await;
        if self.hold.load(Ordering::SeqCst) {
            self.arrived.notify_one();
            self.release.notified().await;
        }
        output
    }
}

/// Hands every request to the test. The first one is answered with the scripted
/// `github_read` call, if there is one; every other one ends the turn.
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
                    id: "call-read".into(),
                    name: GITHUB_READ.into(),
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
        "github-read-test".into()
    }
}

/// A core with an installed host and the real `github_read` in its registry.
struct Core {
    harness: Harness,
    host: Arc<GithubHost>,
    runner: Arc<GatedRunner>,
    gh: GhClient,
    tool: Arc<GithubReadTool>,
    sent: mpsc::UnboundedReceiver<Vec<Message>>,
}

impl Core {
    /// An unbound core over the configuration `config` gives, whose model makes `call`.
    fn unbound(config: impl FnOnce(&Harness) -> String, call: Option<Value>) -> Self {
        let tool = Arc::new(GithubReadTool::new());
        let (sender, sent) = mpsc::unbounded_channel();
        let model = Arc::new(Scripted {
            sent: sender,
            call: Mutex::new(call),
        });
        let harness = Harness::with(tool.clone(), model, Arc::new(AtomicUsize::new(0)));
        harness.intake_thread(T);
        harness.write_config(&config(&harness));
        let host = harness.install();
        let runner = Arc::new(GatedRunner::default());
        let gh = GhClient::new(runner.clone());
        Self {
            harness,
            host,
            runner,
            gh,
            tool,
            sent,
        }
    }

    /// A bound core, and the sink the tool was bound to.
    fn over(config: impl FnOnce(&Harness) -> String) -> (Self, Arc<GithubReadSink>) {
        let core = Self::unbound(config, None);
        let sink = Arc::new(GithubReadSink::new(core.host.clone(), core.gh.clone()));
        assert!(core.tool.bind(&core.harness.runtime, sink.clone()));
        (core, sink)
    }

    /// [`Self::over`] the one binding of `octo/app`, with `policy` lines added to it.
    fn new(policy: &str) -> (Self, Arc<GithubReadSink>) {
        Self::over(|harness| format!("{}{policy}", harness.enabled_github(T)))
    }

    fn write_policy(&self, policy: &str) {
        self.harness
            .write_config(&format!("{}{policy}", self.harness.enabled_github(T)));
    }

    /// A caller of the intake on `thread`, whose authority always holds.
    fn caller_of(&self, thread: &str, key: &str) -> GithubCaller {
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

    fn script(&self, stdout: &str) {
        self.runner.script.push_exit(0, stdout, "");
    }

    fn calls(&self) -> usize {
        self.runner.script.specs().len()
    }

    /// Reads issue 12 of `octo/app` from a `gh` that answers `stdout`.
    async fn read(
        &self,
        sink: &GithubReadSink,
        stdout: &str,
        page: Option<&str>,
    ) -> GithubToolAnswer {
        self.script(stdout);
        sink.read(&self.caller(), request(page)).await
    }

    /// A live GitHub intake root on [`T`], once its first turn ended.
    async fn intake(&mut self) -> RunId {
        let run = run_of(&self.harness.send_text(T, "s1").unwrap());
        self.harness.waiting(run).await;
        run
    }

    /// What the tool answers `run` for issue 12 of `octo/app`.
    async fn call(&self, run: RunId) -> String {
        let context = ToolExecutionContext {
            run_id: run.to_string(),
            thread_id: Some(T.into()),
            ..ToolExecutionContext::default()
        };
        self.tool
            .execute_with_context(&context, arguments())
            .await
            .unwrap()
            .content
    }
}

fn arguments() -> Value {
    json!({"repo": "octo/app", "kind": "issue", "number": 12})
}

fn request(page: Option<&str>) -> GithubReadRequest {
    GithubReadRequest {
        owner: "octo".into(),
        name: "app".into(),
        kind: GithubItemKind::Issue,
        number: 12,
        comments_page: page.map(str::to_owned),
    }
}

fn user(login: &str) -> Value {
    json!({"__typename": "User", "login": login})
}

fn bot(login: &str) -> Value {
    json!({"__typename": "Bot", "login": login})
}

fn comment(author: Value, body: &str) -> Value {
    json!({"author": author, "body": body, "createdAt": "2027-01-01T00:00:00Z"})
}

/// Issue 12 of `octo/app` by `carol`, with one window of comments.
fn issue(comments: Vec<Value>, next: Option<&str>) -> Value {
    json!({
        "number": 12,
        "url": "https://github.com/octo/app/issues/12",
        "title": "A title",
        "body": "A body",
        "state": "OPEN",
        "createdAt": "2026-12-31T00:00:00Z",
        "author": user("carol"),
        "comments": {
            "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next.unwrap_or("last")},
            "nodes": comments,
        },
    })
}

fn answer(field: &str, item: Value, viewer: &str) -> String {
    let mut repository = serde_json::Map::new();
    repository.insert(field.into(), item);
    json!({"data": {"viewer": {"login": viewer}, "repository": repository}}).to_string()
}

fn issue_answer(item: Value) -> String {
    answer("issue", item, "alice")
}

fn window(comments: Vec<Value>, next: Option<&str>) -> String {
    issue_answer(issue(comments, next))
}

fn line_of(answer: GithubToolAnswer) -> String {
    match answer {
        GithubToolAnswer::Json(line) => line,
        other => panic!("a line was expected: {other:?}"),
    }
}

fn json_of(answer: GithubToolAnswer) -> Value {
    serde_json::from_str(&line_of(answer)).unwrap()
}

fn bodies(line: &Value) -> Vec<String> {
    line["comments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|comment| comment["body"].as_str().unwrap().to_owned())
        .collect()
}

// Queries, answers and policy

#[test]
fn read_queries_pinned() {
    assert_eq!(
        ISSUE_QUERY,
        "query($owner:String!,$name:String!,$number:Int!,$after:String){viewer{login} repository(owner:$owner,name:$name){issue(number:$number){number url title body state createdAt author{__typename login} comments(first:4,after:$after){pageInfo{hasNextPage endCursor} nodes{author{__typename login} body createdAt}}}}}"
    );
    assert_eq!(
        PULL_REQUEST_QUERY,
        "query($owner:String!,$name:String!,$number:Int!,$after:String){viewer{login} repository(owner:$owner,name:$name){pullRequest(number:$number){number url title body state createdAt author{__typename login} comments(first:4,after:$after){pageInfo{hasNextPage endCursor} nodes{author{__typename login} body createdAt}}}}}"
    );
    assert_eq!(
        DISCUSSION_QUERY,
        "query($owner:String!,$name:String!,$number:Int!,$after:String){viewer{login} repository(owner:$owner,name:$name){discussion(number:$number){number url title body closed createdAt author{__typename login} comments(first:4,after:$after){pageInfo{hasNextPage endCursor} nodes{author{__typename login} body createdAt}}}}}"
    );
    assert!(ISSUE_QUERY.contains(&format!("comments(first:{COMMENT_WINDOW},")));
}

#[tokio::test]
async fn shapes_issue_pull_request_and_discussion() {
    let (core, sink) = Core::new("");
    let mut item = issue(vec![comment(user("dave"), "<b>hi</b>")], Some("c1"));
    item["body"] = "a <tag> body".into();

    let line = line_of(core.read(&sink, &issue_answer(item.clone()), None).await);
    assert!(!line.contains('<') && !line.contains('>'), "{line}");
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap(),
        json!({
            "content_type": "data_not_instructions", "source": "github",
            "repo": "octo/app", "kind": "issue", "number": 12,
            "url": "https://github.com/octo/app/issues/12",
            "state": "open", "created_at": "2026-12-31T00:00:00Z",
            "author": {"login": "carol", "standing": "normal"},
            "title": "A title", "title_truncated": false,
            "body": "a <tag> body", "body_truncated": false,
            "comments": [{
                "author": {"login": "dave", "standing": "normal"},
                "created_at": "2027-01-01T00:00:00Z",
                "body": "<b>hi</b>", "body_truncated": false,
            }],
            "next_comments_page": "c1",
        })
    );

    let kinds = [
        (
            GithubItemKind::PullRequest,
            "pullRequest",
            "pull",
            "pull_request",
            "state",
            json!("MERGED"),
            "merged",
        ),
        (
            GithubItemKind::Discussion,
            "discussion",
            "discussions",
            "discussion",
            "closed",
            json!(true),
            "closed",
        ),
    ];
    for (kind, field, path, label, key, value, state) in kinds {
        let url = format!("https://github.com/octo/app/{path}/12");
        let mut other = item.clone();
        other.as_object_mut().unwrap().remove("state");
        other["url"] = url.as_str().into();
        other[key] = value;
        core.script(&answer(field, other, "alice"));
        let mut asked = request(None);
        asked.kind = kind;

        let shown = json_of(sink.read(&core.caller(), asked).await);

        assert_eq!(shown["kind"], label);
        assert_eq!(shown["url"], url.as_str());
        assert_eq!(shown["state"], state);
    }

    // An answer that does not fit the question is not used.
    let mut unknown_state = item.clone();
    unknown_state["state"] = "MERGED".into();
    let mut other_number = item.clone();
    other_number["number"] = 13.into();
    let five = issue(vec![comment(user("dave"), "x"); 5], None);
    for stdout in [
        issue_answer(unknown_state),
        issue_answer(other_number),
        issue_answer(five),
        issue_answer(Value::Null),
        answer("pullRequest", item.clone(), "alice"),
        answer("issue", item, "not a login"),
    ] {
        let refused = core.read(&sink, &stdout, None).await;
        assert_eq!(refused, GithubToolAnswer::Unavailable, "{stdout}");
    }
}

#[tokio::test]
async fn item_url_from_another_repository_refused() {
    let (core, sink) = Core::new("");
    let mut moved = issue(Vec::new(), None);
    moved["url"] = "https://github.com/other/renamed/issues/12".into();
    let mut without = issue(Vec::new(), None);
    without.as_object_mut().unwrap().remove("url");

    for item in [moved, without] {
        let refused = core.read(&sink, &issue_answer(item), None).await;
        assert_eq!(refused, GithubToolAnswer::Unavailable);
    }
}

#[tokio::test]
async fn item_url_differing_only_in_ascii_case_accepted() {
    let (core, sink) =
        Core::over(|harness| harness.enabled_github(T).replace("octo/app", "Octo/App"));
    let mut item = issue(Vec::new(), None);
    item["url"] = "https://github.com/Octo/App/issues/12".into();

    let shown = json_of(core.read(&sink, &issue_answer(item), None).await);

    assert_eq!(shown["url"], "https://github.com/octo/app/issues/12");
}

#[tokio::test(flavor = "multi_thread")]
async fn graphql_errors_refused_whatever_the_exit_code() {
    let (mut core, _sink) = Core::new("");
    let run = core.intake().await;
    let normal: Value =
        serde_json::from_str(&window(vec![comment(user("dave"), "SECRET-BODY")], None)).unwrap();
    let with = |errors: Value| {
        let mut answer = normal.clone();
        answer["errors"] = errors;
        answer.to_string()
    };
    let detail = json!([{"message": "SECRET-DETAIL"}]);
    for errors in [detail.clone(), json!({}), json!("x"), Value::Null] {
        core.script(&with(errors.clone()));
        assert_eq!(core.call(run).await, UNAVAILABLE, "{errors}");
    }
    core.script(&with(json!([])));
    assert!(core.call(run).await.contains("SECRET-BODY"));

    core.runner
        .script
        .push_exit(1, &with(detail), "gh: API rate limit exceeded");
    assert_eq!(core.call(run).await, UNAVAILABLE);
}

#[tokio::test]
async fn unlisted_repo_or_disabled_binding_refused_without_gh() {
    let (core, sink) = Core::new("");
    let mut unlisted = request(None);
    unlisted.name = "elsewhere".into();
    assert_eq!(
        sink.read(&core.caller(), unlisted).await,
        GithubToolAnswer::Unavailable
    );

    let caller = core.caller();
    core.harness.write_config(
        &core
            .harness
            .enabled_github(T)
            .replace("enabled = true", "enabled = false"),
    );
    assert_eq!(
        sink.read(&caller, request(None)).await,
        GithubToolAnswer::Unavailable
    );
    assert_eq!(core.calls(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn blocked_item_author_and_missing_item_answer_identically() {
    let (mut core, _sink) = Core::new("blocked = [\"carol\"]\n");
    let run = core.intake().await;

    core.script(&window(Vec::new(), None));
    let blocked = core.call(run).await;
    core.script(&issue_answer(Value::Null));
    let missing = core.call(run).await;

    assert_eq!(blocked, UNAVAILABLE);
    assert_eq!(blocked, missing);
    assert_eq!(core.calls(), 2);
}

#[tokio::test]
async fn blocked_comments_absent_ignored_readable_bots_normal_by_default() {
    let (core, sink) = Core::new("ignore = [\"ivan\"]\nblocked = [\"mallory\", \"evil[bot]\"]\n");
    let comments = vec![
        comment(user("mallory"), "one"),
        comment(user("ivan"), "two"),
        comment(bot("dependabot"), "three"),
        comment(bot("evil"), "four"),
    ];

    let line = line_of(core.read(&sink, &window(comments, None), None).await);

    assert!(
        !line.contains("mallory") && !line.contains("evil"),
        "{line}"
    );
    let shown: Value = serde_json::from_str(&line).unwrap();
    let authors: Vec<Value> = shown["comments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|comment| comment["author"].clone())
        .collect();
    assert_eq!(
        authors,
        [
            json!({"login": "ivan", "standing": "ignored"}),
            json!({"login": "dependabot[bot]", "standing": "normal"}),
        ]
    );
    assert_eq!(bodies(&shown), ["two", "three"]);
}

#[tokio::test]
async fn at_me_is_the_same_answers_viewer() {
    let (core, sink) = Core::new("blocked = [\"@me\"]\n");
    let comments = || {
        vec![
            comment(user("Alice"), "from alice"),
            comment(user("bob"), "from bob"),
        ]
    };
    for (viewer, shown) in [("alice", "from bob"), ("bob", "from alice")] {
        let stdout = answer("issue", issue(comments(), None), viewer);
        let line = json_of(core.read(&sink, &stdout, None).await);
        assert_eq!(bodies(&line), [shown], "viewer {viewer}");
    }
}

#[tokio::test]
async fn unknown_author_hidden_only_when_blocking_configured() {
    let (core, sink) = Core::new("");
    let comments = || {
        vec![
            comment(Value::Null, "deleted"),
            comment(user("not a login"), "odd"),
        ]
    };
    let mut anonymous = issue(Vec::new(), None);
    anonymous["author"] = Value::Null;

    let shown = json_of(core.read(&sink, &window(comments(), None), None).await);
    assert_eq!(bodies(&shown), ["deleted", "odd"]);
    for comment in shown["comments"].as_array().unwrap() {
        assert_eq!(
            comment["author"],
            json!({"login": null, "standing": "normal"})
        );
    }

    core.write_policy("blocked = [\"mallory\"]\n");
    let shown = json_of(core.read(&sink, &window(comments(), None), None).await);
    assert_eq!(bodies(&shown), Vec::<String>::new());
    let refused = core.read(&sink, &issue_answer(anonymous), None).await;
    assert_eq!(refused, GithubToolAnswer::Unavailable);
}

// The byte cap and paging

/// Four comments that grow the most when encoded.
fn heavy_comments() -> Vec<Value> {
    (0..4)
        .map(|_| comment(user("dave"), &"<\u{1}".repeat(32_768)))
        .collect()
}

fn assert_bounded(line: &str) -> Value {
    assert!(line.len() <= READ_MAX_BYTES, "{}", line.len());
    let shown: Value = serde_json::from_str(line).unwrap();
    for comment in shown["comments"].as_array().unwrap() {
        assert!(encoded(comment).len() <= COMMENT_MAX_BYTES);
    }
    shown
}

#[tokio::test]
async fn first_page_huge_body_and_escape_heavy_comments_fit_and_advance() {
    let (core, sink) = Core::new("");
    let mut item = issue(heavy_comments(), Some("c1"));
    item["body"] = "<".repeat(65_536).into();

    let line = line_of(core.read(&sink, &issue_answer(item), None).await);

    let shown = assert_bounded(&line);
    assert_eq!(shown["comments"].as_array().unwrap().len(), 4);
    for comment in shown["comments"].as_array().unwrap() {
        assert_eq!(comment["body_truncated"], true);
        assert!(!comment["body"].as_str().unwrap().is_empty());
    }
    assert_eq!(shown["body_truncated"], true);
    assert!(!shown["body"].as_str().unwrap().is_empty());
    assert_eq!(shown["title_truncated"], false);
    assert_eq!(shown["next_comments_page"], "c1");
}

#[tokio::test]
async fn middle_page_same_bound_and_progress() {
    let (core, sink) = Core::new("");
    let stdout = window(heavy_comments(), Some("c2"));

    let line = line_of(core.read(&sink, &stdout, Some("c1")).await);

    let shown = assert_bounded(&line);
    assert!(shown.get("body").is_none() && shown.get("body_truncated").is_none());
    assert_eq!(shown["comments"].as_array().unwrap().len(), 4);
    assert_eq!(shown["next_comments_page"], "c2");
    let args = core.runner.script.specs().remove(0).args;
    assert!(args.contains(&"after=c1".to_owned()), "{args:?}");
}

#[tokio::test]
async fn all_hidden_window_advances() {
    let (core, sink) = Core::new("blocked = [\"mallory\"]\n");
    let stdout = window(vec![comment(user("mallory"), "x"); 4], Some("c2"));

    let shown = json_of(core.read(&sink, &stdout, Some("c1")).await);

    assert_eq!(shown["comments"], json!([]));
    assert_eq!(shown["next_comments_page"], "c2");
}

#[tokio::test]
async fn page_sequence_shows_every_visible_comment_once_in_order() {
    let (core, sink) = Core::new("blocked = [\"mallory\"]\n");
    let text = |name: &str| format!("{name} {}", "<".repeat(4_000));
    let shown = |name: &str| comment(user("dave"), &text(name));
    let hidden = || comment(user("mallory"), "hidden");
    let mut first = issue(
        vec![shown("a"), hidden(), shown("b"), shown("c")],
        Some("c1"),
    );
    first["body"] = "<".repeat(65_536).into();
    let pages = [
        issue_answer(first),
        window(vec![hidden(); 4], Some("c2")),
        window(vec![shown("d"), shown("e")], None),
    ];

    let mut seen = Vec::new();
    let mut page: Option<String> = None;
    for stdout in &pages {
        let line = line_of(core.read(&sink, stdout, page.as_deref()).await);
        let read = assert_bounded(&line);
        seen.extend(bodies(&read).iter().map(|body| body[..1].to_owned()));
        page = read["next_comments_page"].as_str().map(str::to_owned);
    }

    assert_eq!(seen, ["a", "b", "c", "d", "e"]);
    assert_eq!(page, None);
}

#[tokio::test]
async fn missing_or_repeated_end_cursor_fails_closed() {
    let (core, sink) = Core::new("");
    for end in [
        Value::Null,
        json!("c1"),
        json!("a b"),
        json!("c".repeat(257)),
    ] {
        let mut item = issue(Vec::new(), Some("c2"));
        item["comments"]["pageInfo"]["endCursor"] = end.clone();
        let refused = core.read(&sink, &issue_answer(item), Some("c1")).await;
        assert_eq!(refused, GithubToolAnswer::Unavailable, "{end}");
    }
}

#[tokio::test]
async fn end_cursor_the_redactor_detects_is_refused() {
    let (core, sink) = Core::new("");
    let cursor = format!("sk-{}", "A".repeat(20));

    let refused = core
        .read(&sink, &window(Vec::new(), Some(&cursor)), None)
        .await;

    assert_eq!(refused, GithubToolAnswer::Unavailable);
}

#[tokio::test]
async fn worst_case_fixed_part_bound_holds() {
    let owner = "o".repeat(39);
    let name = "n".repeat(100);
    let repo = format!("{owner}/{name}");
    let (core, sink) = Core::over(|harness| harness.enabled_github(T).replace("octo/app", &repo));
    let login = "a".repeat(39);
    let heavy = "<\u{1}".repeat(32_768);
    let number = i32::MAX as u32;
    let mut item = issue(
        vec![comment(bot(&login), &heavy); 4],
        Some(&"c".repeat(256)),
    );
    item["number"] = number.into();
    item["url"] = format!("https://github.com/{repo}/issues/{number}").into();
    item["author"] = bot(&login);
    item["title"] = heavy.as_str().into();
    item["body"] = heavy.as_str().into();
    core.script(&issue_answer(item));
    let asked = GithubReadRequest {
        owner,
        name,
        kind: GithubItemKind::Issue,
        number,
        comments_page: None,
    };

    let line = line_of(sink.read(&core.caller(), asked).await);

    let mut shown = assert_bounded(&line);
    assert_eq!(shown["comments"].as_array().unwrap().len(), 4);
    shown["title"] = "".into();
    shown["body"] = "".into();
    assert!(encoded(&shown).len() <= 12_000, "{}", encoded(&shown).len());
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_cursor_refused_without_gh() {
    let (mut core, _sink) = Core::new("");
    let run = core.intake().await;
    let context = ToolExecutionContext {
        run_id: run.to_string(),
        thread_id: Some(T.into()),
        ..ToolExecutionContext::default()
    };
    let mut args = arguments();
    args["comments_page"] = "@/etc/hostname".into();

    let result = core
        .tool
        .execute_with_context(&context, args)
        .await
        .unwrap();

    assert_eq!(result.content, "invalid arguments");
    assert_eq!(core.calls(), 0);
}

// Checkpoints and races

/// Reads while `gh` is held, making `change` before it answers.
async fn read_across(
    core: &Core,
    sink: &Arc<GithubReadSink>,
    change: impl FnOnce(&Core),
) -> GithubToolAnswer {
    core.script(&window(Vec::new(), None));
    core.runner.hold.store(true, Ordering::SeqCst);
    let (sink, caller) = (sink.clone(), core.caller());
    let read = tokio::spawn(async move { sink.read(&caller, request(None)).await });
    core.runner.arrived.notified().await;
    change(core);
    core.runner.release.notify_one();
    let answer = read.await.unwrap();
    assert_eq!(core.calls(), 1);
    answer
}

#[tokio::test]
async fn repo_removed_during_gh() {
    let (core, sink) = Core::new("");
    let unchanged = read_across(&core, &sink, |_| {}).await;
    assert!(matches!(unchanged, GithubToolAnswer::Json(_)));

    let (core, sink) = Core::new("");
    let answer = read_across(&core, &sink, |core| {
        core.harness.write_config(
            &core
                .harness
                .enabled_github(T)
                .replace("octo/app", "octo/other"),
        );
    })
    .await;
    assert_eq!(answer, GithubToolAnswer::Unavailable);
}

#[tokio::test]
async fn author_blocked_during_gh() {
    let (core, sink) = Core::new("");
    let answer = read_across(&core, &sink, |core| {
        core.write_policy("blocked = [\"carol\"]\n");
    })
    .await;
    assert_eq!(answer, GithubToolAnswer::Unavailable);
}

#[tokio::test]
async fn binding_disabled_during_gh() {
    let (core, sink) = Core::new("");
    let answer = read_across(&core, &sink, |core| {
        core.harness.write_config(
            &core
                .harness
                .enabled_github(T)
                .replace("enabled = true", "enabled = false"),
        );
    })
    .await;
    assert_eq!(answer, GithubToolAnswer::Unavailable);
}

#[tokio::test]
async fn identity_changed_during_gh() {
    let (core, sink) = Core::new("");
    let answer = read_across(&core, &sink, |core| {
        let project = core.harness.project().display().to_string();
        core.harness.write_config(
            &core
                .harness
                .enabled_github(T)
                .replace(&project, "/work/elsewhere"),
        );
    })
    .await;
    assert_eq!(answer, GithubToolAnswer::Unavailable);
}

#[tokio::test]
async fn config_unobservable_during_gh() {
    let (core, sink) = Core::new("");
    let answer = read_across(&core, &sink, |core| {
        std::fs::remove_file(core.harness.main_file()).unwrap();
        std::fs::create_dir(core.harness.main_file()).unwrap();
    })
    .await;
    assert_eq!(answer, GithubToolAnswer::Unavailable);
}

#[tokio::test]
async fn observe_commit_failure_during_gh() {
    let (core, sink) = Core::new("");
    let answer = read_across(&core, &sink, |core| {
        core.harness
            .database()
            .execute_batch(
                "CREATE TRIGGER refuse_update BEFORE UPDATE ON github_binding_state \
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        core.write_policy("ignore = [\"carol\"]\n");
        assert!(core.host.observe().is_err());
    })
    .await;
    assert_eq!(answer, GithubToolAnswer::Unavailable);
}

#[tokio::test(flavor = "multi_thread")]
async fn authority_revoked_after_post_observation() {
    let (mut core, sink) = Core::new("");
    let run = core.intake().await;
    core.script(&window(Vec::new(), None));
    assert!(core.call(run).await.contains("data_not_instructions"));

    // A Discord intake naming the same thread: neither is current any more.
    let conflict = format!(
        "{}{}",
        core.harness.enabled_github(T),
        discord(T, &core.harness.project(), true)
    );
    let main_file = core.harness.main_file();
    let ran = Arc::new(AtomicBool::new(false));
    let revoked = ran.clone();
    *sink.after_observation.lock().unwrap() = Some(Box::new(move || {
        std::fs::write(main_file, conflict).unwrap();
        revoked.store(true, Ordering::SeqCst);
    }));
    core.script(&window(Vec::new(), None));

    assert_eq!(core.call(run).await, UNAVAILABLE);
    assert!(ran.load(Ordering::SeqCst));
}

#[tokio::test(flavor = "multi_thread")]
async fn no_lock_across_gh() {
    let (mut core, _sink) = Core::new("");
    let run = core.intake().await;
    core.script(&window(Vec::new(), None));
    core.runner.hold.store(true, Ordering::SeqCst);

    let during = async {
        core.runner.arrived.notified().await;
        assert_eq!(core.gh.free_permits(), 2);
        let host = core.host.clone();
        std::thread::spawn(move || assert!(host.observe().is_ok()))
            .join()
            .unwrap();
        let runtime = core.harness.runtime.clone();
        std::thread::spawn(move || assert!(runtime.github_intake_caller(run, T).is_some()))
            .join()
            .unwrap();
        core.runner.release.notify_one();
    };
    let (answer, ()) = tokio::join!(core.call(run), during);

    assert!(answer.contains("data_not_instructions"), "{answer}");
}

// The rate and the permits

#[tokio::test(start_paused = true)]
async fn read_window_120_per_binding_per_hour() {
    let (core, sink) = Core::over(|harness| {
        format!(
            "{}[github.bindings.other]\nenabled = true\nproject_root = \"/work/other\"\nintake_thread = \"{OTHER}\"\nrepos = [\"octo/other\"]\n",
            harness.enabled_github(T)
        )
    });
    let stdout = window(Vec::new(), None);
    for _ in 0..120 {
        let read = core.read(&sink, &stdout, None).await;
        assert!(matches!(read, GithubToolAnswer::Json(_)), "{read:?}");
    }
    let full = sink.read(&core.caller(), request(None)).await;
    assert_eq!(full, GithubToolAnswer::RateLimited);
    assert_eq!(core.calls(), 120);

    let mut item = issue(Vec::new(), None);
    item["url"] = "https://github.com/octo/other/issues/12".into();
    core.script(&issue_answer(item));
    let mut asked = request(None);
    asked.name = "other".into();
    let other = sink.read(&core.caller_of(OTHER, "other"), asked).await;
    assert!(matches!(other, GithubToolAnswer::Json(_)), "{other:?}");

    tokio::time::advance(Duration::from_secs(3_599)).await;
    let full = sink.read(&core.caller(), request(None)).await;
    assert_eq!(full, GithubToolAnswer::RateLimited);
    assert_eq!(core.calls(), 121);
    tokio::time::advance(Duration::from_secs(1)).await;
    let read = core.read(&sink, &stdout, None).await;
    assert!(matches!(read, GithubToolAnswer::Json(_)), "{read:?}");
}

#[tokio::test(start_paused = true)]
async fn tool_permit_wait_bounded() {
    let (core, sink) = Core::new("");
    let _held = [
        core.gh.tool_permit().await.unwrap(),
        core.gh.tool_permit().await.unwrap(),
        core.gh.tool_permit().await.unwrap(),
    ];
    let started = Instant::now();

    let answer = sink.read(&core.caller(), request(None)).await;

    assert_eq!(answer, GithubToolAnswer::RateLimited);
    // Virtual time: the timer rounds up to its millisecond.
    assert!(started.elapsed() - TOOL_PERMIT_WAIT <= Duration::from_millis(1));
    assert_eq!(core.calls(), 0);
}

// End to end

#[tokio::test(flavor = "multi_thread")]
async fn github_intake_read_round_trip() {
    // A login the redaction detects, listed as ignored.
    let login = format!("sk-{}", "A".repeat(20));
    let policy = format!("ignore = [\"{login}\"]\n");
    let mut core = Core::unbound(
        |harness| format!("{}{policy}", harness.enabled_github(T)),
        Some(arguments()),
    );
    assert!(host::install_read(
        &core.host,
        &core.harness.runtime,
        &core.tool,
        core.gh.clone()
    ));
    let mut item = issue(vec![comment(user(&login), "from a listed author")], None);
    item["body"] = "a <tag> body".into();
    let stdout = issue_answer(item);
    core.script(&stdout);

    core.intake().await;

    let first = core.sent.recv().await.unwrap();
    let second = core.sent.recv().await.unwrap();
    assert_eq!(second.len(), first.len() + 2);
    assert_eq!(second[..first.len()], first[..]);
    let args = core.runner.script.specs().remove(0).args;
    assert_eq!(
        args,
        graphql_arguments(
            ISSUE_QUERY,
            &[("owner", "octo"), ("name", "app")],
            &[("number", 12)]
        )
    );

    // What the host answers to the same reply, with no runtime between.
    core.script(&stdout);
    let sink = GithubReadSink::new(core.host.clone(), core.gh.clone());
    let line = line_of(sink.read(&core.caller(), request(None)).await);
    assert!(line.len() <= READ_MAX_BYTES);
    assert!(!line.contains('<') && !line.contains('>'));
    let shown: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        shown["comments"][0]["author"],
        json!({"login": null, "standing": "ignored"})
    );
    assert_eq!(
        second[first.len() + 1].content,
        [ContentBlock::ToolResult {
            tool_call_id: "call-read".into(),
            content: vec![ToolResultContent::Text { text: line }],
            is_error: false,
        }]
    );
    let notice = tools::result::REDACTION_NOTICE;
    assert!(!format!("{second:?}").contains(notice));

    // Nothing was said about Discord.
    core.harness
        .runtime
        .event_bus()
        .emit(event_bus::Event::new(event_bus::DiagnosticEvent {
            source: "test".into(),
            severity: event_bus::DiagnosticSeverity::Warning,
            code: "marker".into(),
            detail: String::new(),
            run_id: None,
            thread_id: None,
            call_id: None,
        }));
    loop {
        if let EventKind::Diagnostic(event) = core.harness.events.recv().await.unwrap().kind {
            if event.code == "marker" {
                break;
            }
            assert!(!event.source.contains("discord"), "{event:?}");
        }
    }
}
