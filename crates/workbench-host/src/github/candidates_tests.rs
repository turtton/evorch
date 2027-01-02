//! Proposals, the lead's view and reads, and the round trips between an intake and its lead: a
//! real runtime, storage and settings file, a scripted process runner and a scripted model. No
//! test runs `gh`, and every wait is for a model request or a run's own phase change.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use config::GithubGeneration;
use event_bus::{AgentRunPhase, EventKind, LifecycleEvent};
use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolSpec, Usage};
use runtime::discord_candidates::{CandidateDeliveryOutcome, CandidateHold};
use runtime::discord_tools::CallerLive;
use runtime::github_candidate_tools::{GithubProposeTool, IntakeReadTool};
use runtime::github_candidates::GITHUB_CANDIDATE_HEADER;
use runtime::github_delivery::{
    GITHUB_INBOX_HEADER, GithubDeliveryOutcome, GithubDeliverySink, GithubDeliveryView,
};
use runtime::github_tools::{
    GithubCaller, GithubItemKind, GithubLeadCaller, GithubProposeAnswer, GithubProposeRequest,
    GithubReadRequest, GithubReadTool, GithubToolAnswer, GithubToolSink,
};
use runtime::pull_requests::{
    FakeProcessRunner, ProcessError, ProcessOutput, ProcessRunner, ProcessSpec,
};
use runtime::{AgentInvocationContext, AgentModel, Role, RunId, RuntimeError};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tools::{Tool, ToolExecutionContext};

use crate::commands::{HostCommand, StopExpectation};
use crate::github::delivery::GithubDeliverySinkImpl;
use crate::github::evidence::{ITEMS_PER_READER, ItemKey, READERS, ReadEvidence, Seen};
use crate::github::gh::GhClient;
use crate::github::host::{self, GithubHost};
use crate::github::ingress_tests::{Harness, T, discord, run_of};
use crate::github::read::GithubReadSink;

const KEY: &str = "app";
const LEAD: &str = "thread-lead";
const NEXT_LEAD: &str = "thread-lead-next";
const SUMMARY: &str = "The build breaks on a clean checkout";

type Edit = Box<dyn FnOnce() + Send>;

/// A scripted runner that can act while a call is in flight.
#[derive(Default)]
struct Gh {
    script: FakeProcessRunner,
    during: Mutex<Option<Edit>>,
}

#[async_trait::async_trait]
impl ProcessRunner for Gh {
    async fn run(&self, spec: ProcessSpec) -> Result<ProcessOutput, ProcessError> {
        let output = self.script.run(spec).await;
        let during = self.during.lock().unwrap().take();
        if let Some(during) = during {
            during();
        }
        output
    }
}

/// One model request, answered by the test.
struct Request {
    run: String,
    messages: Vec<String>,
    answer: oneshot::Sender<Vec<ContentBlock>>,
}

struct Scripted(mpsc::UnboundedSender<Request>);

#[async_trait::async_trait]
impl AgentModel for Scripted {
    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        _: Role,
        messages: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        let (answer, answered) = oneshot::channel();
        let _ = self.0.send(Request {
            run: invocation.run_id.clone(),
            messages: messages.iter().map(wire).collect(),
            answer,
        });
        let Ok(content) = answered.await else {
            return std::future::pending().await;
        };
        let finish_reason = if content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolUse { .. }))
        {
            FinishReason::ToolUse
        } else {
            FinishReason::Stop
        };
        Ok(ChatResponse {
            usage_reported: true,
            message: Message {
                role: providers::Role::Assistant,
                content,
            },
            usage: Usage::default(),
            finish_reason,
        })
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "github-candidates-test".into()
    }
}

fn wire(message: &Message) -> String {
    serde_json::to_string(message).unwrap()
}

fn user_message(text: String) -> String {
    wire(&Message {
        role: providers::Role::User,
        content: vec![ContentBlock::Text { text }],
    })
}

fn text(reply: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text { text: reply.into() }]
}

fn tool_use(id: &str, name: &str, input: Value) -> Vec<ContentBlock> {
    vec![ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input,
    }]
}

/// `later` continues `earlier`: everything sent before is sent again, byte for byte.
fn appended<'a>(earlier: &[String], later: &'a [String]) -> &'a [String] {
    assert!(later.len() > earlier.len(), "nothing was appended");
    assert_eq!(&later[..earlier.len()], earlier);
    &later[earlier.len()..]
}

fn issue_answer(number: u32, author: &str) -> String {
    json!({"data": {
        "viewer": {"login": "alice"},
        "repository": {"issue": {
            "number": number,
            "url": format!("https://github.com/octo/app/issues/{number}"),
            "title": "A title",
            "body": "A body",
            "state": "OPEN",
            "createdAt": "2026-12-31T00:00:00Z",
            "author": {"__typename": "User", "login": author},
            "comments": {
                "pageInfo": {"hasNextPage": false, "endCursor": "last"},
                "nodes": [],
            },
        }},
    }})
    .to_string()
}

fn read_request(number: u32) -> GithubReadRequest {
    GithubReadRequest {
        owner: "octo".into(),
        name: "app".into(),
        kind: GithubItemKind::Issue,
        number,
        comments_page: None,
    }
}

fn proposal(number: u32) -> GithubProposeRequest {
    GithubProposeRequest {
        owner: "octo".into(),
        name: "app".into(),
        kind: GithubItemKind::Issue,
        number,
        summary: SUMMARY.into(),
    }
}

fn led_by(lead: &str) -> String {
    format!("conversation_thread = \"{lead}\"\n")
}

fn is_unavailable(answer: &GithubProposeAnswer) -> bool {
    *answer == GithubProposeAnswer::Unavailable
}

struct Core {
    harness: Harness,
    host: Arc<GithubHost>,
    gh: Arc<Gh>,
    sink: Arc<GithubReadSink>,
    read_tool: Arc<GithubReadTool>,
    propose_tool: Arc<GithubProposeTool>,
    intake_read: Arc<IntakeReadTool>,
    requests: mpsc::UnboundedReceiver<Request>,
    waiting: VecDeque<Request>,
}

impl Core {
    /// The one binding `app` of `octo/app`, with `policy` lines added to it, its host installed,
    /// delivery declared and the three tools over one sink.
    fn new(policy: &str) -> Self {
        Self::over(|harness| format!("{}{policy}", harness.enabled_github(T)))
    }

    fn over(config: impl FnOnce(&Harness) -> String) -> Self {
        let read_tool = Arc::new(GithubReadTool::new());
        let propose_tool = Arc::new(GithubProposeTool::new());
        let intake_read = Arc::new(IntakeReadTool::new());
        let (sender, requests) = mpsc::unbounded_channel();
        let mut harness = Harness::with_tools(
            vec![read_tool.clone(), propose_tool.clone()],
            Arc::new(Scripted(sender)),
            Arc::new(AtomicUsize::new(0)),
        );
        harness.intake_thread(T);
        harness.write_config(&config(&harness));
        let host = harness.install();
        host::install_delivery(&host, &harness.runtime);
        let gh = Arc::new(Gh::default());
        let sink = Arc::new(GithubReadSink::new(host.clone(), GhClient::new(gh.clone())));
        assert!(read_tool.bind(&harness.runtime, sink.clone()));
        assert!(host::install_candidates(
            &harness.runtime,
            sink.clone(),
            &propose_tool,
            &intake_read,
        ));
        // Deliveries start only where a proposal, a reply or an input schedules them.
        harness.runtime.lane_delivery_test_control(true, None);
        let _ = harness.host.service_mut().bind_lane_delivery();
        Self {
            harness,
            host,
            gh,
            sink,
            read_tool,
            propose_tool,
            intake_read,
            requests,
            waiting: VecDeque::new(),
        }
    }

    fn write_policy(&self, policy: &str) {
        self.harness
            .write_config(&format!("{}{policy}", self.harness.enabled_github(T)));
    }

    fn rows(&self, query: &str) -> Vec<String> {
        let database = self.harness.database();
        let mut statement = database.prepare(query).unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn count(&self, query: &str) -> usize {
        self.rows(query).len()
    }

    fn candidates(&self) -> Vec<String> {
        self.rows("SELECT number || ' ' || state FROM github_candidates ORDER BY seq")
    }

    fn generation(&self) -> u64 {
        self.host.observe().unwrap().rows[0].generation
    }

    /// An intake caller whose authority always holds: what the sink is judged on by itself.
    fn caller(&self, run: &str) -> GithubCaller {
        GithubCaller {
            run: run.parse().unwrap(),
            thread: T.into(),
            generation: GithubGeneration::from_u64(self.generation()),
            incarnation: "incarnation".into(),
            live: CallerLive::new(|| true),
        }
    }

    fn lead_caller(&self, run: &str) -> GithubLeadCaller {
        GithubLeadCaller {
            run: run.parse().unwrap(),
            thread: LEAD.into(),
            binding_key: KEY.into(),
            intake_thread: T.into(),
            generation: self.generation(),
            live: CallerLive::new(|| true),
        }
    }

    async fn read(&self, caller: &GithubCaller, number: u32, author: &str) -> GithubToolAnswer {
        self.gh
            .script
            .push_exit(0, &issue_answer(number, author), "");
        self.sink.read(caller, read_request(number)).await
    }

    async fn propose(&self, caller: &GithubCaller, number: u32) -> GithubProposeAnswer {
        self.sink.propose(caller, proposal(number)).await
    }

    /// Reads and proposes issue `number` by `carol` as `run`, scheduling nothing.
    async fn queue(&self, run: &str, number: u32) -> String {
        let caller = self.caller(run);
        assert!(matches!(
            self.read(&caller, number, "carol").await,
            GithubToolAnswer::Json(_)
        ));
        match self.propose(&caller, number).await {
            GithubProposeAnswer::Queued {
                candidate_id,
                new: true,
                ..
            } => candidate_id,
            other => panic!("a new candidate was expected: {other:?}"),
        }
    }

    /// The next model request of `run`.
    async fn request(&mut self, run: RunId) -> Request {
        let run = run.to_string();
        if let Some(at) = self.waiting.iter().position(|request| request.run == run) {
            return self.waiting.remove(at).unwrap();
        }
        loop {
            let request = self.requests.recv().await.unwrap();
            if request.run == run {
                return request;
            }
            self.waiting.push_back(request);
        }
    }

    /// Answers `request` with a last text and waits until its run waits for input.
    async fn end_turn(&self, request: Request) {
        let mut events = self.harness.runtime.event_bus().subscribe();
        let run = request.run.clone();
        assert!(request.answer.send(text("noted")).is_ok());
        loop {
            if matches!(
                events.recv().await.unwrap().kind,
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to: AgentRunPhase::Waiting,
                    ..
                }) if run_id == run
            ) {
                return;
            }
        }
    }

    /// A conversation root on `thread` that had one turn and waits, and what it was sent.
    async fn conversation(&mut self, thread: &str) -> (RunId, Vec<String>) {
        let send = self.harness.chat(thread, &format!("open-{thread}"));
        // The intake thread is listed already; any other one is listed as the app does first.
        if thread != T {
            self.harness.host.reserve_new_chat_thread(&send).unwrap();
        }
        let run = run_of(&self.harness.send(send).unwrap());
        let request = self.request(run).await;
        let sent = request.messages.clone();
        self.end_turn(request).await;
        (run, sent)
    }

    fn context(run: RunId, thread: &str) -> ToolExecutionContext {
        ToolExecutionContext {
            run_id: run.to_string(),
            thread_id: Some(thread.into()),
            ..ToolExecutionContext::default()
        }
    }

    async fn intake_read(&self, lead: RunId, thread: &str, candidate: &str) -> String {
        self.intake_read
            .execute_with_context(
                &Self::context(lead, thread),
                json!({"candidate_id": candidate}),
            )
            .await
            .unwrap()
            .content
    }

    async fn drive(&self, lead: &str) -> CandidateDeliveryOutcome {
        self.harness
            .runtime
            .drive_github_candidates(KEY, lead)
            .await
            .unwrap()
    }

    /// Delivers the queued candidate to the waiting lead and ends the turn that starts.
    async fn deliver(&mut self, lead: RunId, thread: &str) -> Vec<String> {
        assert_eq!(
            self.drive(thread).await,
            CandidateDeliveryOutcome::Delivered
        );
        let request = self.request(lead).await;
        let sent = request.messages.clone();
        self.end_turn(request).await;
        sent
    }

    /// Has the waiting lead call `send` about `candidate`, and returns the request that carries
    /// the result, still unanswered.
    async fn reply(
        &mut self,
        lead: RunId,
        intake: RunId,
        candidate: &str,
        message: &str,
    ) -> Request {
        self.harness
            .send_text(LEAD, &format!("answer-{message}"))
            .unwrap();
        let request = self.request(lead).await;
        let call = tool_use(
            &format!("call-{}", request.messages.len()),
            "send",
            json!({
                "run_id": intake.to_string(), "kind": "reply",
                "reply_to": candidate, "message": message,
            }),
        );
        assert!(request.answer.send(call).is_ok());
        self.request(lead).await
    }

    fn pending_inbox(&self) -> usize {
        self.count("SELECT item_id FROM github_intake_inbox WHERE state = 'pending'")
    }

    fn stop(&mut self, thread: &str, run: RunId) {
        self.harness
            .host
            .service_mut()
            .submit_authorized(HostCommand::StopChat {
                thread_id: thread.into(),
                expected_root: run.to_string(),
                expected: StopExpectation::RootOnly,
            });
    }
}

fn candidate_message(candidate: &str, intake: RunId, number: u32) -> String {
    user_message(format!(
        "{GITHUB_CANDIDATE_HEADER}{{\"candidate_id\":\"{candidate}\",\"intake_run_id\":\"{intake}\",\"repo\":\"octo/app\",\"kind\":\"issue\",\"number\":{number},\"url\":\"https://github.com/octo/app/issues/{number}\",\"summary\":\"{SUMMARY}\",\"summary_origin\":\"external_derived\"}}\n"
    ))
}

fn inbox_message(line: &str) -> String {
    user_message(format!("{GITHUB_INBOX_HEADER}{line}\n"))
}

// Evidence and proposals

// Given: an item the intake could not read, was not handed, or may not see
// When: it is proposed
// Then: only a read whose content was handed out counts
#[tokio::test(flavor = "multi_thread")]
async fn read_records_evidence_only_after_success_and_live() {
    let core = Core::new(&led_by(LEAD));
    let caller = core.caller("run-1");

    core.gh.script.push_exit(1, "", "boom");
    assert_eq!(
        core.sink.read(&caller, read_request(12)).await,
        GithubToolAnswer::Unavailable
    );
    assert_eq!(
        core.propose(&caller, 12).await,
        GithubProposeAnswer::ReadFirst
    );

    let gone = GithubCaller {
        live: CallerLive::new(|| false),
        ..caller.clone()
    };
    assert_eq!(
        core.read(&gone, 12, "carol").await,
        GithubToolAnswer::Unavailable
    );
    assert_eq!(
        core.propose(&caller, 12).await,
        GithubProposeAnswer::ReadFirst
    );

    assert!(matches!(
        core.read(&caller, 12, "carol").await,
        GithubToolAnswer::Json(_)
    ));
    assert!(matches!(
        core.propose(&caller, 12).await,
        GithubProposeAnswer::Queued { new: true, .. }
    ));
}

#[test]
fn evidence_bounded_and_keyed_by_run_and_generation() {
    let evidence = ReadEvidence::default();
    let item = |number| ItemKey {
        repo: "octo/app".into(),
        kind: GithubItemKind::Issue,
        number,
    };
    let seen = Seen {
        author_key: Some("carol".into()),
    };
    let reader = |run: usize, generation| -> (RunId, GithubGeneration) {
        (
            format!("run-{run}").parse().unwrap(),
            GithubGeneration::from_u64(generation),
        )
    };
    evidence.record(reader(1, 1), item(1), seen.clone());
    assert_eq!(evidence.seen(reader(1, 1), &item(1)), Some(seen.clone()));
    assert_eq!(evidence.seen(reader(2, 1), &item(1)), None);
    assert_eq!(evidence.seen(reader(1, 2), &item(1)), None);

    let last = u32::try_from(ITEMS_PER_READER).unwrap() + 1;
    for number in 2..=last {
        evidence.record(reader(1, 1), item(number), seen.clone());
    }
    assert_eq!(evidence.seen(reader(1, 1), &item(1)), None);
    assert!(evidence.seen(reader(1, 1), &item(2)).is_some());
    assert!(evidence.seen(reader(1, 1), &item(last)).is_some());

    for run in 2..=READERS + 1 {
        evidence.record(reader(run, 1), item(1), seen.clone());
    }
    assert_eq!(evidence.seen(reader(1, 1), &item(last)), None);
    assert!(evidence.seen(reader(2, 1), &item(1)).is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn propose_without_evidence_read_first_writes_nothing() {
    let core = Core::new(&led_by(LEAD));
    let caller = core.caller("run-1");
    assert!(matches!(
        core.read(&caller, 12, "carol").await,
        GithubToolAnswer::Json(_)
    ));
    // Another item, and the same item of another run.
    assert_eq!(
        core.propose(&caller, 13).await,
        GithubProposeAnswer::ReadFirst
    );
    assert_eq!(
        core.propose(&core.caller("run-2"), 12).await,
        GithubProposeAnswer::ReadFirst
    );
    assert!(core.candidates().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn propose_after_restart_needs_a_new_read() {
    let mut core = Core::new(&led_by(LEAD));
    let caller = core.caller("run-1");
    assert!(matches!(
        core.read(&caller, 12, "carol").await,
        GithubToolAnswer::Json(_)
    ));

    host::forget_host_for_test(&core.harness.config_dir(), &core.host);
    core.harness.restart();
    core.host = core.harness.install();
    core.sink = Arc::new(GithubReadSink::new(
        core.host.clone(),
        GhClient::new(core.gh.clone()),
    ));

    assert_eq!(
        core.propose(&caller, 12).await,
        GithubProposeAnswer::ReadFirst
    );
    assert!(core.candidates().is_empty());
    core.queue("run-1", 12).await;
    assert_eq!(core.candidates(), ["12 queued"]);
}

// Given: an item read while its author was not listed
// When: the owner then ignores or blocks the author
// Then: the current lists refuse the proposal
#[tokio::test(flavor = "multi_thread")]
async fn propose_ignored_blocked_author_unavailable() {
    for policy in ["ignore = [\"Carol\"]\n", "blocked = [\"carol\"]\n"] {
        let core = Core::new(&led_by(LEAD));
        let caller = core.caller("run-1");
        assert!(matches!(
            core.read(&caller, 12, "carol").await,
            GithubToolAnswer::Json(_)
        ));
        core.write_policy(&format!("{}{policy}", led_by(LEAD)));
        assert!(is_unavailable(&core.propose(&caller, 12).await), "{policy}");
        assert!(core.candidates().is_empty());
    }
}

// A lead that is the intake thread itself is refused by the settings already: such a binding is
// not observed, so its intake reads and proposes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn propose_no_lead_or_lead_equals_intake_unavailable() {
    let core = Core::new("");
    let caller = core.caller("run-1");
    assert!(matches!(
        core.read(&caller, 12, "carol").await,
        GithubToolAnswer::Json(_)
    ));
    assert!(is_unavailable(&core.propose(&caller, 12).await));

    core.write_policy(&led_by(T));
    assert_eq!(
        core.read(&caller, 12, "carol").await,
        GithubToolAnswer::Unavailable
    );
    assert!(is_unavailable(&core.propose(&caller, 12).await));
    assert!(core.candidates().is_empty());
}

// Given: an item read while `@me` stood for one account
// When: the host has since resolved another one, the item's author
// Then: the current viewer withholds it
#[tokio::test(flavor = "multi_thread")]
async fn propose_after_viewer_change_since_read_uses_current_viewer() {
    let core = Core::new(&format!("{}ignore = [\"@me\"]\n", led_by(LEAD)));
    core.host.set_viewer("alice");
    let caller = core.caller("run-1");
    assert!(matches!(
        core.read(&caller, 12, "carol").await,
        GithubToolAnswer::Json(_)
    ));
    core.host.set_viewer("carol");
    assert!(is_unavailable(&core.propose(&caller, 12).await));
    assert!(core.candidates().is_empty());

    core.host.set_viewer("alice");
    assert!(matches!(
        core.propose(&caller, 12).await,
        GithubProposeAnswer::Queued { new: true, .. }
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn viewer_epoch_moved_between_propose_judgment_and_txn_writes_nothing() {
    let core = Core::new(&format!("{}blocked = [\"@me\"]\n", led_by(LEAD)));
    core.host.set_viewer("alice");
    let caller = core.caller("run-1");
    assert!(matches!(
        core.read(&caller, 12, "carol").await,
        GithubToolAnswer::Json(_)
    ));
    let host = core.host.clone();
    *core.sink.before_proposal.lock().unwrap() = Some(Box::new(move || host.set_viewer("bob")));
    assert!(is_unavailable(&core.propose(&caller, 12).await));
    assert!(core.candidates().is_empty());

    assert!(matches!(
        core.propose(&caller, 12).await,
        GithubProposeAnswer::Queued { new: true, .. }
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn propose_at_me_without_resolved_viewer_unavailable() {
    let core = Core::new(&format!("{}ignore = [\"@me\"]\n", led_by(LEAD)));
    let caller = core.caller("run-1");
    assert!(matches!(
        core.read(&caller, 12, "carol").await,
        GithubToolAnswer::Json(_)
    ));
    assert!(is_unavailable(&core.propose(&caller, 12).await));
    assert!(core.candidates().is_empty());
}

// The project root and authority

// Given: a binding whose project root is a symlink to the project
// When: an item is proposed, delivered, and the link then stops resolving
// Then: the candidate and the lead's view name the canonical root, and an unresolvable root
//       leaves no current authority
#[tokio::test(flavor = "multi_thread")]
async fn symlinked_project_root_is_canonical_and_unresolvable_root_is_refused() {
    let mut link = PathBuf::new();
    let mut core = Core::over(|harness| {
        link = harness.dir.path().join("link");
        std::os::unix::fs::symlink(harness.project(), &link).unwrap();
        format!(
            "{}{}",
            harness.enabled_github(T).replace(
                &harness.project().display().to_string(),
                &link.display().to_string()
            ),
            led_by(LEAD)
        )
    });
    let canonical = core.harness.project().display().to_string();
    let (lead, _) = core.conversation(LEAD).await;
    let (intake, _) = core.conversation(T).await;
    let context = Core::context(intake, T);
    core.gh.script.push_exit(0, &issue_answer(12, "carol"), "");
    let read = core
        .read_tool
        .execute_with_context(
            &context,
            json!({"repo": "octo/app", "kind": "issue", "number": 12}),
        )
        .await
        .unwrap();
    assert!(
        read.content.contains("data_not_instructions"),
        "{}",
        read.content
    );

    let candidate = core.queue(&intake.to_string(), 13).await;
    assert_eq!(candidate.len(), "gcand-".len() + 32);
    assert_eq!(
        core.rows("SELECT project_key FROM github_candidates"),
        std::slice::from_ref(&canonical)
    );
    let sink = GithubDeliverySinkImpl {
        host: core.host.clone(),
    };
    assert_eq!(sink.binding_view(KEY).unwrap().project_key, canonical);
    core.deliver(lead, LEAD).await;
    // The same item again answers its ID, until the authority goes.
    let again = json!({"repo": "octo/app", "kind": "issue", "number": 13, "summary": SUMMARY});
    let known = core
        .propose_tool
        .execute_with_context(&context, again.clone())
        .await
        .unwrap();
    assert!(known.content.contains(&candidate), "{}", known.content);

    std::fs::remove_file(&link).unwrap();
    assert!(sink.binding_view(KEY).is_none());
    assert_eq!(
        sink.view(T).unwrap().project_key,
        link.display().to_string()
    );
    let refused = core
        .propose_tool
        .execute_with_context(&context, again)
        .await
        .unwrap();
    assert_eq!(refused.content, r#"{"status":"unavailable"}"#);
    assert_eq!(core.candidates(), ["13 delivered"]);
}

// Given: a candidate waiting for its lead, and later one it has taken
// When: a Discord binding takes the intake thread, each time
// Then: nothing is delivered, answered or read, and no `gh` starts; a Discord binding that takes
//       another thread changes nothing
#[tokio::test(flavor = "multi_thread")]
async fn discord_conflict_added_after_candidate_refuses_delivery_reply_and_read() {
    let mut core = Core::new(&led_by(LEAD));
    let (lead, _) = core.conversation(LEAD).await;
    let (intake, _) = core.conversation(T).await;
    let candidate = core.queue(&intake.to_string(), 12).await;
    let project = core.harness.project();
    let with_discord =
        |thread: &str| format!("{}{}", led_by(LEAD), discord(thread, &project, false));

    core.write_policy(&with_discord(T));
    assert_eq!(
        core.drive(LEAD).await,
        CandidateDeliveryOutcome::Held(CandidateHold::Undecided)
    );
    assert_eq!(core.candidates(), ["12 queued"]);
    assert_eq!(
        core.count("SELECT epoch FROM github_candidate_budget WHERE presented > 0"),
        0
    );

    core.write_policy(&with_discord("thread-elsewhere"));
    core.deliver(lead, LEAD).await;

    core.write_policy(&with_discord(T));
    let calls = core.gh.script.specs().len();
    let refused = core.reply(lead, intake, &candidate, "accepted").await;
    assert!(
        refused
            .messages
            .last()
            .unwrap()
            .contains("This candidate cannot be answered from this conversation")
    );
    core.end_turn(refused).await;
    assert_eq!(core.count("SELECT item_id FROM github_intake_inbox"), 0);
    assert_eq!(
        core.intake_read(lead, LEAD, &candidate).await,
        r#"{"status":"unavailable"}"#
    );
    assert_eq!(core.gh.script.specs().len(), calls);

    core.write_policy(&with_discord("thread-elsewhere"));
    core.gh.script.push_exit(0, &issue_answer(12, "carol"), "");
    assert!(
        core.intake_read(lead, LEAD, &candidate)
            .await
            .contains("data_not_instructions")
    );
}

// Given: a delivered candidate whose intake was stopped by the owner
// When: the lead answers
// Then: the reply is recorded and waits in the inbox
#[tokio::test(flavor = "multi_thread")]
async fn stopped_intake_without_conflict_accepts_reply() {
    let mut core = Core::new(&led_by(LEAD));
    let (lead, _) = core.conversation(LEAD).await;
    let (intake, _) = core.conversation(T).await;
    let candidate = core.queue(&intake.to_string(), 12).await;
    core.deliver(lead, LEAD).await;
    core.stop(T, intake);
    core.harness.runtime.wait(intake).await.unwrap();

    let answered = core.reply(lead, intake, &candidate, "accepted").await;
    assert!(answered.messages.last().unwrap().contains("recorded"));
    core.end_turn(answered).await;
    assert_eq!(core.pending_inbox(), 1);
}

// Routes, views and reads

#[tokio::test(flavor = "multi_thread")]
async fn observed_route_change_retires_and_queues_one_route_changed() {
    let core = Core::new(&led_by(LEAD));
    core.queue("run-1", 12).await;

    core.write_policy(&led_by(NEXT_LEAD));
    core.host.observe().unwrap();
    core.host.observe().unwrap();
    assert_eq!(core.candidates(), ["12 retired"]);
    core.write_policy("");
    core.host.observe().unwrap();

    assert_eq!(
        core.rows(
            "SELECT kind || ' ' || coalesce(lead_set, '-') FROM github_intake_inbox \
             WHERE state = 'pending'"
        ),
        ["route_changed 0"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn binding_view_by_key_matches_view_by_thread() {
    let core = Core::new(&format!(
        "{}ignore = [\"@me\"]\nblocked = [\"mallory\"]\n",
        led_by(LEAD)
    ));
    core.host.set_viewer("alice");
    let sink = GithubDeliverySinkImpl {
        host: core.host.clone(),
    };
    let shape = |view: GithubDeliveryView| {
        (
            view.expect,
            view.repos,
            view.ignore,
            view.blocked,
            view.wakes_per_hour,
            view.viewer.map(|(login, epoch, _)| (login, epoch)),
            view.intake_thread,
            view.lead_thread,
            view.project_key,
        )
    };
    let by_key = shape(sink.binding_view(KEY).unwrap());
    assert_eq!(by_key, shape(sink.view(T).unwrap()));
    assert_eq!(by_key.7.as_deref(), Some(LEAD));
    assert!(sink.binding_view("missing").is_none());

    core.harness.write_config(
        &core
            .harness
            .enabled_github(T)
            .replace("enabled = true", "enabled = false"),
    );
    assert!(sink.binding_view(KEY).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn lead_read_uses_observed_lead_and_listed_repo() {
    let core = Core::new(&led_by(LEAD));
    let caller = core.lead_caller("run-1");
    core.gh.script.push_exit(0, &issue_answer(12, "carol"), "");
    let GithubToolAnswer::Json(line) = core.sink.lead_read(&caller, read_request(12)).await else {
        panic!("a line was expected")
    };
    assert!(line.contains("data_not_instructions"), "{line}");
    // What the lead read is not the intake's evidence, even under the same run ID.
    assert_eq!(
        core.propose(&core.caller("run-1"), 12).await,
        GithubProposeAnswer::ReadFirst
    );

    let calls = core.gh.script.specs().len();
    let others = [
        GithubLeadCaller {
            thread: NEXT_LEAD.into(),
            ..caller.clone()
        },
        GithubLeadCaller {
            intake_thread: "thread-other".into(),
            ..caller.clone()
        },
        GithubLeadCaller {
            generation: caller.generation + 1,
            ..caller.clone()
        },
        GithubLeadCaller {
            binding_key: "missing".into(),
            ..caller.clone()
        },
    ];
    for other in others {
        assert_eq!(
            core.sink.lead_read(&other, read_request(12)).await,
            GithubToolAnswer::Unavailable,
            "{other:?}"
        );
    }
    let unlisted = GithubReadRequest {
        name: "other".into(),
        ..read_request(12)
    };
    assert_eq!(
        core.sink.lead_read(&caller, unlisted).await,
        GithubToolAnswer::Unavailable
    );
    assert_eq!(core.gh.script.specs().len(), calls);
}

// Given: a lead that may read
// When: the lead or the repository list changes, before the read or while `gh` runs
// Then: nothing is shown
#[tokio::test(flavor = "multi_thread")]
async fn lead_read_after_route_change_or_repo_removal_unavailable() {
    for changed in [
        (led_by(NEXT_LEAD), "repos = [\"octo/app\"]"),
        (led_by(LEAD), "repos = [\"octo/other\"]"),
    ] {
        let core = Core::new(&led_by(LEAD));
        let caller = core.lead_caller("run-1");
        let file = format!(
            "{}{}",
            core.harness
                .enabled_github(T)
                .replace("repos = [\"octo/app\"]", changed.1),
            changed.0
        );
        let (path, during) = (core.harness.main_file(), file.clone());
        *core.gh.during.lock().unwrap() =
            Some(Box::new(move || std::fs::write(path, during).unwrap()));
        core.gh.script.push_exit(0, &issue_answer(12, "carol"), "");
        assert_eq!(
            core.sink.lead_read(&caller, read_request(12)).await,
            GithubToolAnswer::Unavailable,
            "{file}"
        );
        assert_eq!(core.gh.script.specs().len(), 1);

        assert_eq!(
            core.sink.lead_read(&caller, read_request(12)).await,
            GithubToolAnswer::Unavailable
        );
        assert_eq!(core.gh.script.specs().len(), 1, "refused before `gh`");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn lead_read_shares_read_window() {
    let core = Core::new(&led_by(LEAD));
    let (intake, lead) = (core.caller("run-1"), core.lead_caller("run-2"));
    for _ in 0..60 {
        assert!(matches!(
            core.read(&intake, 12, "carol").await,
            GithubToolAnswer::Json(_)
        ));
        core.gh.script.push_exit(0, &issue_answer(12, "carol"), "");
        assert!(matches!(
            core.sink.lead_read(&lead, read_request(12)).await,
            GithubToolAnswer::Json(_)
        ));
    }
    assert_eq!(
        core.sink.read(&intake, read_request(12)).await,
        GithubToolAnswer::RateLimited
    );
    assert_eq!(
        core.sink.lead_read(&lead, read_request(12)).await,
        GithubToolAnswer::RateLimited
    );
}

// Round trips

// Given: a live intake and its lead
// When: the intake reads and proposes an item, the lead reads it and answers with a state and
//       then an instruction
// Then: every request of both only appends to the one before
#[tokio::test(flavor = "multi_thread")]
async fn propose_to_lead_round_trip() {
    let mut core = Core::new(&led_by(LEAD));
    let (lead, lead_first) = core.conversation(LEAD).await;

    let intake = run_of(&core.harness.send_text(T, "s1").unwrap());
    let first = core.request(intake).await;
    core.gh.script.push_exit(0, &issue_answer(12, "carol"), "");
    let mut intake_sent = first.messages.clone();
    let read = tool_use(
        "call-read",
        "github_read",
        json!({"repo": "octo/app", "kind": "issue", "number": 12}),
    );
    assert!(first.answer.send(read).is_ok());
    let after_read = core.request(intake).await;
    appended(&intake_sent, &after_read.messages);
    intake_sent = after_read.messages.clone();
    let propose = tool_use(
        "call-propose",
        "github_propose_work",
        json!({"repo": "octo/app", "kind": "issue", "number": 12, "summary": SUMMARY}),
    );
    assert!(after_read.answer.send(propose).is_ok());
    let after_propose = core.request(intake).await;
    let result = appended(&intake_sent, &after_propose.messages);
    let candidate = core
        .rows("SELECT candidate_id FROM github_candidates")
        .remove(0);
    assert!(result.last().unwrap().contains("queued"), "{result:?}");
    assert!(result.last().unwrap().contains(&candidate));
    intake_sent = after_propose.messages.clone();
    core.end_turn(after_propose).await;

    // The proposal itself scheduled the delivery.
    let taken = core.request(lead).await;
    let tail = appended(&lead_first, &taken.messages);
    assert_eq!(tail.len(), 2, "the reply before it and the candidate");
    assert_eq!(tail[1], candidate_message(&candidate, intake, 12));
    let mut lead_sent = taken.messages.clone();
    core.end_turn(taken).await;

    core.gh.script.push_exit(0, &issue_answer(12, "carol"), "");
    let line = core.intake_read(lead, LEAD, &candidate).await;
    assert!(
        line.contains("\"url\":\"https://github.com/octo/app/issues/12\""),
        "{line}"
    );

    for (message, status, inbox) in [
        (
            "accepted",
            "recorded",
            format!(
                "{{\"from\":\"lead\",\"candidate_id\":\"{candidate}\",\"state\":\"accepted\"}}"
            ),
        ),
        (
            "Check the lock file too",
            "recorded_instruction",
            format!(
                "{{\"from\":\"lead\",\"candidate_id\":\"{candidate}\",\"instruction\":\"Check the lock file too\"}}"
            ),
        ),
    ] {
        let answered = core.reply(lead, intake, &candidate, message).await;
        let tail = appended(&lead_sent, &answered.messages);
        assert!(tail.last().unwrap().contains(status), "{tail:?}");
        lead_sent = answered.messages.clone();
        core.end_turn(answered).await;

        let delivered = core.request(intake).await;
        let tail = appended(&intake_sent, &delivered.messages);
        assert_eq!(tail.len(), 2, "the reply before it and the inbox");
        assert_eq!(tail[1], inbox_message(&inbox));
        intake_sent = delivered.messages.clone();
        core.end_turn(delivered).await;
    }
    assert_eq!(core.candidates(), ["12 delivered"]);
}

// Given: a candidate a lead has taken
// When: the binding's lead changes
// Then: the intake is told once and uses a wake slot for it, the old candidate goes to nobody
//       again, and a new proposal reaches the new lead
#[tokio::test(flavor = "multi_thread")]
async fn route_change_round_trip() {
    let mut core = Core::new(&led_by(LEAD));
    let (lead, _) = core.conversation(LEAD).await;
    let (next, next_first) = core.conversation(NEXT_LEAD).await;
    let (intake, intake_first) = core.conversation(T).await;
    let old = core.queue(&intake.to_string(), 12).await;
    core.deliver(lead, LEAD).await;
    let slots = core.count("SELECT claim_id FROM github_wake_slots");

    core.write_policy(&led_by(NEXT_LEAD));
    // A poll round or a save observes the change.
    core.host.observe().unwrap();
    let runtime = core.harness.runtime.clone();
    let drive = tokio::spawn(async move { runtime.drive_github_delivery(T).await.unwrap() });
    let told = core.request(intake).await;
    let tail = appended(&intake_first, &told.messages);
    assert_eq!(
        tail[1..],
        [inbox_message(
            "{\"from\":\"host\",\"event\":\"route_changed\",\"lead\":\"set\"}"
        )]
    );
    assert_eq!(
        drive.await.unwrap(),
        GithubDeliveryOutcome::Delivered {
            notices: 0,
            inbox: 1
        }
    );
    core.end_turn(told).await;
    assert_eq!(
        core.count("SELECT claim_id FROM github_wake_slots"),
        slots + 1
    );
    assert_eq!(core.drive(LEAD).await, CandidateDeliveryOutcome::Empty);
    assert_eq!(core.drive(NEXT_LEAD).await, CandidateDeliveryOutcome::Empty);

    let new = core.queue(&intake.to_string(), 13).await;
    let sent = core.deliver(next, NEXT_LEAD).await;
    let tail = appended(&next_first, &sent);
    assert_eq!(tail[1..], [candidate_message(&new, intake, 13)]);
    assert!(sent.iter().all(|message| !message.contains(&old)));
    assert_eq!(core.candidates(), ["12 retired", "13 delivered"]);
}
