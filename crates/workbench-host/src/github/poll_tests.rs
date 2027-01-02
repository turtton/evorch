//! The poller over the installed host: a real runtime, storage and settings file, a fake
//! GitHub behind the process runner and Tokio's virtual time. No test runs `gh`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use event_bus::{EventKind, EventReceiver};
use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolSpec, Usage};
use runtime::github_delivery::{
    GITHUB_NOTICE_HEADER, GITHUB_NOTICE_SENTENCE, GithubDeliveryOutcome, GithubDeliverySink,
    GithubDeliveryView, GithubHold, GithubNack,
};
use runtime::pull_requests::{ProcessError, ProcessOutput, ProcessRunner, ProcessSpec};
use runtime::{AgentInvocationContext, AgentModel, Role, RunId, RuntimeError};
use serde_json::{Value, json};
use storage::github_binding::GithubExpect;
use storage::github_notice::{GithubItemKind, GithubNoticeInput, RoundCommit, github_notice_id};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::Instant;

use super::{
    DISCUSSIONS_BASELINE_QUERY, DISCUSSIONS_PAGE_QUERY, IDLE_WAIT, ISSUES_BASELINE_QUERY,
    ISSUES_PAGE_QUERY, PULL_REQUESTS_BASELINE_QUERY, PULL_REQUESTS_PAGE_QUERY, Poller, Step,
    VIEWER_QUERY,
};
use crate::github::delivery::GithubDeliverySinkImpl;
use crate::github::gh::{GH_MAX_CONCURRENT, GhClient};
use crate::github::host::{self, GithubHost};
use crate::github::ingress_tests::{Harness, T, run_of};

const ISSUES: &str = "octo/app issues";
const PULLS: &str = "octo/app pullRequests";
const DISCUSSIONS: &str = "octo/app discussions";

/// What the fake answers instead of its items.
#[derive(Clone)]
enum Reply {
    Output(ProcessOutput),
    Missing,
}

fn exit(code: i32, stdout: &str, stderr: &str) -> ProcessOutput {
    ProcessOutput {
        exit_code: Some(code),
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.as_bytes().to_vec(),
        ..ProcessOutput::default()
    }
}

#[derive(Default)]
struct Remote {
    /// `owner/name connection` to its items in creation order.
    items: BTreeMap<String, Vec<(u32, Value)>>,
    viewer: String,
    remaining: Option<u64>,
    replies: HashMap<String, Reply>,
    /// Labels whose calls wait for a release.
    held: HashSet<String>,
    asked: Vec<Asked>,
    specs: Vec<ProcessSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Asked {
    /// `viewer`, or `owner/name connection`.
    label: String,
    /// `None` for a baseline or the viewer.
    first: Option<u64>,
    after: Option<String>,
}

/// A fake GitHub behind the process runner: it answers each query from its items, with
/// cursors that count the items passed.
#[derive(Default)]
struct Github {
    remote: Mutex<Remote>,
    arrived: Notify,
    release: Notify,
}

impl Github {
    fn remote(&self) -> std::sync::MutexGuard<'_, Remote> {
        self.remote.lock().unwrap()
    }

    fn add(&self, label: &str, numbers: impl IntoIterator<Item = u32>) {
        self.add_by(
            label,
            numbers,
            json!({"__typename": "User", "login": "alice"}),
        );
    }

    fn add_by(&self, label: &str, numbers: impl IntoIterator<Item = u32>, author: Value) {
        self.remote()
            .items
            .entry(label.into())
            .or_default()
            .extend(numbers.into_iter().map(|number| (number, author.clone())));
    }

    fn reply(&self, label: &str, reply: Reply) {
        self.remote().replies.insert(label.into(), reply);
    }

    fn hold(&self, label: &str) {
        self.remote().held.insert(label.into());
    }

    fn unhold(&self) {
        self.remote().held.clear();
        self.release.notify_one();
    }

    /// The calls made since the last time this was asked.
    fn take(&self) -> Vec<Asked> {
        std::mem::take(&mut self.remote().asked)
    }

    fn labels(&self) -> Vec<String> {
        self.take().into_iter().map(|asked| asked.label).collect()
    }

    fn answer(&self, spec: &ProcessSpec) -> (Asked, Result<ProcessOutput, ProcessError>) {
        let variables: HashMap<&str, &str> = spec
            .args
            .iter()
            .filter_map(|argument| argument.split_once('='))
            .collect();
        let query = variables["query"];
        let remote = self.remote();
        let rate = json!({
            "remaining": remote.remaining.unwrap_or(5000),
            "resetAt": chrono::DateTime::from_timestamp(
                i64::try_from(
                    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 600,
                )
                .unwrap(),
                0,
            )
            .unwrap()
            .to_rfc3339(),
        });
        let (asked, body) = if query == VIEWER_QUERY {
            let asked = Asked {
                label: "viewer".into(),
                first: None,
                after: None,
            };
            let viewer = json!({"viewer": {"login": remote.viewer}, "rateLimit": rate});
            (asked, json!({"data": viewer}))
        } else {
            let (connection, path) = [
                ("pullRequests", "pull"),
                ("discussions", "discussions"),
                ("issues", "issues"),
            ]
            .into_iter()
            .find(|(connection, _)| query.contains(&format!("{connection}(")))
            .unwrap();
            let repo = format!("{}/{}", variables["owner"], variables["name"]);
            let asked = Asked {
                label: format!("{repo} {connection}"),
                first: variables.get("first").map(|first| first.parse().unwrap()),
                after: variables.get("after").map(|after| (*after).to_owned()),
            };
            let items = remote.items.get(&asked.label).cloned().unwrap_or_default();
            let (start, count) = match asked.first {
                Some(first) => {
                    let start = asked
                        .after
                        .as_deref()
                        .map_or(0, |after| after[1..].parse().unwrap());
                    (start, usize::try_from(first).unwrap())
                }
                None => (items.len().saturating_sub(1), 1),
            };
            let nodes: Vec<Value> = items
                .iter()
                .skip(start)
                .take(count)
                .map(|(number, author)| {
                    json!({
                        "number": number,
                        "url": format!("https://github.com/{repo}/{path}/{number}"),
                        "createdAt": "2027-01-01T00:00:00Z",
                        "author": author,
                    })
                })
                .collect();
            let end = start + nodes.len();
            let page = json!({
                "pageInfo": {
                    "hasNextPage": end < items.len(),
                    "endCursor": (!nodes.is_empty()).then(|| format!("c{end}")),
                },
                "nodes": nodes,
            });
            let mut data = json!({"rateLimit": rate, "repository": {}});
            data["repository"][connection] = page;
            (asked, json!({"data": data}))
        };
        let reply = match remote.replies.get(&asked.label) {
            Some(Reply::Output(output)) => Ok(output.clone()),
            Some(Reply::Missing) => Err(ProcessError::NotFound),
            None => Ok(exit(0, &body.to_string(), "")),
        };
        (asked, reply)
    }
}

#[async_trait::async_trait]
impl ProcessRunner for Github {
    async fn run(&self, spec: ProcessSpec) -> Result<ProcessOutput, ProcessError> {
        let (asked, reply) = self.answer(&spec);
        let held = {
            let mut remote = self.remote();
            let held = remote.held.contains(&asked.label);
            remote.asked.push(asked);
            remote.specs.push(spec);
            held
        };
        if held {
            self.arrived.notify_one();
            self.release.notified().await;
        }
        reply
    }
}

struct Request {
    messages: Vec<Message>,
    answer: oneshot::Sender<Answer>,
}

enum Answer {
    Text,
    /// Calls `github_read`, which ends in a tool boundary.
    Read,
}

impl Request {
    fn answer(self, answer: Answer) {
        assert!(self.answer.send(answer).is_ok(), "the model call is alive");
    }

    fn wire(&self) -> Vec<String> {
        self.messages
            .iter()
            .map(|message| serde_json::to_string(message).unwrap())
            .collect()
    }
}

struct Scripted(mpsc::UnboundedSender<Request>);

#[async_trait::async_trait]
impl AgentModel for Scripted {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "github-poll-test".into()
    }

    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        messages: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        let (answer, answered) = oneshot::channel();
        let _ = self.0.send(Request {
            messages: messages.to_vec(),
            answer,
        });
        let Ok(answer) = answered.await else {
            return std::future::pending().await;
        };
        let (content, finish_reason) = match answer {
            Answer::Text => (
                ContentBlock::Text {
                    text: "done".into(),
                },
                FinishReason::Stop,
            ),
            Answer::Read => (
                ContentBlock::ToolUse {
                    id: "call-read".into(),
                    name: "github_read".into(),
                    input: json!({}),
                },
                FinishReason::ToolUse,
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
}

struct Read;

#[async_trait::async_trait]
impl tools::Tool for Read {
    fn name(&self) -> &str {
        "github_read"
    }

    fn schema(&self) -> Value {
        json!({"type": "object"})
    }

    fn permissions(&self) -> tools::Permissions {
        tools::Permissions::read_only()
    }

    async fn execute(&self, _: Value) -> Result<tools::ToolResult, tools::ToolError> {
        Ok(tools::ToolResult::success("read"))
    }
}

/// A core whose installed host polls the fake GitHub.
struct Core {
    harness: Harness,
    host: Arc<GithubHost>,
    github: Arc<Github>,
    gh: GhClient,
    poller: Poller,
    requests: mpsc::UnboundedReceiver<Request>,
    events: EventReceiver,
}

impl Core {
    /// The one binding `app` of `octo/app`, with `extra` lines after it.
    fn new(extra: &str) -> Self {
        let (sender, requests) = mpsc::unbounded_channel();
        let harness = Harness::with(
            Arc::new(Read),
            Arc::new(Scripted(sender)),
            Arc::new(AtomicUsize::new(0)),
        );
        harness.intake_thread(T);
        harness.write_config(&format!("{}{extra}", harness.enabled_github(T)));
        let host = harness.install();
        let github = Arc::new(Github::default());
        github.remote().viewer = "me".into();
        let gh = GhClient::new(github.clone());
        let poller = Poller::new(host.clone(), gh.clone());
        let events = harness.runtime.event_bus().subscribe();
        Self {
            harness,
            host,
            github,
            gh,
            poller,
            requests,
            events,
        }
    }

    /// Writes the file as a hand edit does: nothing is told to observe it.
    fn edit(&self, extra: &str) {
        self.harness
            .write_config(&format!("{}{extra}", self.harness.enabled_github(T)));
    }

    /// Runs the next round that falls due, moving the virtual time to it.
    async fn round(&mut self) {
        loop {
            match self.poller.step().await {
                Step::Ran => return,
                Step::Sleep(until) => {
                    tokio::time::advance(until.saturating_duration_since(Instant::now())).await;
                }
            }
        }
    }

    fn sql(&self) -> rusqlite::Connection {
        self.harness.database()
    }

    fn rows(&self, query: &str) -> Vec<String> {
        let database = self.sql();
        let mut statement = database.prepare(query).unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn cursors(&self, key: &str) -> Vec<String> {
        self.rows(&format!(
            "SELECT repo || ' ' || kind || ' ' || coalesce(cursor, '-') FROM github_scan_state \
             WHERE binding_key = '{key}' ORDER BY repo, kind"
        ))
    }

    /// `number kind state` of every notice, in the order they were stored.
    fn notices(&self) -> Vec<String> {
        self.rows("SELECT number || ' ' || kind || ' ' || state FROM github_notices ORDER BY seq")
    }

    fn pending(&self) -> usize {
        self.rows("SELECT notice_id FROM github_notices WHERE state = 'pending'")
            .len()
    }

    /// `round_seq rotation` of the binding.
    fn token(&self, key: &str) -> Vec<String> {
        self.rows(&format!(
            "SELECT round_seq || ' ' || rotation FROM github_poll_state WHERE binding_key = '{key}'"
        ))
    }

    fn expect(&self, key: &str) -> GithubExpect {
        let row = self
            .harness
            .runtime
            .with_storage_reader(|db| db.github_binding_row(key))
            .unwrap()
            .unwrap()
            .unwrap();
        GithubExpect {
            binding_key: row.binding_key,
            generation: row.generation,
            config_revision: row.config_revision,
        }
    }

    /// Stores pending notices of `app` as an earlier round did.
    fn seed(&self, numbers: impl IntoIterator<Item = u32>) {
        self.harness
            .storage
            .handle()
            .github_commit_round(RoundCommit {
                expect: self.expect("app"),
                intake_thread: T.into(),
                scans: Vec::new(),
                notices: numbers
                    .into_iter()
                    .map(|number| GithubNoticeInput {
                        repo: "octo/app".into(),
                        kind: GithubItemKind::Issue,
                        number,
                        created_at: Some("2027-01-01T00:00:00Z".into()),
                        author_login: Some("alice".into()),
                    })
                    .collect(),
                rotation: 0,
                now_ns: i64::try_from(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_nanos(),
                )
                .unwrap(),
            })
            .unwrap();
    }

    /// The diagnostic codes of the intake published since the last time this was asked.
    async fn diagnostics(&mut self) -> Vec<String> {
        const END: &str = "test_end";
        self.host.report(END, "");
        let mut codes = Vec::new();
        loop {
            let EventKind::Diagnostic(event) = self.events.recv().await.unwrap().kind else {
                continue;
            };
            if event.code == END {
                return codes;
            }
            if event.source == "github_intake" {
                codes.push(event.code);
            }
        }
    }

    async fn request(&mut self) -> Request {
        self.requests.recv().await.unwrap()
    }

    /// A live intake root in its first model call.
    async fn intake(&mut self) -> (RunId, Request) {
        host::install_delivery(&self.host, &self.harness.runtime);
        let run = run_of(&self.harness.send_text(T, "s1").unwrap());
        let first = self.request().await;
        (run, first)
    }

    /// A live intake root that had one turn and waits, and what that turn sent.
    async fn waiting_intake(&mut self) -> (RunId, Vec<String>) {
        let (run, first) = self.intake().await;
        let sent = first.wire();
        first.answer(Answer::Text);
        self.harness.waiting(run).await;
        (run, sent)
    }

    async fn drive(&self) -> GithubDeliveryOutcome {
        self.harness.runtime.drive_github_delivery(T).await.unwrap()
    }

    /// Drives in a task and returns once the claim of `run` waits for a boundary.
    async fn claimed(&self, run: RunId) -> tokio::task::JoinHandle<GithubDeliveryOutcome> {
        let runtime = self.harness.runtime.clone();
        let drive = tokio::spawn(async move { runtime.drive_github_delivery(T).await.unwrap() });
        self.harness.runtime.wait_github_claim_for_test(run).await;
        drive
    }

    /// Delivers to a waiting intake and returns the outcome and the request it made.
    async fn deliver(&mut self, run: RunId) -> (GithubDeliveryOutcome, Vec<String>) {
        let runtime = self.harness.runtime.clone();
        let drive = tokio::spawn(async move { runtime.drive_github_delivery(T).await.unwrap() });
        let next = self.request().await;
        let wire = next.wire();
        let outcome = drive.await.unwrap();
        next.answer(Answer::Text);
        self.harness.waiting(run).await;
        (outcome, wire)
    }

    /// The wire form of the one message a delivery appends for issues `numbers`.
    fn notice_message(&self, numbers: impl IntoIterator<Item = u32>) -> String {
        let generation = self.expect("app").generation;
        let mut text = format!("{GITHUB_NOTICE_HEADER}{GITHUB_NOTICE_SENTENCE}\n");
        for number in numbers {
            let id = github_notice_id("app", generation, "octo/app", GithubItemKind::Issue, number);
            text.push_str(&format!(
                "{{\"notice\":\"{id}\",\"repo\":\"octo/app\",\"kind\":\"issue\",\"number\":{number},\"url\":\"https://github.com/octo/app/issues/{number}\",\"created_at\":\"2027-01-01T00:00:00Z\"}}\n"
            ));
        }
        serde_json::to_string(&Message {
            role: providers::Role::User,
            content: vec![ContentBlock::Text { text }],
        })
        .unwrap()
    }
}

const EVERY_MINUTE: &str = "poll_interval_minutes = 1\n";
const ME_BLOCKED: &str = "blocked = [\"@me\"]\n";
const ME_IGNORED: &str = "ignore = [\"@me\"]\n";

/// A second binding, `other`, of another project.
fn second() -> &'static str {
    "[github.bindings.other]\nenabled = true\nproject_root = \"/work/other\"\nintake_thread = \"thread-other\"\nrepos = [\"octo/other\"]\n"
}

#[test]
fn poll_queries_pinned() {
    assert_eq!(
        VIEWER_QUERY,
        "query{viewer{login} rateLimit{remaining resetAt}}"
    );
    for (page, baseline, connection) in [
        (ISSUES_PAGE_QUERY, ISSUES_BASELINE_QUERY, "issues"),
        (
            PULL_REQUESTS_PAGE_QUERY,
            PULL_REQUESTS_BASELINE_QUERY,
            "pullRequests",
        ),
        (
            DISCUSSIONS_PAGE_QUERY,
            DISCUSSIONS_BASELINE_QUERY,
            "discussions",
        ),
    ] {
        assert_eq!(
            page,
            format!(
                "query($owner:String!,$name:String!,$first:Int!,$after:String){{rateLimit{{remaining resetAt}} repository(owner:$owner,name:$name){{{connection}(first:$first,after:$after,orderBy:{{field:CREATED_AT,direction:ASC}}){{pageInfo{{hasNextPage endCursor}} nodes{{number url createdAt author{{__typename login}}}}}}}}}}"
            )
        );
        assert_eq!(
            baseline,
            format!(
                "query($owner:String!,$name:String!){{rateLimit{{remaining resetAt}} repository(owner:$owner,name:$name){{{connection}(last:1,orderBy:{{field:CREATED_AT,direction:ASC}}){{pageInfo{{hasNextPage endCursor}} nodes{{number url createdAt author{{__typename login}}}}}}}}}}"
            )
        );
    }
}

// Given: repositories with issues, and no pull request or discussion
// When: they are observed for the first time, and again without anything new
// Then: the first round takes a baseline without notices; the second keeps every cursor and
//       reports nothing
#[tokio::test(start_paused = true)]
async fn first_round_baselines_without_notices_including_empty_repo() {
    let mut core = Core::new("");
    core.github.add(ISSUES, [1, 2]);
    core.round().await;

    let queries: Vec<String> = core
        .github
        .remote()
        .specs
        .iter()
        .map(|spec| spec.args[5].clone())
        .collect();
    assert_eq!(
        queries,
        [
            format!("query={ISSUES_BASELINE_QUERY}"),
            format!("query={PULL_REQUESTS_BASELINE_QUERY}"),
            format!("query={DISCUSSIONS_BASELINE_QUERY}"),
        ]
    );
    assert_eq!(core.github.labels(), [ISSUES, PULLS, DISCUSSIONS]);
    let baseline = [
        "octo/app discussion -",
        "octo/app issue c2",
        "octo/app pull_request -",
    ];
    assert_eq!(core.cursors("app"), baseline);
    assert_eq!(core.notices(), Vec::<String>::new());
    assert_eq!(core.token("app"), ["1 1"]);

    core.round().await;
    assert_eq!(core.cursors("app"), baseline);
    assert_eq!(core.notices(), Vec::<String>::new());
    assert_eq!(core.token("app"), ["2 2"]);
    assert_eq!(core.diagnostics().await, Vec::<String>::new());
}

// Given: a baseline
// When: new items appear
// Then: each kind's items become notices in creation order, starting at the round's head
#[tokio::test(start_paused = true)]
async fn items_after_baseline_noticed_in_creation_order() {
    let mut core = Core::new("");
    core.github.add(ISSUES, [1]);
    core.round().await;
    core.github.add(ISSUES, [3, 4]);
    core.github.add(PULLS, [5]);
    core.github.take();

    core.round().await;

    // The second round starts at the pull requests.
    assert_eq!(core.github.labels(), [PULLS, DISCUSSIONS, ISSUES]);
    assert_eq!(
        core.notices(),
        [
            "5 pull_request pending",
            "3 issue pending",
            "4 issue pending"
        ]
    );
    assert_eq!(core.cursors("app")[1], "octo/app issue c3");
    assert_eq!(core.cursors("app")[2], "octo/app pull_request c1");
}

// Given: lists that name a blocked and an ignored account
// When: new items of them, of an unknown author and of a bot appear
// Then: only what is not withheld is stored, and the cursor passes them all
#[tokio::test(start_paused = true)]
async fn visibility_blocked_ignored_unknown_bots() {
    for (lists, stored) in [
        (
            "blocked = [\"mallory\"]\nignore = [\"ignored\"]\n",
            vec!["1", "5"],
        ),
        ("ignore = [\"ignored\"]\n", vec!["1", "2", "4", "5"]),
    ] {
        let mut core = Core::new(lists);
        core.round().await;
        let user = |login: &str| json!({"__typename": "User", "login": login});
        core.github.add(ISSUES, [1]);
        core.github.add_by(ISSUES, [2], user("Mallory"));
        core.github.add_by(ISSUES, [3], user("ignored"));
        core.github.add_by(ISSUES, [4], Value::Null);
        core.github.add_by(
            ISSUES,
            [5],
            json!({"__typename": "Bot", "login": "dependabot"}),
        );

        core.round().await;

        let numbers = core.rows("SELECT CAST(number AS TEXT) FROM github_notices ORDER BY seq");
        assert_eq!(numbers, stored, "{lists}");
        assert_eq!(core.cursors("app")[1], "octo/app issue c5", "{lists}");
        assert!(
            core.rows("SELECT author_login FROM github_notices WHERE number = 5")
                == ["dependabot[bot]"]
        );
    }
}

// Given: more new items than the store has room for
// When: rounds read them
// Then: a page asks no more than the room, and the cursor stops after what was stored
#[tokio::test(start_paused = true)]
async fn room_bounds_first_and_cursor_stops_at_page_end() {
    let mut core = Core::new("");
    core.round().await;
    core.github.add(ISSUES, 1..=95);
    core.github.take();
    core.round().await;
    let firsts = |asked: Vec<Asked>| -> Vec<(String, Option<u64>, Option<String>)> {
        asked
            .into_iter()
            .filter(|asked| asked.label == ISSUES)
            .map(|asked| (asked.label, asked.first, asked.after))
            .collect()
    };
    assert_eq!(
        firsts(core.github.take()),
        [
            (ISSUES.to_owned(), Some(50), None),
            (ISSUES.to_owned(), Some(50), Some("c50".into()))
        ]
    );
    assert_eq!(core.pending(), 95);

    core.github.add(ISSUES, 96..=115);
    core.round().await;

    assert_eq!(
        firsts(core.github.take()),
        [(ISSUES.to_owned(), Some(5), Some("c95".into()))]
    );
    assert_eq!(core.pending(), 100);
    assert_eq!(core.cursors("app")[1], "octo/app issue c100");
}

// Given: more than two pages of new issues, none of which takes room
// When: rounds read them
// Then: a round stops after two pages and the next one goes on from there
#[tokio::test(start_paused = true)]
async fn a_target_is_read_at_most_two_pages_a_round() {
    let mut core = Core::new("ignore = [\"mallory\"]\n");
    core.round().await;
    core.github.add_by(
        ISSUES,
        1..=120,
        json!({"__typename": "User", "login": "mallory"}),
    );
    let afters = |asked: Vec<Asked>| -> Vec<Option<String>> {
        asked
            .into_iter()
            .filter(|asked| asked.label == ISSUES)
            .map(|asked| asked.after)
            .collect()
    };
    core.github.take();

    core.round().await;

    assert_eq!(afters(core.github.take()), [None, Some("c50".into())]);
    assert_eq!(
        (core.pending(), core.cursors("app")[1].as_str()),
        (0, "octo/app issue c100")
    );
    core.round().await;
    assert_eq!(afters(core.github.take()), [Some("c100".into())]);
    assert_eq!(core.cursors("app")[1], "octo/app issue c120");
}

// Given: the issues at the head, with a backlog that fills the store, and one new pull request
// When: room comes free again
// Then: the head has moved on, so the pull request is read first
#[tokio::test(start_paused = true)]
async fn backlogged_head_does_not_starve_later_targets() {
    let mut core = Core::new("");
    for _ in 0..3 {
        core.round().await;
    }
    assert_eq!(core.token("app"), ["3 0"]);
    core.github.add(ISSUES, 1..=300);
    core.github.add(PULLS, [900]);
    core.round().await;
    assert_eq!(core.pending(), 100);
    assert!(
        !core
            .notices()
            .contains(&"900 pull_request pending".to_owned())
    );
    core.sql()
        .execute("UPDATE github_notices SET state = 'obsolete'", [])
        .unwrap();

    core.round().await;

    let first = core.rows(
        "SELECT CAST(number AS TEXT) FROM github_notices WHERE state = 'pending' \
         ORDER BY seq LIMIT 1",
    );
    assert_eq!(first, ["900"]);
}

// Given: a full store
// When: rounds run
// Then: nothing is fetched, the token moves and the head stays
#[tokio::test(start_paused = true)]
async fn zero_room_round_moves_token_keeps_rotation() {
    let mut core = Core::new("");
    core.round().await;
    core.seed(1..=100);
    let before = core.token("app");
    core.github.take();

    core.round().await;

    assert_eq!(core.github.labels(), Vec::<String>::new());
    assert_eq!(before, ["2 0"]);
    assert_eq!(core.token("app"), ["3 0"]);
}

// Given: a baseline, and one target whose answer cannot be trusted
// When: rounds run
// Then: its cursor stays, the others are read, and the failure is reported once
#[tokio::test(start_paused = true)]
async fn target_failure_keeps_its_cursor_others_continue() {
    let page = |nodes: Value, cursor: Value| {
        json!({"data": {"repository": {"issues": {
            "pageInfo": {"hasNextPage": false, "endCursor": cursor},
            "nodes": nodes,
        }}}})
        .to_string()
    };
    let node = |url: &str| json!([{"number": 2, "url": url, "createdAt": null, "author": null}]);
    let own = "https://github.com/octo/app/issues/2";
    // One more than a page asks for.
    let many: Vec<Value> = (2..=52)
        .map(|number| {
            let url = format!("https://github.com/octo/app/issues/{number}");
            json!({"number": number, "url": url, "createdAt": null, "author": null})
        })
        .collect();
    for (name, output) in [
        (
            "errors",
            exit(0, "{\"data\":{},\"errors\":[{\"message\":\"x\"}]}", ""),
        ),
        (
            "renamed",
            exit(
                0,
                &page(node("https://github.com/octo/new/issues/2"), "c9".into()),
                "",
            ),
        ),
        ("no cursor", exit(0, &page(node(own), Value::Null), "")),
        ("same cursor", exit(0, &page(node(own), "c1".into()), "")),
        ("too many", exit(0, &page(many.into(), "c52".into()), "")),
        ("no repository", exit(0, "{\"data\":{}}", "")),
        ("exit", exit(1, "", "something else")),
    ] {
        let mut core = Core::new("");
        core.github.add(ISSUES, [1]);
        core.round().await;
        core.github.reply(ISSUES, Reply::Output(output));
        core.github.add(PULLS, [7]);

        core.round().await;
        core.round().await;

        assert_eq!(core.cursors("app")[1], "octo/app issue c1", "{name}");
        assert_eq!(core.notices(), ["7 pull_request pending"], "{name}");
        assert_eq!(
            core.diagnostics().await,
            ["github_poll_target_failed"],
            "{name}"
        );
    }
}

// Given: a `gh` that cannot be run for one target
// When: a round reaches it
// Then: the round ends there and commits what it read, with its token
#[tokio::test(start_paused = true)]
async fn gh_unavailable_ends_round_and_commits_token() {
    let mut core = Core::new("");
    core.github.reply(PULLS, Reply::Missing);

    core.round().await;

    assert_eq!(core.github.labels(), [ISSUES, PULLS]);
    assert_eq!(core.cursors("app"), ["octo/app issue -"]);
    assert_eq!(core.token("app"), ["1 1"]);
    assert_eq!(core.diagnostics().await, ["github_gh_unavailable"]);
}

// Given: two bindings, and an answer that says the account is at its reserve
// When: the first binding's round reads it
// Then: no binding is polled until the reset, while a tool still gets a permit
#[tokio::test(start_paused = true)]
async fn rate_reserve_pauses_all_bindings_tools_unaffected() {
    let mut core = Core::new(second());
    core.github.remote().remaining = Some(999);
    let started = Instant::now();

    core.round().await;

    assert_eq!(core.github.labels(), [ISSUES]);
    assert!(core.gh.tool_permit().await.is_some());
    let Step::Sleep(until) = core.poller.step().await else {
        panic!("paused")
    };
    // The reset is ten minutes ahead of the wall clock, which virtual time does not move.
    assert!(until - started > Duration::from_secs(590));
    assert_eq!(core.github.labels(), Vec::<String>::new());

    core.github.remote().remaining = None;
    core.round().await;
    assert!(Instant::now() >= until);
    assert_eq!(core.github.labels()[0], "octo/other issues");
}

// Given: calls that each answer after 25 seconds, and a round deadline of a minute
// When: the deadline passes during the third call
// Then: that call is dropped, its permit returns and the round commits the first two
#[tokio::test(start_paused = true)]
async fn round_deadline_drops_inflight_and_returns_permit() {
    let mut core = Core::new(EVERY_MINUTE);
    for label in [ISSUES, PULLS, DISCUSSIONS] {
        core.github.hold(label);
    }
    let github = core.github.clone();
    let release = async {
        for _ in 0..2 {
            github.arrived.notified().await;
            tokio::time::advance(Duration::from_secs(25)).await;
            github.release.notify_one();
        }
        github.arrived.notified().await;
        tokio::time::advance(Duration::from_secs(11)).await;
    };

    let (step, ()) = tokio::join!(core.poller.step(), release);

    assert_eq!(step, Step::Ran);
    assert_eq!(core.gh.free_permits(), GH_MAX_CONCURRENT);
    assert_eq!(
        core.cursors("app"),
        ["octo/app issue -", "octo/app pull_request -"]
    );
}

// Given: two bindings, the first of which polls every minute and is slow
// When: both are overdue
// Then: the one that has waited longest runs first
#[tokio::test(start_paused = true)]
async fn oldest_due_binding_first_slow_head_does_not_starve() {
    let mut core = Core::new(&format!("{EVERY_MINUTE}{}", second()));
    core.github.hold(ISSUES);
    let github = core.github.clone();
    let slow = async {
        github.arrived.notified().await;
        tokio::time::advance(Duration::from_secs(20)).await;
        github.unhold();
    };
    tokio::join!(core.poller.step(), slow);
    core.github.take();
    tokio::time::advance(Duration::from_secs(90)).await;

    core.round().await;
    let second = core.github.labels()[0].clone();
    core.round().await;
    let third = core.github.labels()[0].clone();

    assert_eq!(second, "octo/other issues");
    assert!(third.starts_with("octo/app "), "{third}");
}

// Given: a binding of three repositories
// When: a round makes its calls
// Then: each is the only one in flight
#[tokio::test(start_paused = true)]
async fn polling_holds_at_most_one_permit() {
    let mut core = Core::new("");
    let labels = [ISSUES, PULLS, DISCUSSIONS];
    for label in labels {
        core.github.hold(label);
    }
    let github = core.github.clone();
    let gh = core.gh.clone();
    let observe = async {
        for _ in labels {
            github.arrived.notified().await;
            assert_eq!(gh.free_permits(), GH_MAX_CONCURRENT - 1);
            github.release.notify_one();
        }
    };

    tokio::join!(core.poller.step(), observe);

    assert_eq!(core.gh.free_permits(), GH_MAX_CONCURRENT);
}

// Given: no binding to poll
// When: the virtual time is moved to each deadline of the loop in turn, then it is nudged
// Then: it observes once a minute, never before, and once for the nudge
#[tokio::test(start_paused = true)]
async fn idle_loop_waits_without_spinning() {
    // Timers have millisecond ticks, so a deadline is passed by one.
    const TICK: Duration = Duration::from_millis(1);
    let core = Core::new("");
    core.harness.write_config("version = 3\n");
    let observations = &core.host.hooks.observations;
    let before = observations.load(Ordering::SeqCst);
    let made = || observations.load(Ordering::SeqCst) - before;
    let (sleeping, mut slept) = mpsc::unbounded_channel();
    let mut poller = core.poller;
    poller.sleeping = Some(sleeping);
    let start = Instant::now();
    let task = tokio::spawn(poller.run());

    let mut until = slept.recv().await.unwrap();
    assert_eq!((made(), until), (1, start + IDLE_WAIT));
    for observed in 2..=10 {
        tokio::time::advance(until - Instant::now() - TICK).await;
        assert_eq!(made(), observed - 1);
        tokio::time::advance(TICK * 2).await;
        let next = slept.recv().await.unwrap();
        assert_eq!(Instant::now(), until + TICK);
        assert_eq!((made(), next), (observed, Instant::now() + IDLE_WAIT));
        until = next;
    }

    let now = Instant::now();
    core.host.wake.notify_one();
    let next = slept.recv().await.unwrap();
    assert_eq!(Instant::now(), now, "the nudge did not wait for a timer");
    assert_eq!((made(), next), (11, now + IDLE_WAIT));
    task.abort();
    assert!(core.github.labels().is_empty());
}

// Given: a started poll task
// When: it is started again
// Then: no second task is made until the first is stopped
#[tokio::test]
async fn starting_twice_keeps_one_poll_task() {
    let core = Core::new("");

    assert!(host::start_poller(&core.host, core.gh.clone()));
    assert!(!host::start_poller(&core.host, core.gh.clone()));

    host::stop_poller(&core.host).await;
    assert!(host::start_poller(&core.host, core.gh.clone()));
    host::stop_poller(&core.host).await;
}

// Given: a poll task with a call in flight
// When: it is stopped
// Then: the call is dropped and nothing of its round is committed
#[tokio::test]
async fn stop_poller_drops_child_and_commits_nothing() {
    let core = Core::new("");
    core.github.hold(PULLS);
    host::start_poller(&core.host, core.gh.clone());
    core.github.arrived.notified().await;

    host::stop_poller(&core.host).await;

    assert_eq!(core.gh.free_permits(), GH_MAX_CONCURRENT);
    assert_eq!(core.cursors("app"), Vec::<String>::new());
    assert_eq!(core.token("app"), Vec::<String>::new());
}

// Given: a viewer answer that cannot be used
// When: a round of a binding that names `@me` asks for it
// Then: no page is fetched, the viewer and every cursor stay, and only the token moves
#[tokio::test(start_paused = true)]
async fn viewer_query_partial_error_or_bad_login_fetches_no_pages() {
    let viewer = |login: Value| json!({"data": {"viewer": {"login": login}}}).to_string();
    let errors = "{\"data\":{\"viewer\":{\"login\":\"other\"}},\"errors\":[{\"message\":\"x\"}]}";
    let truncated = ProcessOutput {
        stdout_truncated: true,
        ..exit(0, &viewer("other".into()), "")
    };
    for (name, output) in [
        ("errors", exit(0, errors, "")),
        ("missing", exit(0, &viewer(Value::Null), "")),
        ("invalid", exit(0, &viewer("a/b".into()), "")),
        ("invalid response", truncated),
        ("rate text", exit(1, errors, "API rate limit exceeded")),
    ] {
        let mut core = Core::new(ME_BLOCKED);
        core.round().await;
        let (login, epoch, _) = core.host.viewer().unwrap();
        let (cursors, token) = (core.cursors("app"), core.token("app"));
        assert_eq!((login.as_str(), token[0].as_str()), ("me", "1 1"));
        core.github.take();
        core.github.reply("viewer", Reply::Output(output));

        core.round().await;

        assert_eq!(core.github.labels(), ["viewer"], "{name}");
        let (after, same, _) = core.host.viewer().unwrap();
        assert_eq!((after.as_str(), same), ("me", epoch), "{name}");
        assert_eq!(core.cursors("app"), cursors, "{name}");
        assert_eq!(core.token("app"), ["2 1"], "{name}");
        assert_eq!(
            core.diagnostics().await,
            ["github_poll_target_failed"],
            "{name}"
        );
    }
}

// Given: a full binding that names `@me`, and another binding that is due
// When: the full binding's viewer answer says the account is at its reserve
// Then: the viewer is taken, no page is fetched and no binding is polled until the reset
#[tokio::test(start_paused = true)]
async fn viewer_only_round_reaching_reserve_pauses_all_polling() {
    let mut core = Core::new(&format!("{ME_IGNORED}{}", second()));
    core.host.observe().unwrap();
    core.seed(1..=100);
    core.github.remote().remaining = Some(999);

    core.round().await;

    assert_eq!(core.github.labels(), ["viewer"]);
    assert_eq!(core.host.viewer().unwrap().0, "me");
    let Step::Sleep(until) = core.poller.step().await else {
        panic!("paused")
    };
    assert!(until > Instant::now() + Duration::from_secs(500));
    assert!(core.gh.tool_permit().await.is_some());
    assert_eq!(core.github.labels(), Vec::<String>::new());
    assert_eq!(core.token("other"), Vec::<String>::new());
}

// Given: a full store left by an earlier process, whose lists name `@me`
// When: this process, whose `gh` is another account, runs a round
// Then: nothing is claimed before that round and notices are delivered after it
#[tokio::test]
async fn restart_full_and_new_account_resolves_viewer_and_progresses() {
    for damaged in [false, true] {
        let mut core = Core::new(ME_IGNORED);
        let (run, _) = core.waiting_intake().await;
        core.seed(1..=100);
        if damaged {
            core.sql()
                .execute_batch(
                    "PRAGMA ignore_check_constraints = ON; \
                     UPDATE github_poll_state SET round_seq = 'damaged'",
                )
                .unwrap();
        }
        core.github.remote().viewer = "newaccount".into();
        // A claim would count the damaged token as spent, so it is left for the round.
        if !damaged {
            assert_eq!(
                core.drive().await,
                GithubDeliveryOutcome::Held(GithubHold::ViewerUnknown)
            );
        }

        assert_eq!(core.poller.step().await, Step::Ran);
        assert_eq!(core.github.labels(), ["viewer"], "damaged={damaged}");
        assert_eq!(core.host.viewer().unwrap().0, "newaccount");

        let (outcome, sent) = core.deliver(run).await;
        assert_eq!(
            outcome,
            GithubDeliveryOutcome::Delivered {
                notices: 20,
                inbox: 0
            },
            "damaged={damaged}"
        );
        assert_eq!(*sent.last().unwrap(), core.notice_message(1..=20));
        assert_eq!(core.pending(), 80);
    }
}

// Given: a claim made while `@me` stood for one account
// When: a round resolves another account before the adoption
// Then: the adoption refuses
#[tokio::test]
async fn viewer_change_between_claim_and_adoption_nacks() {
    let mut core = Core::new(ME_IGNORED);
    assert_eq!(core.poller.step().await, Step::Ran);
    let (run, first) = core.intake().await;
    let sent = first.wire();
    core.seed([7]);
    let drive = core.claimed(run).await;

    core.github.remote().viewer = "other".into();
    // Another poller of the same host, due at once.
    let mut poller = Poller::new(core.host.clone(), core.gh.clone());
    assert_eq!(poller.step().await, Step::Ran);
    assert_eq!(core.host.viewer().unwrap().0, "other");
    first.answer(Answer::Read);

    assert_eq!(
        drive.await.unwrap(),
        GithubDeliveryOutcome::Nacked(GithubNack::Stale)
    );
    let next = core.request().await;
    assert_eq!(next.wire().len(), sent.len() + 2);
    assert_eq!(core.pending(), 1);
}

/// The host's sink, with one action run between its answer and the caller's use of it.
struct Between {
    inner: GithubDeliverySinkImpl,
    then: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl GithubDeliverySink for Between {
    fn view(&self, thread: &str) -> Option<GithubDeliveryView> {
        let view = self.inner.view(thread);
        let then = self.then.lock().unwrap().take();
        if let Some(then) = then {
            then();
        }
        view
    }
}

// Given: a view read while `@me` stood for one account
// When: a real round resolves another one before the claim's transaction
// Then: the claim is stale, no slot is used, and the next one goes by the new account
#[tokio::test]
async fn viewer_change_between_view_and_claim_txn_is_stale() {
    let mut core = Core::new(ME_IGNORED);
    assert_eq!(core.poller.step().await, Step::Ran);
    let sink = Arc::new(Between {
        inner: GithubDeliverySinkImpl {
            host: core.host.clone(),
        },
        then: Mutex::new(None),
    });
    core.harness.runtime.declare_github_delivery(sink.clone());
    let run = run_of(&core.harness.send_text(T, "s1").unwrap());
    core.request().await.answer(Answer::Text);
    core.harness.waiting(run).await;
    core.seed([7]);

    core.github.remote().viewer = "other".into();
    // Another poller of the same host, due at once.
    let mut poller = Poller::new(core.host.clone(), core.gh.clone());
    let runtime = tokio::runtime::Handle::current();
    *sink.then.lock().unwrap() = Some(Box::new(move || {
        assert_eq!(runtime.block_on(poller.step()), Step::Ran);
    }));

    assert_eq!(
        core.drive().await,
        GithubDeliveryOutcome::Held(GithubHold::Stale)
    );
    assert_eq!(core.host.viewer().unwrap().0, "other");
    assert!(
        core.rows("SELECT claim_id FROM github_wake_slots")
            .is_empty()
    );
    assert_eq!(core.notices(), ["7 issue pending"]);

    let (outcome, _) = core.deliver(run).await;
    assert_eq!(
        outcome,
        GithubDeliveryOutcome::Delivered {
            notices: 1,
            inbox: 0
        }
    );
}

// Given: a claimed delivery
// When: the file is edited by hand, or lost, before the adoption
// Then: the adoption's own observation refuses it
#[tokio::test]
async fn adoption_own_observation_refuses_hand_edit_since_claim() {
    for change in ["blocked", "ignored", "repository", "lost"] {
        let mut core = Core::new("");
        let (run, first) = core.intake().await;
        let sent = first.wire();
        core.seed([7]);
        let drive = core.claimed(run).await;
        match change {
            "blocked" => core.edit("blocked = [\"alice\"]\n"),
            "ignored" => core.edit("ignore = [\"alice\"]\n"),
            "repository" => {
                let text = core
                    .harness
                    .enabled_github(T)
                    .replace("octo/app", "octo/new");
                core.harness.write_config(&text);
            }
            _ => std::fs::remove_file(core.harness.main_file()).unwrap(),
        }
        first.answer(Answer::Read);

        assert_eq!(
            drive.await.unwrap(),
            GithubDeliveryOutcome::Nacked(GithubNack::Stale),
            "{change}"
        );
        let next = core.request().await;
        assert_eq!(next.wire().len(), sent.len() + 2, "{change}");
        assert!(
            core.rows("SELECT receipt_prompt_id FROM github_notices WHERE state = 'adopted'")
                .is_empty()
        );
    }
}

// Given: a claim of a notice of one repository
// When: that repository is removed and added again before the adoption
// Then: the adoption refuses and the old notice never returns
#[tokio::test]
async fn repo_removed_and_readded_during_claim_old_notice_never_returns() {
    let mut core = Core::new("");
    let (run, first) = core.intake().await;
    core.seed([7]);
    let drive = core.claimed(run).await;
    let both = core.harness.enabled_github(T);
    core.harness
        .write_config(&both.replace("octo/app", "octo/new"));
    core.host.observe().unwrap();
    core.harness.write_config(&both);
    core.host.observe().unwrap();
    first.answer(Answer::Read);

    assert_eq!(
        drive.await.unwrap(),
        GithubDeliveryOutcome::Nacked(GithubNack::Stale)
    );
    assert_eq!(core.notices(), Vec::<String>::new());
}

// Given: a round with a call in flight
// When: the binding is removed and added back identically, or its thread is deleted
// Then: the round commits nothing at all
#[tokio::test(start_paused = true)]
async fn removal_and_identical_readd_during_round_commit_nothing() {
    for deleted in [false, true] {
        let mut core = Core::new("");
        core.github.hold(PULLS);
        let github = core.github.clone();
        let harness = &core.harness;
        let host = core.host.clone();
        let meanwhile = async {
            github.arrived.notified().await;
            if deleted {
                harness
                    .database()
                    .execute(
                        "INSERT INTO thread_tombstones(thread_id, family_key, deleted_at_ns) \
                         VALUES (?1, 'f', 1)",
                        [T],
                    )
                    .unwrap();
            } else {
                let file = harness.enabled_github(T);
                harness.write_config("version = 3\n");
                host.observe().unwrap();
                harness.write_config(&file);
                host.observe().unwrap();
            }
            github.unhold();
        };

        tokio::join!(core.poller.step(), meanwhile);

        assert_eq!(
            core.cursors("app"),
            Vec::<String>::new(),
            "deleted={deleted}"
        );
        assert_eq!(core.token("app"), Vec::<String>::new(), "deleted={deleted}");
    }
}

// Given: a baseline and pending notices
// When: the file cannot be observed, or the binding is switched off and on again
// Then: nothing is polled or dropped, and polling resumes from the cursor
#[tokio::test(start_paused = true)]
async fn off_keeps_pending_and_on_resumes_from_cursor() {
    for off in [
        Some(
            "version = 3\n[github.bindings.app]\nenabled = false\nproject_root = \"/work/app\"\nintake_thread = \"thread-github\"\nrepos = [\"octo/app\"]\n",
        ),
        None,
    ] {
        let mut core = Core::new("");
        core.github.add(ISSUES, [1]);
        core.round().await;
        core.github.add(ISSUES, [2]);
        core.round().await;
        core.round().await;
        core.round().await;
        let on = std::fs::read_to_string(core.harness.main_file()).unwrap();
        let cursors = core.cursors("app");
        assert_eq!(core.notices(), ["2 issue pending"]);
        match off {
            // The switched-off binding keeps its identity.
            Some(_) => core
                .harness
                .write_config(&on.replace("enabled = true", "enabled = false")),
            None => std::fs::remove_file(core.harness.main_file()).unwrap(),
        }
        core.github.take();
        tokio::time::advance(Duration::from_secs(900)).await;

        assert!(matches!(core.poller.step().await, Step::Sleep(_)));

        assert_eq!(core.github.labels(), Vec::<String>::new());
        assert_eq!(core.cursors("app"), cursors);
        assert_eq!(core.notices(), ["2 issue pending"]);

        core.harness.write_config(&on);
        core.github.add(ISSUES, [3]);
        core.round().await;
        assert!(
            core.github
                .take()
                .iter()
                .any(|asked| { asked.label == ISSUES && asked.after.as_deref() == Some("c2") })
        );
        assert_eq!(core.notices(), ["2 issue pending", "3 issue pending"]);
    }
}

// Given: a waiting intake and a baseline
// When: 25 new issues are polled, with lane delivery bound
// Then: the round's own schedule delivers 20 as one tail append, the round is then spent,
//       and the next round delivers the rest
#[tokio::test]
async fn poll_to_waiting_intake_round_trip() {
    let mut core = Core::new("");
    assert_eq!(core.poller.step().await, Step::Ran);
    let (run, sent) = core.waiting_intake().await;
    assert!(
        core.harness
            .host
            .service_mut()
            .bind_lane_delivery()
            .is_some()
    );
    core.github.add(ISSUES, 1..=25);
    // A new poller is due at once.
    core.poller = Poller::new(core.host.clone(), core.gh.clone());

    assert_eq!(core.poller.step().await, Step::Ran);
    let next = core.request().await;
    let wire = next.wire();
    assert_eq!(wire.len(), sent.len() + 2, "{wire:?}");
    assert_eq!(wire[..sent.len()], sent[..]);
    assert_eq!(wire[sent.len() + 1], core.notice_message(1..=20));
    next.answer(Answer::Text);
    core.harness.waiting(run).await;

    assert_eq!(
        core.drive().await,
        GithubDeliveryOutcome::Held(GithubHold::RoundSpent)
    );
    assert_eq!(core.pending(), 5);

    core.poller = Poller::new(core.host.clone(), core.gh.clone());
    assert_eq!(core.poller.step().await, Step::Ran);
    let last = core.request().await;
    assert_eq!(last.wire()[..wire.len()], wire[..]);
    assert_eq!(*last.wire().last().unwrap(), core.notice_message(21..=25));
    assert_eq!(core.pending(), 0);
}
