//! References a lane reports, as the screen reads them: the reads resolve them, and nothing the
//! model is sent changes.
//!
//! The production core runs with a scripted model and a scripted pull request source. Every
//! reference is made the way a run or a person makes it: `lane_open`, a delegated visual Worker's
//! `render_artifact`, the person's link command and the lane root's `lane_report`.
use super::*;
use runtime::pull_requests::{FakePullRequestLogSource, FakePullRequestSource, FetchedPullRequest};
use serde_json::{Value, json};
use storage::pull_requests::{
    CheckConclusion, CheckKind, CheckStatus, PullRequestCheck, PullRequestFacts, PullRequestKey,
    PullRequestState, ReviewDecision,
};
use workbench_authority::IngressContext;
use workbench_host::bootstrap::lane_pr::PullRequestAdapters;
use workbench_protocol::namespaces::pull_requests::{
    LinkPullRequest, PullRequestsCommand, PullRequestsQuery, PullRequestsReply,
};
use workbench_protocol::namespaces::questions::QuestionGroupContextQuery;
use workbench_protocol::namespaces::{LanesQuery, QuestionsQuery};
use workbench_web::{WebSession, WorkbenchBackend};

#[path = "ask_supersede.rs"]
mod ask_supersede;
#[path = "question_refs.rs"]
mod question_refs;
#[path = "report_refs/scenarios.rs"]
mod scenarios;

/// A 1x1 PNG.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
    0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];
const UNKNOWN_ARTIFACT: &str = "artifact-00000000000000000000000000000000";

/// Lanes L1 and L2 under one lead. L1 linked pull request 7 and reported the eight references;
/// L2 made its own artifact and linked pull request 8.
struct World {
    core: Core,
    source: Arc<FakePullRequestSource>,
    lead: RunId,
    l1: runtime::lanes::LaneOpened,
    l2: runtime::lanes::LaneOpened,
    /// L1's PNG and HTML, made by L1's visual Worker.
    png: String,
    html: String,
    /// L2's artifact.
    other: String,
}

/// The core of [`Core::open`] with pull request tracking on and a scripted source.
async fn open_tracking(source: Arc<FakePullRequestSource>) -> Core {
    let dir = test_socket_dir::SplitDir::new();
    std::fs::write(
        dir.path().join("config.toml"),
        format!(
            "version = {}\n[pull_requests]\nenabled = true\n",
            config::CURRENT_VERSION
        ),
    )
    .unwrap();
    let root = dir.path().canonicalize().unwrap();
    let model = Arc::new(Model::default());
    let boot = BootstrappedHost::open_with_service_seams(
        BootstrapOptions {
            config_dir: root.clone(),
            project_root: root,
            ownership_root: dir.sockets().to_path_buf(),
        },
        TestSeams {
            model: model.clone(),
            sandbox: Arc::new(Unisolated),
        },
        PullRequestAdapters {
            source,
            logs: Arc::new(FakePullRequestLogSource::new()),
        },
    )
    .await
    .unwrap();
    Core::over(dir, boot, model)
}

fn key(number: u64) -> PullRequestKey {
    PullRequestKey::github("owner/repo", number).unwrap()
}

fn fetched(number: u64) -> FetchedPullRequest {
    FetchedPullRequest {
        requested: key(number),
        canonical: key(number),
        url: format!("https://github.com/owner/repo/pull/{number}"),
        display: Default::default(),
        fetched_at_ns: 1,
        facts: PullRequestFacts {
            state: PullRequestState::Open,
            base_branch: "main".into(),
            head_repository: Some("owner/repo".into()),
            head_branch: "feature".into(),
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

impl Core {
    /// Receives events until the tool call `call_id` completed without error.
    async fn returned(&mut self, call_id: &str) -> String {
        loop {
            if let Some((failed, output)) = self.outputs.get(call_id) {
                assert!(!failed, "{call_id} failed: {output}");
                return output.clone();
            }
            self.next_event().await;
        }
    }

    /// Makes `run` call `name` once and returns what the call returned.
    async fn call(&mut self, run: RunId, call_id: &str, name: &str, input: Value) -> String {
        self.script(run, tool(call_id, name, input), call_id);
        self.returned(call_id).await
    }

    /// Receives events until a question with `body` was announced.
    async fn asked(&mut self, body: &str) -> event_bus::UserQuestion {
        loop {
            if let Some(found) = self.questions.iter().find(|q| q.body == body) {
                return found.clone();
            }
            self.next_event().await;
        }
    }

    fn pull_requests(&self, thread: &str) -> PullRequestsReply {
        match self.query(
            "pull-requests",
            Query::PullRequests(PullRequestsQuery::GetThreadPullRequest {
                thread: ThreadId::new(thread).unwrap(),
                focus: None,
            }),
        ) {
            QueryReply::PullRequests(reply) => reply,
            other => panic!("{other:?}"),
        }
    }

    /// The person links `owner/repo#number` to `thread`.
    fn send_link(&self, thread: &str, number: u64) {
        let PullRequestsReply::Thread(view) = self.pull_requests(thread) else {
            panic!("a thread view was expected");
        };
        let operation = format!("link-{thread}-{number}-{}", view.lifecycle_revision.0);
        self.request(
            &operation,
            RequestBody::Command(Command::PullRequests(PullRequestsCommand::LinkPullRequest(
                LinkPullRequest {
                    operation_id: OperationId::new(operation.clone()).unwrap(),
                    thread: ThreadId::new(thread).unwrap(),
                    locator: format!("owner/repo#{number}"),
                    expected_revision: view.lifecycle_revision,
                },
            ))),
        );
    }

    /// Links the pull request the source answers with; use a distinct short title to wait for a relink.
    async fn link(
        &mut self,
        source: &FakePullRequestSource,
        thread: &str,
        answer: FetchedPullRequest,
    ) {
        let number = answer.requested.number;
        let title = answer.display.title.clone();
        source.push_ok(&key(number), answer);
        let mut client = self.client();
        self.send_link(thread, number);
        loop {
            let PullRequestsReply::Thread(view) = self.pull_requests(thread) else {
                panic!("a thread view was expected");
            };
            let fetched = view.links.iter().any(|link| {
                link.link.pull_request.number == number
                    && link.state.is_some()
                    && link.title.as_deref() == title.as_ref().map(|title| title.as_str())
            });
            if fetched {
                return;
            }
            client
                .until("a pull request change", |event| {
                    matches!(event, workbench_protocol::events::UiEvent::PullRequests(_))
                        .then_some(())
                })
                .await;
        }
    }

    /// The same read through the desktop boundary and the Web boundary, which must agree.
    async fn read_both(&self, query: Query) -> ReplyResult {
        let envelope = RequestEnvelope {
            request_id: RequestId::new("read").unwrap(),
            session_id: SessionId::new("session").unwrap(),
            body: RequestBody::Query(query),
        };
        let desktop = self.backend.request(
            envelope.clone(),
            Provenance::human(Surface::Cli, ClientId::new("client").unwrap()),
        );
        let session = WebSession {
            session_id: SessionId::new("session").unwrap(),
            client_id: ClientId::new("web").unwrap(),
        };
        let context = IngressContext::unverified(Provenance::human(
            Surface::Web,
            ClientId::new("web").unwrap(),
        ));
        let web = self
            .backend
            .handle_request(&session, envelope, context)
            .await;
        // A lane's activity time moves while its runs work; the report a read shows does not.
        let shown = |result: &ReplyResult| match result {
            ReplyResult::Success(ReplyPayload::Query(QueryReply::Lanes(
                workbench_protocol::namespaces::LanesReply::Lane(detail),
            ))) => serde_json::to_value(&detail.latest_report).unwrap(),
            other => serde_json::to_value(other).unwrap(),
        };
        assert_eq!(shown(&desktop.result), shown(&web.result));
        desktop.result
    }

    async fn lane_read(&self, lane_id: &str) -> ReplyResult {
        self.read_both(Query::Lanes(LanesQuery::GetLane {
            lane_id: workbench_protocol::lane_attention::LaneId::new(lane_id).unwrap(),
        }))
        .await
    }

    /// The context of a group asked in the conversation `thread`.
    async fn context_read(&self, thread: &str, group_id: &str) -> ReplyResult {
        self.read_both(Query::Questions(QuestionsQuery::GetQuestionGroupContext(
            QuestionGroupContextQuery {
                thread: ThreadId::new(thread).unwrap(),
                group_id: QuestionGroupId::new(group_id).unwrap(),
            },
        )))
        .await
    }

    /// Every request the model got from `run` begins with the request before it.
    fn assert_append_only(&self, run: RunId) {
        let texts = self.model.texts.lock().unwrap()[&run.to_string()].clone();
        assert!(texts.len() > 1, "{run} was asked once");
        let mut previous: Vec<Value> = Vec::new();
        for text in texts {
            let sent: Vec<Value> = serde_json::from_str(&text).unwrap();
            assert!(sent.starts_with(&previous), "{run}: a sent message changed");
            previous = sent;
        }
    }
}

/// A visual Worker delegated by `lane_root` renders each file and finishes; the artifact ids
/// are returned in the order of the files.
async fn capture(core: &mut Core, lane_root: RunId, tag: &str, files: &[&str]) -> Vec<String> {
    let marker = format!("capture-marker-{tag}");
    let mut calls: VecDeque<ContentBlock> = files
        .iter()
        .enumerate()
        .map(|(at, path)| {
            tool(
                &format!("render-{tag}-{at}"),
                "render_artifact",
                json!({"path": path, "title": path}),
            )
        })
        .collect();
    calls.push_back(tool(
        &format!("rendered-{tag}"),
        "finish",
        json!({"result": "captured"}),
    ));
    core.model
        .unstarted
        .lock()
        .unwrap()
        .push((marker.clone(), calls));
    core.call(
        lane_root,
        &format!("delegate-{tag}"),
        "delegate",
        json!({"target": {"role": "worker", "category": "visual"}, "prompt": marker}),
    )
    .await;
    let mut ids = Vec::new();
    for at in 0..files.len() {
        let output = core.returned(&format!("render-{tag}-{at}")).await;
        let value: Value = serde_json::from_str(&output).unwrap();
        ids.push(value["artifact_id"].as_str().unwrap().to_owned());
    }
    ids
}

fn open_lane(core: &Core, lead: RunId, key: &str) -> runtime::lanes::LaneOpened {
    core.boot.runtime.open_lane(lead, key, brief()).unwrap()
}

impl World {
    async fn open() -> Self {
        let source = Arc::new(FakePullRequestSource::new());
        let mut core = open_tracking(source.clone()).await;
        let root = core._dir.path().canonicalize().unwrap();
        std::fs::write(root.join("shot.png"), PNG).unwrap();
        std::fs::write(root.join("page.html"), "<p>page</p>").unwrap();
        std::fs::write(root.join("other.html"), "<p>other</p>").unwrap();

        let lead = core.start_lead();
        core.phase(&[lead], AgentRunPhase::Waiting).await;
        let l1 = open_lane(&core, lead, "refs-l1");
        core.phase(&[l1.root_run_id], AgentRunPhase::Waiting).await;
        let l2 = open_lane(&core, lead, "refs-l2");
        core.phase(&[l2.root_run_id], AgentRunPhase::Waiting).await;

        let mine = capture(&mut core, l1.root_run_id, "l1", &["shot.png", "page.html"]).await;
        let other = capture(&mut core, l2.root_run_id, "l2", &["other.html"]).await;
        core.link(&source, &l1.thread_id, fetched(7)).await;
        core.link(&source, &l2.thread_id, fetched(8)).await;

        let mut world = Self {
            core,
            source,
            lead,
            l1,
            l2,
            png: mine[0].clone(),
            html: mine[1].clone(),
            other: other[0].clone(),
        };
        let refs = world.refs();
        world.report("report-1", refs).await;
        world
    }

    /// The eight references of L1's first report: its PNG and HTML, L2's artifact, an unknown
    /// id, its own pull request, L2's, a path and a url.
    fn refs(&self) -> Value {
        json!([
            {"kind": "artifact", "id": self.png},
            {"kind": "artifact", "id": self.html},
            {"kind": "artifact", "id": self.other},
            {"kind": "artifact", "id": UNKNOWN_ARTIFACT},
            {"kind": "pull_request", "repo": "owner/repo", "number": 7},
            {"kind": "pull_request", "repo": "owner/repo", "number": 8},
            {"kind": "path", "path": "docs/out.txt"},
            {"kind": "url", "url": "https://example.invalid/page"},
        ])
    }

    /// L1's root reports `refs`; returns once the lead was offered the notice.
    async fn report(&mut self, call_id: &str, refs: Value) {
        self.core
            .call(
                self.l1.root_run_id,
                call_id,
                "lane_report",
                json!({"status": "ready", "summary": REPORT, "artifact_refs": refs}),
            )
            .await;
        self.core.drive(LEAD).await;
    }

    /// `run` asks one non-blocking question.
    async fn ask(&mut self, run: RunId, call_id: &str, body: &str) -> event_bus::UserQuestion {
        self.core
            .call(
                run,
                call_id,
                "ask_user",
                json!({"title": body, "questions": [{"heading": "Scope", "body": body, "blocking": false}]}),
            )
            .await;
        self.core.asked(body).await
    }
}

/// Replaces what differs between two runs of the same scenario. Each value was read back from
/// storage; longer values are replaced first, so none is cut by a shorter one.
#[derive(Default)]
struct Normalize(Vec<(String, String)>);

impl Normalize {
    fn value(&mut self, value: impl ToString, token: &str) {
        self.0.push((value.to_string(), format!("<{token}>")));
    }

    fn revision(&mut self, field: &str, value: u64) {
        self.0.push((
            format!("\"{field}\":{value}"),
            format!("\"{field}\":\"<{field}>\""),
        ));
    }

    fn apply(&self, output: &str) -> String {
        let mut values = self.0.clone();
        values.sort_by_key(|(value, _)| std::cmp::Reverse(value.len()));
        values
            .iter()
            .fold(output.to_owned(), |text, (value, token)| {
                text.replace(value, token)
            })
    }
}

const BASELINE: &str = "tests/lane_delivery/d7_baseline.json";

/// Compares the four tool results with the ones recorded on the base commit, before the reads
/// resolved anything. `EVORCH_D7_RECORD=1` records them instead.
fn check_baseline(results: &[(&str, String)]) {
    let path = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join(BASELINE);
    if std::env::var_os("EVORCH_D7_RECORD").is_some() {
        let head = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(path.parent().unwrap())
            .output()
            .unwrap();
        let mut recorded = serde_json::Map::new();
        recorded.insert(
            "base".into(),
            String::from_utf8(head.stdout).unwrap().trim().into(),
        );
        for (name, output) in results {
            recorded.insert((*name).into(), output.clone().into());
        }
        let text = serde_json::to_string_pretty(&Value::Object(recorded)).unwrap();
        std::fs::write(path, text + "\n").unwrap();
        return;
    }
    let recorded: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    for (name, output) in results {
        assert_eq!(output, recorded[*name].as_str().unwrap(), "{name}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_tool_results_and_sent_history_do_not_change_with_the_references() {
    let mut world = World::open().await;
    let (lead, root) = (world.lead, world.l1.root_run_id);
    let lane = world.l1.lane_id.clone();
    let thread = world.l1.thread_id.clone();

    let q1 = world.ask(root, "q1", "Which scope first?").await;
    world.core.lane_read(&lane).await;
    let ReplyResult::Error(hidden) = world.core.context_read(&thread, &q1.group_id).await else {
        panic!("a question for the lead has no context for the person");
    };
    assert_eq!(hidden.code, workbench_protocol::ErrorCode::NotFound);
    let t1 = world
        .core
        .call(lead, "t1", "lane_questions", json!({}))
        .await;

    world.core.lane_read(&lane).await;
    let t2 = world
        .core
        .call(
            lead,
            "t2",
            "lane_answer",
            json!({
                "group_id": q1.group_id,
                "management_revision": q1.management_revision.unwrap(),
                "routing_revision": q1.routing_revision,
                "operation_id": "d7-route",
                "action": {"kind": "route_to_user", "note": "your call"},
            }),
        )
        .await;
    world.core.lane_read(&lane).await;
    world.core.context_read(&thread, &q1.group_id).await;

    let q2 = world.ask(root, "q2", "Which scope second?").await;
    world.core.lane_read(&lane).await;
    world.core.context_read(&thread, &q1.group_id).await;
    let t3 = world
        .core
        .call(
            lead,
            "t3",
            "lane_answer",
            json!({
                "group_id": q2.group_id,
                "management_revision": q2.management_revision.unwrap(),
                "routing_revision": q2.routing_revision,
                "operation_id": "d7-answer",
                "action": {"kind": "answer", "answers": [{"question_id": q2.id, "text": ANSWER}]},
            }),
        )
        .await;

    // Q3: the lane root's own delegated Worker asks, and the root answers it.
    world.core.model.unstarted.lock().unwrap().push((
        "asking-worker-marker".into(),
        VecDeque::from([tool(
            "q3",
            "ask_user",
            json!({"title": "Which scope third?", "questions": [{"heading": "Scope", "body": "Which scope third?"}]}),
        )]),
    ));
    world
        .core
        .call(
            root,
            "delegate-asking",
            "delegate",
            json!({"target": {"role": "worker"}, "prompt": "asking-worker-marker", "background": true}),
        )
        .await;
    let q3 = world.core.asked("Which scope third?").await;
    world.core.lane_read(&lane).await;
    world.core.context_read(&thread, &q1.group_id).await;
    let t4 = world
        .core
        .call(
            root,
            "t4",
            "answer_subagent_question",
            json!({"group_id": q3.group_id, "answers": [{"question_id": q3.id, "answer": ANSWER}]}),
        )
        .await;

    let mut normalize = Normalize::default();
    normalize.value(lead, "lead-run");
    for (name, lane) in [("l1", &world.l1), ("l2", &world.l2)] {
        normalize.value(&lane.lane_id, &format!("{name}-lane"));
        normalize.value(&lane.thread_id, &format!("{name}-thread"));
        normalize.value(lane.root_run_id, &format!("{name}-run"));
    }
    normalize.value(&q3.run_id, "worker-run");
    for (name, asked) in [("q1", &q1), ("q2", &q2), ("q3", &q3)] {
        let stored = world
            .core
            .boot
            .runtime
            .user_question_group(&asked.group_id)
            .unwrap()
            .unwrap();
        for question in stored {
            normalize.value(&question.id, &format!("{name}-id"));
            normalize.value(&question.group_id, &format!("{name}-group"));
            normalize.value(question.created_at_ns, &format!("{name}-at"));
            normalize.revision("routing_revision", question.routing_revision);
            if let Some(revision) = question.management_revision {
                normalize.revision("management_revision", revision);
            }
        }
    }
    let results = [("t1", t1), ("t2", t2), ("t3", t3), ("t4", t4)]
        .map(|(name, output)| (name, normalize.apply(&output)));
    for (name, output) in &results {
        for key in ["\"resolution\"", "\"metadata\"", "\"card\""] {
            assert!(!output.contains(key), "{name} carries {key}");
        }
    }
    check_baseline(&results);
    world.core.assert_append_only(lead);
    world.core.assert_append_only(root);
    let World { mut core, .. } = world;
    core.boot.shutdown().await.unwrap();
}
