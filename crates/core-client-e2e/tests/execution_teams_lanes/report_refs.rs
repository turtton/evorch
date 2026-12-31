//! What the window draws of the references a lane reports, over the real core: the chips, the
//! pull request card and the pictures on the lane cards and the question card, on the desktop
//! and on the Web. Every reference is made the way a run or a person makes it: `lane_open`, a
//! delegated visual Worker's `render_artifact`, the person's link command and the lane root's
//! `lane_report`.
use super::*;
use std::collections::{BTreeSet, HashMap, VecDeque};

use event_bus::ToolEvent;
use gui::core_client::card_snapshots::{CardView, Holder};
use gui::core_client::tool_activity::Clock;
use gui::core_client::web_shell::WebShell;
use runtime::pull_requests::{FakePullRequestLogSource, FakePullRequestSource, FetchedPullRequest};
use serde_json::{Value, json};
use storage::pull_requests::{
    CheckConclusion, CheckKind, CheckStatus, DiffTotals, DisplayTitle, PullRequestCheck,
    PullRequestDisplay, PullRequestFacts, PullRequestKey, PullRequestState, ReviewDecision,
};
use workbench_host::bootstrap::lane_pr::PullRequestAdapters;
use workbench_protocol::events::{Subscribe, SubscriptionScope, UiEvent};
use workbench_protocol::lane_attention::LaneId;
use workbench_protocol::lane_management::{
    LaneManagementAction, LaneManagementOperationId, LaneManagementRequest, ManageLane,
};
use workbench_protocol::namespaces::artifacts::ArtifactRef;
use workbench_protocol::namespaces::lanes::LaneDetail;
use workbench_protocol::namespaces::pull_requests::{
    LinkPullRequest, PullRequestsCommand, PullRequestsQuery, PullRequestsReply, ThreadPullRequest,
    UnlinkPullRequest,
};
use workbench_protocol::namespaces::questions::QuestionGroupContextQuery;
use workbench_protocol::namespaces::{LanesCommand, QuestionsQuery, QuestionsReply};
use workbench_protocol::wire::Revision;

/// A 1x1 PNG.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
    0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];
const UNKNOWN_ARTIFACT: &str = "artifact-00000000000000000000000000000000";
const OTHER: &str = "other lane";
const BEFORE: &str = "Reported before the questions";

/// The tool calls a test gives to a run, answered one per model call.
#[derive(Default)]
pub(super) struct RefScript {
    queued: Mutex<HashMap<String, VecDeque<providers::ContentBlock>>>,
    /// Calls for a delegated child that does not exist yet: the run told the marker takes them.
    unstarted: Mutex<Vec<(String, VecDeque<providers::ContentBlock>)>>,
    /// Lets a run held at a [`hold`] go on.
    pub(super) release: tokio::sync::Notify,
}

/// The name of a queued step that keeps the model's answer back until `release`.
const HOLD: &str = "hold";

/// The run's turn stays open here, so what it asks next belongs to the same turn.
pub(super) fn hold() -> providers::ContentBlock {
    tool(HOLD, HOLD, json!({}))
}

impl RefScript {
    pub(super) async fn respond(
        &self,
        run: &str,
        messages: &[providers::Message],
    ) -> Option<providers::ChatResponse> {
        let mut block = self.next(run, messages)?;
        if matches!(&block, providers::ContentBlock::ToolUse { name, .. } if name == HOLD) {
            self.release.notified().await;
            block = self.next(run, messages)?;
        }
        Some(LearningScript::reply(
            block,
            providers::FinishReason::ToolUse,
        ))
    }

    /// Queues `call` for `run`'s next model calls without prompting it.
    pub(super) fn queue(&self, run: runtime::RunId, call: providers::ContentBlock) {
        self.queued
            .lock()
            .unwrap()
            .entry(run.to_string())
            .or_default()
            .push_back(call);
    }

    fn next(&self, run: &str, messages: &[providers::Message]) -> Option<providers::ContentBlock> {
        let mut queued = self.queued.lock().unwrap();
        if !queued.contains_key(run) {
            let mut unstarted = self.unstarted.lock().unwrap();
            let at = unstarted.iter().position(|(marker, _)| {
                messages
                    .iter()
                    .flat_map(|message| &message.content)
                    .any(|block| {
                        matches!(block, providers::ContentBlock::Text { text } if text.contains(marker))
                    })
            })?;
            queued.insert(run.to_owned(), unstarted.remove(at).1);
        }
        queued.get_mut(run)?.pop_front()
    }
}

pub(super) fn tool(id: &str, name: &str, input: Value) -> providers::ContentBlock {
    providers::ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input,
    }
}

pub(super) fn key(number: u64) -> PullRequestKey {
    PullRequestKey::github("owner/repo", number).unwrap()
}

pub(super) fn fetched(number: u64, head: &str) -> FetchedPullRequest {
    FetchedPullRequest {
        requested: key(number),
        canonical: key(number),
        url: format!("https://github.com/owner/repo/pull/{number}"),
        display: PullRequestDisplay {
            title: DisplayTitle::from_untrusted("Add refs"),
            body: None,
            diff_totals: None,
        },
        fetched_at_ns: 1,
        facts: PullRequestFacts {
            state: PullRequestState::Open,
            base_branch: "main".into(),
            head_repository: Some("owner/repo".into()),
            head_branch: head.into(),
            head_sha: "0123456789012345678901234567890123456789".into(),
            checks: vec![PullRequestCheck {
                provider_id: "unit".into(),
                kind: CheckKind::CheckRun,
                name: "unit".into(),
                status: CheckStatus::Completed,
                conclusion: Some(CheckConclusion::Success),
                head_sha: "0123456789012345678901234567890123456789".into(),
            }],
            checks_complete: true,
            review_decision: ReviewDecision::Approved,
        },
    }
}

pub(super) fn lane_query(lane: &str) -> Query {
    Query::Lanes(LanesQuery::GetLane {
        lane_id: LaneId::new(lane).unwrap(),
    })
}

pub(super) fn context_query(thread: &str, group_id: &str) -> Query {
    Query::Questions(QuestionsQuery::GetQuestionGroupContext(
        QuestionGroupContextQuery {
            thread: ThreadId::new(thread).unwrap(),
            group_id: QuestionGroupId::new(group_id).unwrap(),
        },
    ))
}

/// Lanes L1 (`e2e objective`) and L2 under one lead, L1 and L2 linked to pull requests 7 and 8.
pub(super) struct Refs {
    pub(super) world: World,
    pub(super) script: Arc<RefScript>,
    pub(super) source: Arc<FakePullRequestSource>,
    pub(super) l1: runtime::lanes::LaneOpened,
    pub(super) l2: runtime::lanes::LaneOpened,
    calls: usize,
}

impl Refs {
    pub(super) async fn start() -> Self {
        let source = Arc::new(FakePullRequestSource::new());
        let config = format!(
            "version = {}\n[pull_requests]\nenabled = true\n",
            config::CURRENT_VERSION
        );
        let world = start_core(
            Some(&config),
            Some(PullRequestAdapters {
                source: source.clone(),
                logs: Arc::new(FakePullRequestLogSource::new()),
            }),
        )
        .await;
        let script = Arc::new(RefScript::default());
        *world.model.6.lock().unwrap() = Some(script.clone());
        let open = |key: &str, objective: &str| {
            world
                .boot
                .runtime
                .open_lane(world.lead, key, brief_of(objective))
                .unwrap()
        };
        let l1 = open("refs-l1", OBJECTIVE);
        waiting(&world.boot.runtime, l1.root_run_id).await;
        let l2 = open("refs-l2", OTHER);
        waiting(&world.boot.runtime, l2.root_run_id).await;
        let mut refs = Self {
            world,
            script,
            source,
            l1,
            l2,
            calls: 0,
        };
        let (l1, l2) = (refs.l1.thread_id.clone(), refs.l2.thread_id.clone());
        refs.link(&l1, 7, Some(fetched(7, "feature"))).await;
        refs.link(&l2, 8, Some(fetched(8, "feature"))).await;
        refs
    }

    fn root_dir(&self) -> std::path::PathBuf {
        self.world._dir.path().canonicalize().unwrap()
    }

    pub(super) fn next_id(&mut self, what: &str) -> String {
        self.calls += 1;
        format!("{what}-{}", self.calls)
    }

    /// Makes `run` call `name` once; returns what it returned and the questions announced
    /// meanwhile.
    pub(super) async fn call_asking(
        &mut self,
        run: runtime::RunId,
        name: &str,
        input: Value,
    ) -> (String, Vec<event_bus::UserQuestion>) {
        let id = self.next_id(name);
        let mut events = self.world.boot.runtime.event_bus().subscribe();
        self.script
            .queued
            .lock()
            .unwrap()
            .entry(run.to_string())
            .or_default()
            .push_back(tool(&id, name, input));
        self.world
            .boot
            .runtime
            .send_message(run, "next".into())
            .unwrap();
        let mut questions = Vec::new();
        let output = returned(&mut events, &id, &mut questions).await;
        (output, questions)
    }

    pub(super) async fn call(&mut self, run: runtime::RunId, name: &str, input: Value) -> String {
        self.call_asking(run, name, input).await.0
    }

    /// A visual Worker delegated by `lane_root` renders each of `files` and finishes; the
    /// artifact ids are returned in the order of the files.
    pub(super) async fn capture(
        &mut self,
        lane_root: runtime::RunId,
        files: &[&str],
    ) -> Vec<String> {
        self.capture_for(lane_root, None, files).await
    }

    /// As [`Refs::capture`], the Worker working on the plan task `task` of the lane.
    pub(super) async fn capture_for(
        &mut self,
        lane_root: runtime::RunId,
        task: Option<&str>,
        files: &[&str],
    ) -> Vec<String> {
        let marker = self.next_id("refs-capture-marker");
        let mut calls = VecDeque::new();
        let mut ids = Vec::new();
        for file in files {
            let path = self.root_dir().join(file);
            if file.ends_with(".png") {
                std::fs::write(&path, PNG).unwrap();
            } else {
                std::fs::write(&path, "<p>page</p>").unwrap();
            }
            let id = self.next_id("render");
            calls.push_back(tool(
                &id,
                "render_artifact",
                json!({"path": file, "title": file}),
            ));
            ids.push(id);
        }
        calls.push_back(tool(
            &self.next_id("rendered"),
            "finish",
            json!({"result": "captured"}),
        ));
        let mut events = self.world.boot.runtime.event_bus().subscribe();
        self.script
            .unstarted
            .lock()
            .unwrap()
            .push((marker.clone(), calls));
        let mut input =
            json!({"target": {"role": "worker", "category": "visual"}, "prompt": marker});
        if let Some(task) = task {
            input["plan_task_id"] = json!(task);
        }
        self.call(lane_root, "delegate", input).await;
        let mut artifacts = Vec::new();
        for id in ids {
            let output = returned(&mut events, &id, &mut Vec::new()).await;
            let value: Value = serde_json::from_str(&output).unwrap();
            artifacts.push(value["artifact_id"].as_str().unwrap().to_owned());
        }
        artifacts
    }

    async fn report(&mut self, refs: Value) {
        let root = self.l1.root_run_id;
        self.call(
            root,
            "lane_report",
            json!({"status": "ready", "summary": "the report", "artifact_refs": refs}),
        )
        .await;
    }

    /// L1's eight references: its PNG and page, L2's artifact, an unknown id, its own pull
    /// request, L2's, a path and a url.
    async fn report_eight(&mut self) -> [String; 2] {
        let (l1, l2) = (self.l1.root_run_id, self.l2.root_run_id);
        let mine = self.capture(l1, &["shot.png", "page.html"]).await;
        let other = self.capture(l2, &["other.html"]).await;
        self.report(json!([
            {"kind": "artifact", "id": mine[0]},
            {"kind": "artifact", "id": mine[1]},
            {"kind": "artifact", "id": other[0]},
            {"kind": "artifact", "id": UNKNOWN_ARTIFACT},
            {"kind": "pull_request", "repo": "owner/repo", "number": 7},
            {"kind": "pull_request", "repo": "owner/repo", "number": 8},
            {"kind": "path", "path": "docs/out.txt"},
            {"kind": "url", "url": "https://example.invalid/page"},
        ]))
        .await;
        [mine[0].clone(), mine[1].clone()]
    }

    /// `count` PNGs of L1, named `<prefix>0.png`, …
    async fn pictures(&mut self, prefix: &str, count: usize) -> Vec<String> {
        let files: Vec<String> = (0..count).map(|n| format!("{prefix}{n}.png")).collect();
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let root = self.l1.root_run_id;
        self.capture(root, &files).await
    }

    async fn ask(&mut self, run: runtime::RunId, body: &str) -> event_bus::UserQuestion {
        let (_, mut questions) = self
            .call_asking(
                run,
                "ask_user",
                json!({"title": body, "questions": [{"heading": "Scope", "body": body,
                    "blocking": false}]}),
            )
            .await;
        questions.retain(|question| question.body == body);
        questions.pop().expect("the question was announced")
    }

    /// Group (a): L1's root asks and its lead hands the question to the person.
    async fn routed_question(&mut self) -> event_bus::UserQuestion {
        let root = self.l1.root_run_id;
        let asked = self.ask(root, "Routed?").await;
        let lead = self.world.lead;
        self.call(
            lead,
            "lane_answer",
            json!({
                "group_id": asked.group_id,
                "management_revision": asked.management_revision.unwrap(),
                "routing_revision": asked.routing_revision,
                "operation_id": "route",
                "action": {"kind": "route_to_user", "note": "your call"},
            }),
        )
        .await;
        asked
    }

    /// Group (b): L1's root asks while nobody manages the lane, so it asks the person; the
    /// lane then returns to the same lead.
    async fn direct_question(&mut self) -> event_bus::UserQuestion {
        let revision = self.detail().await.summary.management_revision;
        self.manage("detach", revision, LaneManagementAction::Detach);
        let root = self.l1.root_run_id;
        let asked = self.ask(root, "Direct?").await;
        assert_eq!(
            asked.responder,
            Some(event_bus::lane::QuestionResponder::User)
        );
        let revision = self.detail().await.summary.management_revision;
        self.manage(
            "reattach",
            revision,
            LaneManagementAction::Reattach {
                lead_thread_id: ThreadId::new(LEAD).unwrap(),
                expected_lead_root_run_id: RunId::new(self.world.lead.to_string()).unwrap(),
            },
        );
        asked
    }

    pub(super) fn manage(&self, operation: &str, revision: Revision, action: LaneManagementAction) {
        let lane_id = LaneId::new(&self.l1.lane_id).unwrap();
        let family_revision = matches!(action, LaneManagementAction::Reattach { .. }).then(|| {
            let ReplyPayload::Query(QueryReply::Lanes(LanesReply::LaneManagement(state))) = request(
                &self.world.backend,
                "management",
                RequestBody::Query(Query::Lanes(LanesQuery::GetLaneManagement {
                    lane_id: lane_id.clone(),
                })),
            ) else {
                panic!("the management state was expected");
            };
            state.family_revision.unwrap()
        });
        let reply = self.world.backend.request(
            RequestEnvelope {
                request_id: RequestId::new(operation).unwrap(),
                session_id: SessionId::new("session").unwrap(),
                body: RequestBody::Command(Command::Lanes(LanesCommand::ManageLane(ManageLane {
                    request: LaneManagementRequest {
                        operation_id: LaneManagementOperationId::new(operation).unwrap(),
                        lane_id,
                        expected_management_revision: revision,
                        action,
                    },
                    expected_family_revision: family_revision,
                }))),
            },
            // Only a person at a desktop or web surface gives a lane a lead.
            Provenance::human(Surface::Desktop, ClientId::new("client").unwrap()),
        );
        assert!(
            matches!(reply.result, ReplyResult::Success(_)),
            "{:?}",
            reply.result
        );
    }

    /// The lead revises L1's brief: the core announces the lane changed, and the window reads
    /// the lane and its question contexts again.
    async fn revise(&mut self) {
        let summary = self.detail().await.summary;
        let operation = self.next_id("revise");
        let lead = self.world.lead;
        let mut brief = serde_json::to_value(brief_of(OBJECTIVE)).unwrap();
        brief["constraints"] = json!([operation]);
        let output = self
            .call(
                lead,
                "lane_revise_brief",
                json!({
                    "operation_id": operation,
                    "lane_id": self.l1.lane_id,
                    "expected_management_revision": summary.management_revision.0,
                    "expected_brief_revision": summary.brief_revision.0,
                    "brief": brief,
                }),
            )
            .await;
        let revised = self.detail().await.summary.brief_revision;
        assert!(revised > summary.brief_revision, "{output}");
    }

    pub(super) async fn detail(&self) -> LaneDetail {
        let ReplyPayload::Query(QueryReply::Lanes(LanesReply::Lane(detail))) = request(
            &self.world.backend,
            "lane",
            RequestBody::Query(lane_query(&self.l1.lane_id)),
        ) else {
            panic!("a lane was expected");
        };
        *detail
    }

    pub(super) fn pull_requests(&self, thread: &str) -> ThreadPullRequest {
        let ReplyPayload::Query(QueryReply::PullRequests(PullRequestsReply::Thread(view))) =
            request(
                &self.world.backend,
                "pull-requests",
                RequestBody::Query(Query::PullRequests(
                    PullRequestsQuery::GetThreadPullRequest {
                        thread: ThreadId::new(thread).unwrap(),
                        focus: None,
                    },
                )),
            )
        else {
            panic!("a thread view was expected");
        };
        *view
    }

    /// The person links `owner/repo#number` to `thread`. With an `answer`, returns once the
    /// first fetch is stored; without one the fetch never ends.
    pub(super) async fn link(
        &mut self,
        thread: &str,
        number: u64,
        answer: Option<FetchedPullRequest>,
    ) {
        let awaited = answer.is_some();
        match answer {
            Some(answer) => self.source.push_ok(&key(number), answer),
            None => self.source.push_hang(&key(number)),
        }
        let mut events = self.changes();
        let operation = self.next_id("link");
        let expected_revision = self.pull_requests(thread).lifecycle_revision;
        request(
            &self.world.backend,
            &operation,
            RequestBody::Command(Command::PullRequests(PullRequestsCommand::LinkPullRequest(
                LinkPullRequest {
                    operation_id: OperationId::new(operation.clone()).unwrap(),
                    thread: ThreadId::new(thread).unwrap(),
                    locator: format!("owner/repo#{number}"),
                    expected_revision,
                },
            ))),
        );
        while awaited
            && !self
                .pull_requests(thread)
                .links
                .iter()
                .any(|link| link.link.pull_request.number == number && link.state.is_some())
        {
            pull_requests_changed(&mut events).await;
        }
    }

    /// The person unlinks `owner/repo#number` from L1; returns once the link has ended.
    async fn unlink(&mut self, number: u64) {
        let mut events = self.changes();
        let thread = self.l1.thread_id.clone();
        let view = self.pull_requests(&thread);
        let link_revision = view
            .links
            .iter()
            .find(|link| link.link.pull_request.number == number)
            .map(|link| link.link.link_revision)
            .expect("an active link");
        let operation = self.next_id("unlink");
        request(
            &self.world.backend,
            &operation,
            RequestBody::Command(Command::PullRequests(
                PullRequestsCommand::UnlinkPullRequest(UnlinkPullRequest {
                    operation_id: OperationId::new(operation.clone()).unwrap(),
                    thread: ThreadId::new(&thread).unwrap(),
                    expected_revision: view.lifecycle_revision,
                    link_revision: Some(link_revision),
                }),
            )),
        );
        while self
            .pull_requests(&thread)
            .links
            .iter()
            .any(|link| link.link.pull_request.number == number)
        {
            pull_requests_changed(&mut events).await;
        }
    }

    /// The core's announcements from now on.
    pub(super) fn changes(&self) -> workbench_host::subscriptions::Subscription {
        self.world
            .boot
            .host
            .lock()
            .unwrap()
            .projection()
            .subscribe_with_snapshot(&Subscribe {
                scope: SubscriptionScope::All,
                after: None,
            })
            .unwrap()
    }

    /// Rewrites the stored references of L1's latest report, past the guard that keeps a
    /// report immutable.
    fn store_claims(&self, claims: Value) {
        let writer = self.world.boot.storage_writer();
        let (entered, paused) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel();
        writer.pause_writer_for_test(entered, held).unwrap();
        paused.recv().unwrap();
        let database =
            rusqlite::Connection::open(self.root_dir().join("evorch-events.db")).unwrap();
        let guards: Vec<(String, String)> = database
            .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'trigger' AND tbl_name = 'lane_reports'")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for (name, _) in &guards {
            database
                .execute_batch(&format!("DROP TRIGGER {name}"))
                .unwrap();
        }
        let changed = database
            .execute(
                "UPDATE lane_reports SET artifact_refs_json = ?1 WHERE lane_id = ?2",
                [claims.to_string(), self.l1.lane_id.clone()],
            )
            .unwrap();
        assert!(changed > 0);
        for (_, sql) in &guards {
            database.execute_batch(sql).unwrap();
        }
        release.send(()).unwrap();
    }

    pub(super) fn page(&self, thread: &str) -> Desktop {
        Desktop::page(
            self.world.shared.clone(),
            self.world.actions.clone(),
            self.world.project.clone(),
            thread,
        )
    }
}

/// Waits for the next announced change of pull requests.
async fn pull_requests_changed(events: &mut workbench_host::subscriptions::Subscription) {
    while !matches!(
        events.recv().await.expect("the subscription is open").event,
        UiEvent::PullRequests(_)
    ) {}
}

/// Receives until the tool call `call` completed without error, noting announced questions.
pub(super) async fn returned(
    events: &mut EventReceiver,
    call: &str,
    questions: &mut Vec<event_bus::UserQuestion>,
) -> String {
    loop {
        match events.recv().await.unwrap().kind {
            EventKind::Tool(ToolEvent::UserQuestionUpdated { question }) => {
                questions.push(question);
            }
            EventKind::Tool(ToolEvent::ToolCompleted {
                call_id,
                is_error,
                output,
                ..
            }) if call_id == call => {
                let output = output.unwrap_or_default();
                assert!(!is_error, "{call} failed: {output}");
                return output;
            }
            _ => (),
        }
    }
}

impl Desktop {
    /// Lets the held reads reach the connection, and holds no more.
    #[cfg(target_os = "linux")]
    async fn send_held_snapshots(&mut self) {
        for action in self.held_snapshots.take().into_iter().flatten() {
            self.actions.send(action).await.unwrap();
        }
    }

    /// As [`Desktop::until`], and draws again when a frame was asked for from outside one, as a
    /// picture's decode does when it ends.
    #[track_caller]
    pub(super) fn drawn<'d>(
        &'d mut self,
        done: impl Fn(&Desktop) -> bool + 'd,
    ) -> impl std::future::Future<Output = ()> + 'd {
        let waited_at = std::panic::Location::caller();
        async move {
            let asked = Arc::new(tokio::sync::Notify::new());
            let wake = asked.clone();
            self.harness.ctx.set_request_repaint_callback(move |info| {
                if info.delay.is_zero() {
                    wake.notify_one();
                }
            });
            let changed = self.shared.lock().unwrap().changed.clone();
            loop {
                let change = changed.notified();
                tokio::pin!(change);
                change.as_mut().enable();
                self.flush().await;
                if done(self) {
                    return;
                }
                if self.wants_frame() {
                    tokio::task::yield_now().await;
                    continue;
                }
                // Shown only when the test fails: which wait it stopped in, and on what.
                eprintln!(
                    "the wait at {waited_at} blocks; status: {:?}",
                    self.shared.lock().unwrap().status
                );
                tokio::select! {
                    () = change => {}
                    () = asked.notified() => {}
                }
            }
        }
    }

    /// The widgets whose text holds `part`; a label's text runs are not counted again.
    pub(super) fn count(&self, part: &str) -> usize {
        self.harness
            .query_all_by_label_contains(part)
            .filter(|node| node.accesskit_node().role() != egui::accesskit::Role::TextRun)
            .count()
    }

    /// The accessible names of the thumbnails in view, in the order of the tree.
    pub(super) fn thumbnails(&self) -> Vec<String> {
        self.harness
            .query_all_by_role(egui::accesskit::Role::Image)
            .filter_map(|node| node.accesskit_node().label())
            .filter(|label| label.contains(".png"))
            .collect()
    }

    pub(super) fn wanted(&self) -> Vec<workbench_protocol::namespaces::artifacts::ArtifactRef> {
        self.shared.lock().unwrap().features.wanted_previews()
    }

    /// Opens the folded list of the reports the question card holds. The window is made tall
    /// first: below a lane card with references the dock is too short to show the heading.
    async fn show_reports(&mut self) {
        self.harness.set_size(egui::vec2(1024.0, 1600.0));
        self.drawn(|d| d.shows_part(BEFORE)).await;
        self.press(|d| {
            d.harness
                .query_all_by_label_contains(BEFORE)
                .next()
                .expect("the reports' heading")
                .rect()
                .center()
        })
        .await;
    }
}

/// Whose picture of `page` the lead's board asks for: `None` while its lane is not granted.
pub(super) fn board_holder(refs: &Refs, page: &ArtifactRef) -> Option<Holder> {
    let shared = refs.world.shared.lock().unwrap();
    let grant = shared.features.lanes()?.lane_grant(&page.thread)?;
    Some(Holder::LaneBoard {
        lead: ThreadId::new(LEAD).unwrap(),
        grant,
    })
}

fn lane_grant(refs: &Refs, page: &ArtifactRef) -> Option<u64> {
    let shared = refs.world.shared.lock().unwrap();
    shared.features.lanes()?.lane_grant(&page.thread)
}

/// The board holds a picture of `page` under its lane's grant, the conversation's cards nothing.
#[cfg(target_os = "linux")]
fn assert_board_pictures(refs: &Refs, ctx: &egui::Context, page: &ArtifactRef) {
    let holder = board_holder(refs, page).expect("the expanded lane is granted");
    let shared = refs.world.shared.lock().unwrap();
    assert!(matches!(
        shared.cache.card_snapshots.view_for(&holder, ctx, page),
        CardView::Picture(_)
    ));
    assert!(!shared.cache.card_snapshots.known(page));
}

/// The board holds that `page` cannot be pictured here, under its lane's grant.
pub(super) fn assert_board_holds_unavailable(refs: &Refs, ctx: &egui::Context, page: &ArtifactRef) {
    let holder = board_holder(refs, page).expect("the expanded lane is granted");
    let shared = refs.world.shared.lock().unwrap();
    assert!(matches!(
        shared.cache.card_snapshots.view_for(&holder, ctx, page),
        CardView::Unavailable
    ));
    assert!(
        !shared.cache.card_snapshots.known(page),
        "no picture of the page was asked for the conversation"
    );
}

// G1. Given: L1's report of eight references
// When: the lead is selected and L1 is opened in the Lanes tab, then L1 itself is selected
// Then: the image is a picture in both; the lead board pictures the page under the lane's grant;
//       the page has Open only where its own conversation is selected
#[tokio::test(flavor = "multi_thread")]
async fn a_lane_card_shows_another_lanes_picture_and_opens_only_the_selected_threads() {
    let mut refs = Refs::start().await;
    let [_, page] = refs.report_eight().await;
    let detail = refs.detail().await;
    let page = detail
        .latest_report
        .as_ref()
        .unwrap()
        .artifact_refs
        .iter()
        .find_map(|item| match &item.resolution {
            Some(workbench_protocol::RefResolution::Artifact { metadata })
                if metadata.reference.artifact_id == page =>
            {
                Some(metadata.reference.clone())
            }
            _ => None,
        })
        .expect("the page resolved");

    let mut desktop = refs.page(LEAD);
    desktop.open_panel("Lanes").await;
    // Tall enough for the opened lane under the list in its half of the column.
    desktop.harness.set_size(egui::vec2(1024.0, 1600.0));
    desktop.drawn(|d| d.shows(OBJECTIVE)).await;
    desktop.click_lane(OBJECTIVE).await;
    desktop
        .drawn(|d| d.shows("Preview of shot.png") && d.shows("page.html"))
        .await;
    assert!(desktop.count("text/html") >= 1);
    // The lead board pictures L1's page under L1's grant. This window has no renderer, so the
    // board holds that it cannot be had; the conversation's cards hold nothing of it.
    desktop
        .drawn(|d| d.shows("Preview not available (page.html)"))
        .await;
    assert_board_holds_unavailable(&refs, &desktop.harness.ctx, &page);
    assert!(!desktop.shows("Open shot.png"));
    assert!(!desktop.shows("Open page.html"));
    assert!(
        !refs
            .world
            .shared
            .lock()
            .unwrap()
            .cache
            .card_snapshots
            .known(&page),
        "no picture of the page was asked for"
    );

    let mut own = refs.page(&refs.l1.thread_id);
    own.drawn(|d| d.shows("Preview of shot.png") && d.shows("Open shot.png"))
        .await;
    assert!(own.shows("Open page.html"));
    own.click_button("Open shot.png").await;
    // The artifact is opened in its pane, which came forward.
    own.drawn(|d| d.shows_part("Open in View")).await;
}

// G2. Given: L1's report, a question of L1 routed to the person and one the lead asks itself
// When: Decisions shows them; then the report's stored references are broken
// Then: each reference reads as what it is, the lead's own question has none, and the broken
//       ones are counted on both cards
#[tokio::test(flavor = "multi_thread")]
async fn a_question_card_shows_each_reference_as_what_it_resolved_to() {
    let mut refs = Refs::start().await;
    let [png, _] = refs.report_eight().await;
    let lead = refs.world.lead;
    let own = refs.ask(lead, "Lead's own?").await;
    let routed = refs.routed_question().await;

    let mut desktop = refs.page(LEAD);
    // The lead's own card is above its composer; its details open Decisions.
    desktop.drawn(|d| d.shows("Question details")).await;
    desktop.click("Question details").await;
    // The window read the context of the lead's own group, which has no report to draw.
    let own_group = own.group_id.clone();
    desktop
        .drawn(move |d| {
            d.shared
                .lock()
                .unwrap()
                .cache
                .question_contexts
                .contains_key(&own_group)
        })
        .await;
    assert!(!desktop.shows_part(BEFORE));
    assert!(!desktop.shows_part("owner/repo"));

    // The lane's group is a row of Decisions, folded until it is pressed. It is below the lead's
    // own card, so the window is made tall before the press.
    desktop.harness.set_size(egui::vec2(1024.0, 1600.0));
    desktop.drawn(|d| d.shows("Routed?")).await;
    desktop.click_button("Routed?").await;
    desktop.show_reports().await;
    desktop
        .drawn(|d| d.shows_part("owner/repo#7 · Add refs"))
        .await;
    assert_eq!(desktop.count("Artifact unavailable (not found)"), 2);
    assert!(desktop.shows("Pull request unavailable (unlinked)"));
    assert!(desktop.shows("docs/out.txt"));
    assert!(desktop.shows("https://example.invalid/page"));

    let padded = format!("{:<512}x", "owner/repo");
    refs.store_claims(json!([
        {"kind": "artifact", "id": png},
        {"kind": "artifact", "id": ""},
        {"kind": "pull_request", "repo": "owner/repo", "number": 7},
        {"kind": "pull_request", "repo": "", "number": 7},
        "",
        {"kind": "pull_request", "repo": padded, "number": 7},
        {"kind": "path", "path": "docs/out.txt"},
        {"kind": "url", "url": "https://example.invalid/page"},
    ]));
    refs.revise().await;
    let mut lane = refs.page(&refs.l1.thread_id);
    lane.show_reports().await;
    lane.drawn(|d| d.count("4 reference(s) unreadable") == 2)
        .await;
    // Once on the lane card, once on the question card.
    for shown in [
        "owner/repo#7 · Add refs",
        "docs/out.txt",
        "https://example.invalid/page",
    ] {
        assert_eq!(lane.count(shown), 2, "{shown} {}", routed.group_id);
    }
    assert!(lane.shows("Preview of shot.png"));
}

// G3. Given: L1's report and a routed question
// When: the Web reads and draws them
// Then: it reads what the desktop reads, shows chips, and asks for no picture and no data
#[tokio::test(flavor = "multi_thread")]
async fn the_web_reads_the_same_references_and_asks_for_no_picture() {
    let mut refs = Refs::start().await;
    refs.report_eight().await;
    let routed = refs.routed_question().await;
    for (id, query) in [
        ("web-lane", lane_query(&refs.l1.lane_id)),
        (
            "web-context",
            context_query(&refs.l1.thread_id, &routed.group_id),
        ),
    ] {
        let web = refs.world.web(id, query.clone()).await;
        let ReplyPayload::Query(desktop) =
            request(&refs.world.backend, id, RequestBody::Query(query))
        else {
            panic!("a query reply was expected");
        };
        let shown = |reply: &QueryReply| match reply {
            QueryReply::Lanes(LanesReply::Lane(detail)) => {
                serde_json::to_value(&detail.latest_report).unwrap()
            }
            QueryReply::Questions(QuestionsReply::GroupContext(view)) => {
                serde_json::to_value(view).unwrap()
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(shown(&web), shown(&desktop), "{id}");
    }

    let mut desktop = Desktop::page_with(
        refs.world.shared.clone(),
        refs.world.actions.clone(),
        refs.world.project.clone(),
        &refs.l1.thread_id,
        PageOptions {
            web: Some(WebShell::default()),
            ..Default::default()
        },
    );
    desktop.show_reports().await;
    desktop.drawn(|d| d.count("shot.png") >= 2).await;
    assert!(desktop.count("image/png") >= 2);
    assert!(desktop.count("text/html") >= 2);
    assert!(desktop.thumbnails().is_empty());
    assert!(desktop.wanted().is_empty());
    assert!(!desktop.shows("Open page.html"));
    assert_eq!(desktop.data_reads, 0);
}

// G4. Given: a report naming a fetched pull request without diff totals, one with them and a
//     long branch, and one that was never fetched
// When: the lane card draws them, on the desktop and on the Web
// Then: the cards hold the stored fields and cut what is long; only the one with stored totals
//       says them, and no other card counts a file or line, not even zero
#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_card_shows_the_stored_fields_and_only_stored_diff_totals() {
    const TOTALS: &str = "12 files +340 \u{2212}56";
    let mut refs = Refs::start().await;
    let thread = refs.l1.thread_id.clone();
    let long = "é".repeat(200);
    let mut counted = fetched(9, &long);
    counted.display.diff_totals = Some(DiffTotals::Counts {
        changed_files: 12,
        additions: 340,
        deletions: 56,
    });
    refs.link(&thread, 9, Some(counted)).await;
    refs.link(&thread, 10, None).await;
    refs.report(json!([
        {"kind": "pull_request", "repo": "owner/repo", "number": 7},
        {"kind": "pull_request", "repo": "owner/repo", "number": 9},
        {"kind": "pull_request", "repo": "owner/repo", "number": 10},
    ]))
    .await;

    let mut desktop = refs.page(&thread);
    desktop
        .drawn(|d| d.shows_part("owner/repo#10 · untitled"))
        .await;
    assert!(desktop.shows_part("owner/repo#7 · Add refs"));
    assert!(desktop.shows("Open · Review: Approved · CI passing · feature → main"));
    assert!(desktop.shows("not fetched yet"));
    assert!(desktop.shows_part("é… → main"));
    let lines: Vec<String> = desktop
        .harness
        .query_all_by_label_contains("Review:")
        .chain(desktop.harness.query_all_by_label_contains("owner/repo#"))
        .filter_map(|node| node.accesskit_node().label())
        .collect();
    for line in &lines {
        assert!(!line.contains("file"), "{line}");
        let counted = line
            .chars()
            .zip(line.chars().skip(1))
            .any(|(sign, digit)| matches!(sign, '+' | '−' | '-') && digit.is_ascii_digit());
        assert!(!counted, "{line}");
    }
    assert_eq!(desktop.count(TOTALS), 1);
    // Only a totals line writes the minus sign, so no second card has one, of zeros or not.
    assert_eq!(desktop.count("\u{2212}"), 1);

    let mut web = Desktop::page_with(
        refs.world.shared.clone(),
        refs.world.actions.clone(),
        refs.world.project.clone(),
        &thread,
        PageOptions {
            web: Some(WebShell::default()),
            ..Default::default()
        },
    );
    web.drawn(|d| d.shows_part("owner/repo#10 · untitled") && d.count(TOTALS) == 1)
        .await;
    assert_eq!(web.count("\u{2212}"), 1);
}

// G5. Given: the lane card and the question card of L1 showing its references
// When: the pull request is unlinked and the picture's record removed, each followed by a
//       revision of the brief
// Then: both cards read each as unavailable, and the removed picture is not asked for again
#[tokio::test(flavor = "multi_thread")]
async fn a_lane_change_reads_the_references_again() {
    let mut refs = Refs::start().await;
    let [png, _] = refs.report_eight().await;
    refs.routed_question().await;
    let mut desktop = refs.page(&refs.l1.thread_id);
    desktop.show_reports().await;
    desktop
        .drawn(|d| d.shows("Preview of shot.png") && d.count("owner/repo#7 · Add refs") == 2)
        .await;

    refs.unlink(7).await;
    refs.revise().await;
    desktop
        .drawn(|d| {
            // Requests 7 and 8 on each of the two cards.
            d.count("Pull request unavailable (unlinked)") == 4
                && !d.shows_part("owner/repo#7 · Add refs")
        })
        .await;

    let record = refs
        .root_dir()
        .join("artifacts/meta")
        .join(format!("{png}.json"));
    std::fs::remove_file(record).unwrap();
    refs.revise().await;
    desktop
        .drawn(|d| d.count("Artifact unavailable (unverified)") == 2)
        .await;
    assert!(desktop.thumbnails().is_empty());
    assert!(!desktop.shows("Open shot.png"));
    assert!(
        desktop
            .wanted()
            .iter()
            .all(|reference| reference.artifact_id != png)
    );
}

// G6. Given: 24 pictures in three reports before a question
// When: the question card is scrolled from its first to its last
// Then: each frame asks for exactly the thumbnails in view, and each of them arrives although
//       the board keeps only 16
#[tokio::test(flavor = "multi_thread")]
async fn scrolling_the_question_card_asks_only_for_the_thumbnails_in_view() {
    let mut refs = Refs::start().await;
    let mut titles = HashMap::new();
    for prefix in ["a", "b", "c"] {
        let ids = refs.pictures(prefix, 8).await;
        for (n, id) in ids.iter().enumerate() {
            titles.insert(id.clone(), format!("{prefix}{n}.png"));
        }
        let claims: Vec<Value> = ids
            .iter()
            .map(|id| json!({"kind": "artifact", "id": id}))
            .collect();
        refs.report(Value::Array(claims)).await;
    }
    refs.routed_question().await;
    let mut desktop = refs.page(&refs.l1.thread_id);
    desktop.show_reports().await;
    desktop.harness.set_size(egui::vec2(1024.0, 768.0));

    let mut arrived = BTreeSet::new();
    for step in 0.. {
        assert!(
            step < 200,
            "the last picture never came into view: {arrived:?}"
        );
        desktop
            .drawn(|d| {
                d.thumbnails()
                    .iter()
                    .all(|name| !name.starts_with("Loading preview"))
            })
            .await;
        let shown = desktop.thumbnails();
        assert!(
            shown.iter().all(|name| name.starts_with("Preview of ")),
            "{shown:?}"
        );
        let shown: BTreeSet<String> = shown
            .iter()
            .map(|name| name.trim_start_matches("Preview of ").to_owned())
            .collect();
        let asked: BTreeSet<String> = desktop
            .wanted()
            .iter()
            .map(|reference| titles[&reference.artifact_id].clone())
            .collect();
        assert_eq!(asked, shown);
        arrived.extend(shown);
        if arrived.len() == titles.len() {
            break;
        }
        let [_, dock, _] = gui::core_client::conversation_input_rects(&desktop.harness.ctx);
        desktop
            .harness
            .hover_at(dock.expect("the question dock").center());
        desktop.scroll_event(egui::TouchPhase::Start, 0.0);
        desktop.scroll_event(egui::TouchPhase::Move, -60.0);
        desktop.scroll_event(egui::TouchPhase::End, 0.0);
        desktop.flush().await;
    }
    assert!(arrived.len() > 16, "{arrived:?}");
}

// G6b. Given: a lane card with eight pictures and a question the lane asked the person
// When: the lane is selected
// Then: the references keep within their room, the composer and the question dock stay usable,
//       the answer reaches the core, and scrolling reaches the last picture
#[tokio::test(flavor = "multi_thread")]
async fn the_lane_cards_references_leave_room_for_the_composer_and_the_questions() {
    let mut refs = Refs::start().await;
    let ids = refs.pictures("p", 8).await;
    let claims: Vec<Value> = ids
        .iter()
        .map(|id| json!({"kind": "artifact", "id": id}))
        .collect();
    refs.report(Value::Array(claims)).await;
    let asked = refs.direct_question().await;

    let mut desktop = refs.page(&refs.l1.thread_id);
    desktop.forward_answers = true;
    desktop
        .drawn(|d| d.shows("Preview of p0.png") && d.shows("Send answer"))
        .await;
    let rects = |d: &Desktop| {
        gui::core_client::conversation_input_rects(&d.harness.ctx)
            .map(|rect| rect.expect("the composer, the dock and the references are drawn"))
    };
    let [composer, dock, area] = rects(&desktop);
    assert!(area.height() <= 160.0, "{area:?}");
    for rect in [composer, dock] {
        assert!(Desktop::window().contains_rect(rect), "{rect:?}");
    }
    let shown = |d: &Desktop| {
        let asked: BTreeSet<String> = d.wanted().iter().map(|r| r.artifact_id.clone()).collect();
        assert_eq!(asked.len(), d.thumbnails().len(), "{:?}", d.thumbnails());
    };
    shown(&desktop);

    desktop.harness.get_by_label("Message").focus();
    desktop.flush().await;
    desktop.harness.get_by_label("Message").type_text("a draft");
    let thread = refs.l1.thread_id.clone();
    desktop
        .drawn(move |d| {
            d.shared
                .lock()
                .unwrap()
                .drafts
                .get(&thread)
                .is_some_and(|draft| draft.text == "a draft")
        })
        .await;

    // The answer input has no name of its own: it is the page's one multiline input.
    let answer = egui::accesskit::Role::MultilineTextInput;
    desktop.harness.get_by_role(answer).focus();
    desktop.flush().await;
    desktop.harness.get_by_role(answer).type_text("narrow");
    desktop.flush().await;
    assert_eq!(
        desktop
            .harness
            .get_by_role(answer)
            .accesskit_node()
            .value()
            .as_deref(),
        Some("narrow")
    );
    // The dock is short here and scrolls its card, so Send is pressed from the keyboard.
    desktop
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Send answer")
        .focus();
    desktop.flush().await;
    desktop.harness.key_press(egui::Key::Enter);
    desktop.flush().await;
    assert_eq!(desktop.commands, ["answer"]);
    let group = asked.group_id.clone();
    desktop
        .drawn(move |d| {
            d.shared
                .lock()
                .unwrap()
                .cache
                .questions
                .values()
                .filter(|q| q.group.id.as_str() == group)
                .all(|q| q.answer.is_some())
        })
        .await;
    let QueryReply::Questions(QuestionsReply::Questions(page)) = refs
        .world
        .web(
            "answered",
            Query::Questions(QuestionsQuery::ListQuestions(
                workbench_protocol::queries::PendingQuery {
                    thread: None,
                    pending_only: false,
                    page: Default::default(),
                },
            )),
        )
        .await
    else {
        panic!("questions expected");
    };
    let answered = page
        .items
        .iter()
        .find(|q| q.group.id.as_str() == asked.group_id)
        .expect("the question");
    assert_eq!(answered.answer.as_ref().expect("an answer").text, "narrow");

    for _ in 0..60 {
        if desktop.shows("Preview of p7.png") {
            break;
        }
        // The answered question's dock is gone, so only the references are looked up.
        let [_, _, area] = gui::core_client::conversation_input_rects(&desktop.harness.ctx);
        let area = area.expect("the references are drawn");
        desktop.harness.hover_at(area.center());
        desktop.scroll_event(egui::TouchPhase::Start, 0.0);
        desktop.scroll_event(egui::TouchPhase::Move, -60.0);
        desktop.scroll_event(egui::TouchPhase::End, 0.0);
        desktop.flush().await;
        desktop
            .drawn(|d| {
                d.thumbnails()
                    .iter()
                    .all(|name| name.starts_with("Preview of "))
            })
            .await;
        shown(&desktop);
    }
    assert!(desktop.shows("Preview of p7.png"));

    // A window so short that the room is under egui's own least height of a scroll area.
    desktop.harness.set_size(egui::vec2(1024.0, 240.0));
    desktop.harness.run_steps(8);
    let [_, _, area] = gui::core_client::conversation_input_rects(&desktop.harness.ctx);
    let area = area.expect("the references are drawn");
    assert!(area.height() <= 60.0, "{area:?}");
}

// G7. Given: L1's report naming a page of its own, then a question it asked the person
// When: L1 is selected in a window that runs pages in the real helper
// Then: the page's chip gets its picture through the snapshot path, on the question card too
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires actual CEF; the cef-e2e job supplies EVORCH_RENDERER_EXE and the guard bundle"]
async fn the_selected_threads_page_gets_its_picture_from_the_real_helper() {
    let bundle = std::env::var_os("EVORCH_PROCESS_GUARD_BUNDLE").expect(
        "EVORCH_PROCESS_GUARD_BUNDLE names the sealed guard bundle (scripts/guard-cargo.sh)",
    );
    let renderer = std::env::var_os("EVORCH_RENDERER_EXE")
        .expect("EVORCH_RENDERER_EXE names the built evorch-renderer");
    let mut refs = Refs::start().await;
    let page = refs.capture(refs.l1.root_run_id, &["page.html"]).await;
    refs.report(json!([{"kind": "artifact", "id": page[0]}]))
        .await;
    refs.direct_question().await;

    let config = refs.root_dir().join("gui-config");
    std::fs::create_dir_all(&config).unwrap();
    {
        let mut shared = refs.world.shared.lock().unwrap();
        let changed = shared.changed.clone();
        shared
            .features
            .browser_mut()
            .expect("the browser feature")
            .configure_preview_with_bundle(
                config,
                Arc::new(move || changed.notify_one()),
                bundle.into(),
                renderer.into(),
            );
    }

    let mut desktop = refs.page(&refs.l1.thread_id);
    // Below the lane card the dock is too short to show the question's reports.
    desktop.harness.set_size(egui::vec2(1024.0, 1600.0));
    let pictured = |d: &Desktop| {
        // A given-up picture is never asked for again, so waiting on would not end.
        for gone in ["Preview could not be shown", "Preview not available"] {
            assert_eq!(d.count(gone), 0, "{gone}");
        }
        d.count("Preview of page.html")
    };
    desktop.drawn(move |d| pictured(d) >= 1).await;
    desktop.show_reports().await;
    // The lane card's and the question card's.
    desktop.drawn(move |d| pictured(d) == 2).await;

    let ending = refs
        .world
        .shared
        .lock()
        .unwrap()
        .features
        .browser_mut()
        .and_then(|browser| browser.shutdown_preview());
    if let Some(ending) = ending {
        ending.join().unwrap();
    }
}

// E-B2. Given: L1's report naming a page of its own, the lead selected on the board in a window
//         that runs pages in the real helper
// When: L1 is expanded and its picture pressed; then the page's read is held while L1 is
//       collapsed, and again while L1's own thread is selected
// Then: the picture is the board's under L1's grant and opens in its row; a revoked read is not
//       live and leaves nothing; L1 expanded again is pictured under a later grant
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires actual CEF; the cef-e2e job supplies EVORCH_RENDERER_EXE and the guard bundle"]
async fn a_lanes_page_gets_its_picture_on_the_lead_board_from_the_real_helper() {
    let bundle = std::env::var_os("EVORCH_PROCESS_GUARD_BUNDLE").expect(
        "EVORCH_PROCESS_GUARD_BUNDLE names the sealed guard bundle (scripts/guard-cargo.sh)",
    );
    let renderer = std::env::var_os("EVORCH_RENDERER_EXE")
        .expect("EVORCH_RENDERER_EXE names the built evorch-renderer");
    let mut refs = Refs::start().await;
    let captured = refs.capture(refs.l1.root_run_id, &["page.html"]).await;
    refs.report(json!([{"kind": "artifact", "id": captured[0]}]))
        .await;
    let page = refs
        .detail()
        .await
        .latest_report
        .expect("the report")
        .artifact_refs
        .into_iter()
        .find_map(|item| match item.resolution {
            Some(workbench_protocol::RefResolution::Artifact { metadata }) => {
                Some(metadata.reference)
            }
            _ => None,
        })
        .expect("the page resolved");

    let config = refs.root_dir().join("gui-config");
    std::fs::create_dir_all(&config).unwrap();
    let now = Clock::default().now();
    {
        let mut shared = refs.world.shared.lock().unwrap();
        let changed = shared.changed.clone();
        shared
            .features
            .browser_mut()
            .expect("the browser feature")
            .configure_preview_with_bundle(
                config,
                Arc::new(move || changed.notify_one()),
                bundle.into(),
                renderer.into(),
            );
        // The board's periodic read moves the rows a press is aimed at.
        shared
            .features
            .lanes_mut()
            .expect("the lanes feature")
            .set_clock(Clock::from_fn(move || now));
    }

    let mut desktop = refs.page(LEAD);
    desktop.harness.set_size(egui::vec2(1440.0, 1600.0));
    desktop.drawn(|d| d.shows("Lanes board tab")).await;
    desktop.click("Lanes board tab").await;
    desktop.click_lane(OBJECTIVE).await;
    let pictured = |d: &Desktop| {
        // A given-up picture is never asked for again, so waiting on would not end.
        for gone in ["Preview could not be shown", "Preview not available"] {
            assert_eq!(d.count(gone), 0, "{gone}");
        }
        d.shows("Preview of page.html")
    };
    desktop.drawn(pictured).await;
    let first = lane_grant(&refs, &page).expect("L1 is granted");
    assert_board_pictures(&refs, &desktop.harness.ctx, &page);

    // The picture opens in L1's row: no pane comes forward and the lead stays selected.
    desktop
        .press(|d| {
            d.harness
                .get_by_role_and_label(egui::accesskit::Role::Image, "Preview of page.html")
                .rect()
                .center()
        })
        .await;
    desktop.drawn(|d| d.shows("Close page.html")).await;
    assert!(desktop.shows_part("Lanes of “"));
    assert!(!desktop.shows_part("Open in View"));
    assert!(
        !refs
            .world
            .shared
            .lock()
            .unwrap()
            .cache
            .card_snapshots
            .known(&page),
        "no picture of the page was asked for the conversation"
    );

    // Collapsed while its read is queued.
    desktop.click_lane(OBJECTIVE).await;
    desktop.held_snapshots = Some(Vec::new());
    desktop.click_lane(OBJECTIVE).await;
    let queued = |d: &Desktop| {
        d.held_snapshots
            .iter()
            .flatten()
            .filter_map(Action::snapshot_read)
            .map(|(scope, artifact)| (scope, artifact.clone()))
            .next()
    };
    desktop.drawn(move |d| queued(d).is_some()).await;
    let (scope, asked) = queued(&desktop).expect("the board's read");
    assert_eq!(asked, page);
    let second = lane_grant(&refs, &page).expect("L1 is granted again");
    assert!(second > first);
    assert!(refs.world.shared.lock().unwrap().features.html_live(scope));
    desktop.click_lane(OBJECTIVE).await;
    assert!(!refs.world.shared.lock().unwrap().features.html_live(scope));
    desktop.send_held_snapshots().await;

    // Another thread selected while its read is queued.
    desktop.held_snapshots = Some(Vec::new());
    desktop.click_lane(OBJECTIVE).await;
    desktop.drawn(move |d| queued(d).is_some()).await;
    let (scope, asked) = queued(&desktop).expect("the board's read");
    assert_eq!(asked, page);
    let third = lane_grant(&refs, &page).expect("L1 is granted again");
    assert!(third > second);
    assert!(refs.world.shared.lock().unwrap().features.html_live(scope));
    desktop.click_button("Open lane").await;
    assert!(!refs.world.shared.lock().unwrap().features.html_live(scope));
    assert_eq!(lane_grant(&refs, &page), None);
    desktop.send_held_snapshots().await;

    // Back on the lead, the lane expanded again is pictured under a later grant.
    let lead_title = refs
        .world
        .shared
        .lock()
        .unwrap()
        .cache
        .threads
        .get(LEAD)
        .expect("the lead's thread")
        .title
        .clone();
    desktop.click(&lead_title).await;
    desktop.click("Lanes board tab").await;
    desktop.click_lane(OBJECTIVE).await;
    desktop.drawn(pictured).await;
    assert!(lane_grant(&refs, &page).expect("L1 is granted again") > third);
    assert_board_pictures(&refs, &desktop.harness.ctx, &page);
    {
        let shared = refs.world.shared.lock().unwrap();
        for grant in [first, second, third] {
            let revoked = Holder::LaneBoard {
                lead: ThreadId::new(LEAD).unwrap(),
                grant,
            };
            assert!(
                !shared.cache.card_snapshots.known_for(&revoked, &page),
                "nothing is kept under a revoked grant"
            );
        }
    }

    // Screenshots for review of the page open in its row, where asked for.
    if let Some(dir) = std::env::var_os("EVORCH_BOARD_CAPTURE") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        if !desktop.shows("Close page.html") {
            desktop
                .press(|d| {
                    d.harness
                        .get_by_role_and_label(egui::accesskit::Role::Image, "Preview of page.html")
                        .rect()
                        .center()
                })
                .await;
        }
        gui::theme::style::install(&desktop.harness.ctx);
        for width in [900.0_f32, 1440.0] {
            desktop.harness.set_size(egui::vec2(width, 1200.0));
            desktop.drawn(|d| d.shows("Close page.html")).await;
            desktop.harness.run_steps(3);
            desktop
                .harness
                .render()
                .unwrap()
                .save(dir.join(format!("board-page-in-place-{width}.png")))
                .unwrap();
        }
    }

    let ending = refs
        .world
        .shared
        .lock()
        .unwrap()
        .features
        .browser_mut()
        .and_then(|browser| browser.shutdown_preview());
    if let Some(ending) = ending {
        ending.join().unwrap();
    }
}

// G8. Given: a window whose send queue is full when the question card is first drawn
// When: the queue drains
// Then: the context is asked for once more, without any change in the core, and drawn
#[tokio::test(flavor = "multi_thread")]
async fn a_context_read_that_did_not_fit_the_queue_is_asked_again() {
    let mut refs = Refs::start().await;
    refs.report_eight().await;
    let routed = refs.routed_question().await;
    let thread = refs.l1.thread_id.clone();
    let group = routed.group_id.clone();
    let mut desktop = Desktop::page_with(
        refs.world.shared.clone(),
        refs.world.actions.clone(),
        refs.world.project.clone(),
        &thread,
        PageOptions {
            capacity: 4,
            ..Default::default()
        },
    );
    let filler = || Action::Receipts(ThreadId::new("filler").unwrap());
    let outbox = desktop.outbox.clone().expect("a whole page");
    let changed = desktop.shared.lock().unwrap().changed.clone();
    // The card appears once the page's first reads are answered: those are sent through, and
    // from then on the queue is full at every frame until the card is drawn.
    desktop.harness.step();
    loop {
        let inbox = desktop.inbox.as_mut().expect("a whole page");
        while let Ok(action) = inbox.try_recv() {
            // A filler is dropped; the rest was sent before the queue was full.
            if !matches!(&action, Action::Receipts(thread) if thread.as_str() == "filler") {
                desktop.actions.send(action).await.unwrap();
            }
        }
        let notification = changed.notified();
        tokio::pin!(notification);
        notification.as_mut().enable();
        while outbox.try_send(filler()).is_ok() {}
        desktop.harness.step();
        if desktop.shows("Question for you") {
            break;
        }
        notification.await;
    }
    assert!(
        desktop
            .shared
            .lock()
            .unwrap()
            .status
            .contains("send queue is full")
    );
    let inbox = desktop.inbox.as_mut().expect("a whole page");
    while inbox.try_recv().is_ok() {}

    // The queue has room again and nothing changed in the core: the read is sent once.
    let mut asked = 0;
    for _ in 0..4 {
        desktop.harness.step();
        let inbox = desktop.inbox.as_mut().expect("a whole page");
        while let Ok(action) = inbox.try_recv() {
            if matches!(&action, Action::QuestionContext { group: id, .. } if id.as_str() == group)
            {
                asked += 1;
            }
            desktop.actions.send(action).await.unwrap();
        }
    }
    assert_eq!(asked, 1);
    desktop.show_reports().await;
    desktop
        .drawn(|d| d.shows_part("owner/repo#7 · Add refs"))
        .await;
    assert!(desktop.count("Artifact unavailable (not found)") >= 2);
}
