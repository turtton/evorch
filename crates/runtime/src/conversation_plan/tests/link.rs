//! A delegated run and its leaf of the delegating root's plan.
//!
//! The scripted model routes each run by the first words of its prompt and holds a child at
//! a gate the test opens, so every state of a child is reached by an explicit step, and the
//! leaf is awaited through the plan change events the runtime publishes after commit.
use super::*;
use crate::escalation_review::support::SingleQuestion as _;
use crate::escalation_review::support::{
    ScriptedModel, text_response, tool_response, tool_responses,
};
use event_bus::{ConversationPlanEvent, EventKind, PlanChangeCause, PlanTaskStatus};
use storage::conversation_plan::{
    PlanLinkBind, PlanLinkKind, PlanLinkSource, PlanLinkTarget, PlanUpdate, plan_id_for_thread,
};

pub(super) const THREAD: &str = "link-thread";
const CANARY: &str = "LINKCANARY-b71c";

pub(super) struct World {
    _dir: tempfile::TempDir,
    pub(super) storage: storage::Storage,
    pub(super) config: storage::StorageConfig,
    pub(super) runtime: AgentRuntime,
    pub(super) model: Arc<ScriptedModel>,
    pub(super) events: event_bus::EventReceiver,
}

impl World {
    pub(super) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("link.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let (runtime, model, events) = Self::runtime(&config, &storage, true);
        Self {
            _dir: dir,
            storage,
            config,
            runtime,
            model,
            events,
        }
    }

    fn runtime(
        config: &storage::StorageConfig,
        storage: &storage::Storage,
        with_store: bool,
    ) -> (AgentRuntime, Arc<ScriptedModel>, event_bus::EventReceiver) {
        let bus = Arc::new(event_bus::EventBus::new(4096));
        let events = bus.subscribe();
        let model = Arc::new(ScriptedModel::new([]));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(::tools::ToolExecutor::new(bus)),
            model.clone(),
        )
        .with_sequential_run_ids();
        let runtime = if with_store {
            runtime.with_run_store(crate::RunStore::open(config, storage.handle()).unwrap())
        } else {
            runtime
        };
        (runtime, model, events)
    }

    fn handle(&self) -> storage::StorageHandle {
        self.storage.handle()
    }

    pub(super) async fn script(&self, marker: &str, responses: Vec<ChatResponse>) {
        self.model
            .add_keyed(marker, responses.into_iter().map(Ok))
            .await;
    }

    pub(super) async fn gate(&self, marker: &str) -> Arc<Notify> {
        let gate = Arc::new(Notify::new());
        self.model.gate_key(marker, gate.clone()).await;
        gate
    }

    pub(super) fn start_root(&self) -> RunId {
        self.runtime
            .delegate_chat(
                THREAD,
                Role::Orchestrator,
                "ROOT start".into(),
                RunConfig {
                    conversation: true,
                    ..Default::default()
                },
            )
            .unwrap()
    }

    pub(super) fn task_id(n: u32) -> String {
        format!("{}:{n}", plan_id_for_thread(THREAD))
    }

    pub(super) fn status(&self, task: &str) -> Option<PlanTaskStatus> {
        self.runtime
            .conversation_plan_task(THREAD, task)
            .unwrap()
            .node
            .status
    }

    pub(super) fn revision(&self) -> u64 {
        self.runtime
            .conversation_plan_summary(THREAD)
            .unwrap()
            .revision
    }

    /// Waits until `task` holds `want`: the state is read first, and then after each plan
    /// change event, so a change committed at any point is seen.
    pub(super) async fn leaf_is(&mut self, task: &str, want: PlanTaskStatus) {
        loop {
            if self
                .runtime
                .conversation_plan_task(THREAD, task)
                .is_ok_and(|read| read.node.status == Some(want))
            {
                return;
            }
            loop {
                let event = self.events.recv().await.expect("the bus stays open");
                if matches!(event.kind, EventKind::ConversationPlan(_)) {
                    break;
                }
            }
        }
    }

    fn causes(&self) -> Vec<PlanChangeCause> {
        self.runtime
            .conversation_plan_history(THREAD, None, None)
            .unwrap()
            .entries
            .into_iter()
            .map(|entry| {
                let ConversationPlanEvent::Changed { cause, .. } = entry.event.unwrap();
                cause
            })
            .collect()
    }

    /// The requests of the run whose first user text starts with `marker`.
    pub(super) async fn requests_of(&self, marker: &str) -> Vec<Vec<Message>> {
        self.model
            .observed()
            .await
            .into_iter()
            .filter(|messages| first_user_text(messages).is_some_and(|t| t.starts_with(marker)))
            .collect()
    }
}

fn first_user_text(messages: &[Message]) -> Option<String> {
    messages
        .iter()
        .find(|message| message.role == providers::Role::User)
        .and_then(|message| {
            message.content.iter().find_map(|block| match block {
                ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
        })
}

/// The text and error flag of the result a request carries for `call_id`.
fn result_of(messages: &[Message], call_id: &str) -> Option<(String, bool)> {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
            } if tool_call_id == call_id => Some((
                content
                    .iter()
                    .filter_map(|item| match item {
                        providers::ToolResultContent::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>(),
                *is_error,
            )),
            _ => None,
        })
}

pub(super) fn delegate(id: &str, prompt: &str, extra: Value) -> ChatResponse {
    let mut input = json!({"target":{"role":"worker"},"prompt":prompt});
    for (key, value) in extra.as_object().unwrap() {
        input[key] = value.clone();
    }
    tool_response(id, "delegate", input)
}

pub(super) fn plan_add(id: &str, revision: u64, operations: Value) -> ChatResponse {
    tool_response(
        id,
        "plan_update",
        json!({"expected_revision":revision,"operations":operations}),
    )
}

pub(super) fn done() -> ChatResponse {
    text_response("done", FinishReason::Stop)
}

/// A `plan_update` that fills an empty plan with one open top-level leaf per title, numbered
/// from 1: the leaves a `delegate` then names with `plan_task_id`.
pub(super) fn add_leaves(id: &str, titles: &[&str]) -> ChatResponse {
    let operations: Vec<Value> = titles
        .iter()
        .enumerate()
        .map(|(n, title)| json!({"op":"add","client_ref":format!("t{n}"),"title":title}))
        .collect();
    plan_add(id, 0, Value::Array(operations))
}

#[tokio::test]
async fn a_background_child_gets_a_leaf_that_follows_it_and_a_redelivery_adds_nothing() {
    let mut w = World::new();
    let gate = w.gate("CHILD-A").await;
    w.script(
        "ROOT",
        vec![
            add_leaves("p1", &["explore"]),
            delegate(
                "d1",
                "CHILD-A work",
                json!({"background":true,"plan_task_id":World::task_id(1)}),
            ),
            done(),
        ],
    )
    .await;
    w.script(
        "CHILD-A",
        vec![text_response("child result", FinishReason::Stop)],
    )
    .await;
    let root = w.start_root();
    w.runtime.wait(root).await.unwrap();
    let leaf = World::task_id(1);
    // The root's turn is over, but the leaf is not left `interrupted` under a live child.
    w.leaf_is(&leaf, PlanTaskStatus::InProgress).await;
    let detail = w
        .runtime
        .conversation_plan_task(THREAD, &leaf)
        .unwrap()
        .node;
    assert_eq!((detail.title.as_str(), detail.parent_id), ("explore", None));
    assert!(detail.result.is_empty() && detail.blocker.is_empty());
    gate.notify_one();
    w.leaf_is(&leaf, PlanTaskStatus::Completed).await;
    let causes = w.causes();
    assert_eq!(causes[0], PlanChangeCause::ModelUpdate);
    assert!(
        causes[1..]
            .iter()
            .all(|c| *c == PlanChangeCause::RuntimeLink)
    );
    let (revision, events) = (
        w.revision(),
        w.handle()
            .conversation_plan_history(THREAD, None, None)
            .unwrap()
            .entries
            .len(),
    );
    let child = RunId::new(2);
    w.runtime.project_delegate_link(child);
    w.runtime.project_delegate_link(child);
    assert_eq!(w.revision(), revision, "a redelivery is not a revision");
    assert_eq!(
        w.runtime
            .conversation_plan_history(THREAD, None, None)
            .unwrap()
            .entries
            .len(),
        events
    );
}

#[tokio::test]
async fn a_foreground_child_leaves_its_leaf_completed_before_the_parent_reads_the_result() {
    let w = World::new();
    w.script(
        "ROOT",
        vec![
            add_leaves("p1", &["review"]),
            delegate(
                "d1",
                "CHILD-B work",
                json!({"plan_task_id":World::task_id(1)}),
            ),
            tool_response("read", "plan_read", json!({"view":"tree"})),
            done(),
        ],
    )
    .await;
    w.script(
        "CHILD-B",
        vec![text_response("child-output", FinishReason::Stop)],
    )
    .await;
    let root = w.start_root();
    w.runtime.wait(root).await.unwrap();
    let root_requests = w.requests_of("ROOT").await;
    let last = root_requests.last().unwrap();
    let (delegated, error) = result_of(last, "d1").unwrap();
    assert!(!error && delegated.contains("child-output"));
    assert!(
        !delegated.contains(&World::task_id(1)) && !delegated.contains("plan"),
        "the return value says nothing of the plan: {delegated}"
    );
    let (read, _) = result_of(last, "read").unwrap();
    let tree: Value = serde_json::from_str(&read).unwrap();
    assert_eq!(tree["nodes"][0]["title"], "review");
    assert_eq!(tree["nodes"][0]["status"], "completed");
}

#[tokio::test]
async fn parallel_children_each_keep_their_own_leaf_and_finish_in_any_order() {
    let mut w = World::new();
    let first = w.gate("CHILD-1").await;
    let second = w.gate("CHILD-2").await;
    w.script(
        "ROOT",
        vec![
            add_leaves("p1", &["one", "two"]),
            tool_responses([
                (
                    "d1",
                    "delegate",
                    json!({"target":{"role":"worker"},"prompt":"CHILD-1 a","plan_task_id":World::task_id(1)}),
                ),
                (
                    "d2",
                    "delegate",
                    json!({"target":{"role":"worker"},"prompt":"CHILD-2 b","plan_task_id":World::task_id(2)}),
                ),
            ]),
            tool_response("read", "plan_read", json!({"view":"tree"})),
            done(),
        ],
    )
    .await;
    w.script(
        "CHILD-1",
        vec![text_response("one done", FinishReason::Stop)],
    )
    .await;
    w.script(
        "CHILD-2",
        vec![text_response("two done", FinishReason::Stop)],
    )
    .await;
    let root = w.start_root();
    let (one, two) = (World::task_id(1), World::task_id(2));
    w.leaf_is(&one, PlanTaskStatus::InProgress).await;
    w.leaf_is(&two, PlanTaskStatus::InProgress).await;
    second.notify_one();
    w.leaf_is(&two, PlanTaskStatus::Completed).await;
    assert_eq!(w.status(&one), Some(PlanTaskStatus::InProgress));
    first.notify_one();
    w.runtime.wait(root).await.unwrap();
    let requests = w.requests_of("ROOT").await;
    let (read, _) = result_of(requests.last().unwrap(), "read").unwrap();
    let tree: Value = serde_json::from_str(&read).unwrap();
    let statuses: Vec<_> = tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["status"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(statuses, ["completed", "completed"]);
}

#[tokio::test]
async fn a_child_that_ends_badly_leaves_a_state_and_no_text_of_its_error() {
    let table = [
        ("failed", PlanTaskStatus::Blocked),
        ("cancelled", PlanTaskStatus::Interrupted),
        ("stopped", PlanTaskStatus::Interrupted),
    ];
    for (how, expected) in table {
        let mut w = World::new();
        let gate = w.gate("CHILD-E").await;
        w.script(
            "ROOT",
            vec![
                add_leaves("p1", &["risky"]),
                delegate(
                    "d1",
                    "CHILD-E work",
                    json!({"background":true,"plan_task_id":World::task_id(1)}),
                ),
                done(),
            ],
        )
        .await;
        w.model
            .add_keyed(
                "CHILD-E",
                [Err(RuntimeError::Model {
                    reason: "ERRORCANARY-77".into(),
                })],
            )
            .await;
        let root = w.start_root();
        w.runtime.wait(root).await.unwrap();
        let leaf = World::task_id(1);
        w.leaf_is(&leaf, PlanTaskStatus::InProgress).await;
        let child = RunId::new(2);
        match how {
            "failed" => gate.notify_one(),
            "cancelled" => w.runtime.cancel(child).unwrap(),
            _ => w.runtime.stop(child, crate::StopScope::SelfOnly).unwrap(),
        }
        let _ = w.runtime.wait(child).await;
        w.leaf_is(&leaf, expected).await;
        let detail = w
            .runtime
            .conversation_plan_task(THREAD, &leaf)
            .unwrap()
            .node;
        assert!(
            detail.result.is_empty() && detail.blocker.is_empty(),
            "{how}: {detail:?}"
        );
        let history = format!(
            "{:?}",
            w.runtime
                .conversation_plan_history(THREAD, None, None)
                .unwrap()
        );
        assert!(!history.contains("ERRORCANARY"), "{how}");
    }
}

#[tokio::test]
async fn an_interactive_child_is_completed_at_its_turn_and_running_again_after_a_message() {
    let mut w = World::new();
    let second_turn = w.gate("FOLLOW").await;
    w.script(
        "ROOT",
        vec![
            add_leaves("p1", &["talk"]),
            delegate(
                "d1",
                "CHILD-I work",
                json!({"background":true,"interactive":true,"plan_task_id":World::task_id(1)}),
            ),
            done(),
        ],
    )
    .await;
    w.script(
        "CHILD-I",
        vec![
            text_response("first turn", FinishReason::Stop),
            text_response("second turn", FinishReason::Stop),
        ],
    )
    .await;
    let root = w.start_root();
    w.runtime.wait(root).await.unwrap();
    let leaf = World::task_id(1);
    w.leaf_is(&leaf, PlanTaskStatus::Completed).await;
    let child = RunId::new(2);
    // The next turn is held at the model, so the state between turns can be read.
    let gate = w.gate("CHILD-I").await;
    w.runtime.send_message(child, "FOLLOW up".into()).unwrap();
    w.leaf_is(&leaf, PlanTaskStatus::InProgress).await;
    gate.notify_one();
    second_turn.notify_one();
    w.leaf_is(&leaf, PlanTaskStatus::Completed).await;
    w.runtime.cancel(child).unwrap();
}

#[tokio::test]
async fn changing_a_tracked_leaf_to_another_state_ends_the_tracking_for_good() {
    let mut w = World::new();
    let gate = w.gate("CHILD-M").await;
    w.script(
        "ROOT",
        vec![
            add_leaves("p1", &["managed"]),
            delegate(
                "d1",
                "CHILD-M work",
                json!({"background":true,"plan_task_id":World::task_id(1)}),
            ),
            done(),
        ],
    )
    .await;
    w.script("CHILD-M", vec![text_response("fin", FinishReason::Stop)])
        .await;
    let root = w.start_root();
    w.runtime.wait(root).await.unwrap();
    let leaf = World::task_id(1);
    w.leaf_is(&leaf, PlanTaskStatus::InProgress).await;
    let edit = |status: Option<PlanTaskStatus>, title: Option<&str>| PlanUpdate {
        thread_id: THREAD.into(),
        expected_revision: w.revision(),
        source_run_id: None,
        operations: vec![PlanOperation::Update {
            task: TaskRef::Id(leaf.clone()),
            title: title.map(str::to_owned),
            description: Some("my notes".into()),
            result: None,
            blocker: None,
            weight: None,
            status,
        }],
    };
    // The same state and other fields: still followed.
    w.handle()
        .update_conversation_plan(edit(Some(PlanTaskStatus::InProgress), Some("renamed")))
        .unwrap();
    assert!(w.handle().conversation_plan_links(THREAD).unwrap()[0].active);
    // Another state: the manual value wins and the late notice is dropped.
    w.handle()
        .update_conversation_plan(edit(Some(PlanTaskStatus::Blocked), None))
        .unwrap();
    gate.notify_one();
    w.runtime.wait(RunId::new(2)).await.unwrap();
    w.runtime.project_delegate_link(RunId::new(2));
    assert_eq!(w.status(&leaf), Some(PlanTaskStatus::Blocked));
    let links = w.handle().conversation_plan_links(THREAD).unwrap();
    assert!(links.iter().all(|link| !link.active));
    let node = w
        .runtime
        .conversation_plan_task(THREAD, &leaf)
        .unwrap()
        .node;
    assert_eq!(
        (node.title.as_str(), node.description.as_str()),
        ("renamed", "my notes")
    );
}

#[tokio::test]
async fn the_end_of_the_roots_turn_keeps_a_tracked_leaf_and_interrupts_a_manual_one() {
    let mut w = World::new();
    let gate = w.gate("CHILD-R").await;
    w.script(
        "ROOT",
        vec![
            plan_add(
                "p1",
                0,
                json!([
                    {"op":"add","client_ref":"m","title":"by hand","status":"in_progress"},
                    {"op":"add","client_ref":"t","title":"tracked"}
                ]),
            ),
            delegate(
                "d1",
                "CHILD-R work",
                json!({"background":true,"plan_task_id":World::task_id(2)}),
            ),
            done(),
        ],
    )
    .await;
    w.script("CHILD-R", vec![text_response("fin", FinishReason::Stop)])
        .await;
    let root = w.start_root();
    w.runtime.wait(root).await.unwrap();
    let (manual, tracked) = (World::task_id(1), World::task_id(2));
    w.leaf_is(&tracked, PlanTaskStatus::InProgress).await;
    assert_eq!(w.status(&manual), Some(PlanTaskStatus::Interrupted));
    gate.notify_one();
    w.leaf_is(&tracked, PlanTaskStatus::Completed).await;
    assert_eq!(w.status(&manual), Some(PlanTaskStatus::Interrupted));
}

#[tokio::test]
async fn a_named_leaf_is_followed_without_a_second_one_and_keeps_its_title() {
    let mut w = World::new();
    let gate = w.gate("CHILD-N").await;
    let leaf = World::task_id(1);
    w.script(
        "ROOT",
        vec![
            plan_add(
                "p1",
                0,
                json!([{"op":"add","client_ref":"m","title":"mine","weight":5}]),
            ),
            delegate(
                "d1",
                "CHILD-N work",
                json!({"background":true,"name":"ignored","plan_task_id":leaf}),
            ),
            done(),
        ],
    )
    .await;
    w.script("CHILD-N", vec![text_response("fin", FinishReason::Stop)])
        .await;
    let root = w.start_root();
    w.runtime.wait(root).await.unwrap();
    w.leaf_is(&leaf, PlanTaskStatus::InProgress).await;
    gate.notify_one();
    w.leaf_is(&leaf, PlanTaskStatus::Completed).await;
    let tree = w
        .runtime
        .conversation_plan_tree(THREAD, None, None)
        .unwrap();
    assert_eq!(tree.nodes.len(), 1);
    assert_eq!(tree.nodes[0].title, "mine");
    assert_eq!(tree.nodes[0].weight.get(), 5);
}

#[tokio::test]
async fn a_bad_plan_task_id_is_refused_before_any_child_starts_and_leaks_nothing() {
    let mut w = World::new();
    // Another conversation's leaf, which must stay invisible to this one.
    let other = "other-thread";
    w.handle()
        .update_conversation_plan(PlanUpdate {
            thread_id: other.into(),
            expected_revision: 0,
            source_run_id: None,
            operations: vec![PlanOperation::Add {
                client_ref: "o".into(),
                parent: None,
                position: None,
                title: "CANARY-OTHER-PLAN".into(),
                description: None,
                weight: None,
                status: None,
            }],
        })
        .unwrap();
    let foreign = format!("{}:1", plan_id_for_thread(other));
    let gate = w.gate("CHILD-OK").await;
    let (parent, completed, open) = (World::task_id(1), World::task_id(3), World::task_id(4));
    let bad = |n: u32, id: &str| {
        delegate(
            &format!("bad{n}"),
            &format!("CHILD-BAD-{n} must not start"),
            json!({"background":true,"plan_task_id":id}),
        )
    };
    w.script(
        "ROOT",
        vec![
            plan_add(
                "p1",
                0,
                json!([
                    {"op":"add","client_ref":"p","title":"CANARY-OWN-PARENT"},
                    {"op":"add","client_ref":"c","parent":{"ref":"p"},"title":"child of parent"},
                    {"op":"add","client_ref":"d","title":"finished","status":"completed"},
                    {"op":"add","client_ref":"o","title":"open"}
                ]),
            ),
            delegate(
                "ok",
                "CHILD-OK work",
                json!({"background":true,"plan_task_id":open}),
            ),
            bad(1, &World::task_id(99)),
            bad(2, &foreign),
            bad(3, &parent),
            bad(4, &completed),
            bad(5, &open),
            done(),
        ],
    )
    .await;
    w.script("CHILD-OK", vec![text_response("fin", FinishReason::Stop)])
        .await;
    let root = w.start_root();
    w.runtime.wait(root).await.unwrap();
    w.leaf_is(&open, PlanTaskStatus::InProgress).await;
    let requests = w.requests_of("ROOT").await;
    let last = requests.last().unwrap();
    for n in 1..=5 {
        let (text, error) = result_of(last, &format!("bad{n}")).unwrap();
        assert!(error, "bad{n} was accepted: {text}");
        assert!(
            text.contains("plan_task_id") && text.contains("nothing was started"),
            "{text}"
        );
        for secret in ["CANARY-OTHER-PLAN", "CANARY-OWN-PARENT", "child of parent"] {
            assert!(!text.contains(secret), "bad{n} leaked {secret}: {text}");
        }
    }
    for n in 1..=5 {
        assert!(
            w.requests_of(&format!("CHILD-BAD-{n}")).await.is_empty(),
            "a child for bad{n} started"
        );
    }
    let links = w.handle().conversation_plan_links(THREAD).unwrap();
    assert_eq!(links.len(), 1, "{links:?}");
    assert_eq!(
        w.runtime
            .conversation_plan_tree(THREAD, None, None)
            .unwrap()
            .nodes
            .len(),
        4
    );
    gate.notify_one();
}

#[tokio::test]
async fn a_child_cannot_reach_the_parents_plan_and_hears_nothing_of_it() {
    let w = World::new();
    let leaf = World::task_id(1);
    w.script(
        "ROOT",
        vec![
            plan_add(
                "p1",
                0,
                json!([{"op":"add","client_ref":"m","title":CANARY,"description":CANARY}]),
            ),
            delegate(
                "d1",
                "CHILD-P work",
                json!({"name":"isolated","plan_task_id":leaf}),
            ),
            done(),
        ],
    )
    .await;
    w.script(
        "CHILD-P",
        vec![
            tool_response(
                "forged",
                "plan_update",
                json!({"expected_revision":1,"operations":[{"op":"update","task":{"id":leaf},"status":"completed"}]}),
            ),
            tool_response("forged-read", "plan_read", json!({"view":"tree"})),
            text_response("child final", FinishReason::Stop),
        ],
    )
    .await;
    let root = w.start_root();
    w.runtime.wait(root).await.unwrap();
    let child_requests = w.requests_of("CHILD-P").await;
    assert_eq!(child_requests.len(), 3);
    let first = serde_json::to_string(&child_requests[0]).unwrap();
    for hidden in [
        CANARY,
        "plan_task_id",
        &plan_id_for_thread(THREAD),
        "isolated",
    ] {
        assert!(
            !first.contains(hidden),
            "the child's first input holds {hidden}"
        );
    }
    let wire = serde_json::to_string(&child_requests).unwrap();
    assert!(!wire.contains(CANARY), "the plan text reached the child");
    for call in ["forged", "forged-read"] {
        let (text, error) = result_of(child_requests.last().unwrap(), call).unwrap();
        assert!(error && !text.contains(CANARY), "{call}: {text}");
    }
    // The child's forged completion changed nothing: the leaf is Completed because the child
    // finished, and every change after the first came from the runtime.
    assert_eq!(w.status(&leaf), Some(PlanTaskStatus::Completed));
    let causes = w.causes();
    assert_eq!(causes[0], PlanChangeCause::ModelUpdate);
    assert!(
        causes[1..]
            .iter()
            .all(|c| *c == PlanChangeCause::RuntimeLink)
    );
    let (returned, _) = result_of(w.requests_of("ROOT").await.last().unwrap(), "d1").unwrap();
    assert!(
        !returned.contains(CANARY)
            && !returned.contains(&leaf)
            && !returned.contains(&World::task_id(2)),
        "{returned}"
    );
}

// Given: an empty plan and a full one, a foreground and a background delegation
// When: the root delegates without `plan_task_id`
// Then: no leaf and no link are made, the plan does not move, nothing is reported for the plan
//       and the child runs and finishes normally
#[tokio::test]
async fn a_delegation_without_a_leaf_leaves_the_plan_alone_whatever_the_plan_holds() {
    for (full, background) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut w = World::new();
        let mut revision = 0;
        if full {
            let operations: Vec<PlanOperation> = (0..storage::conversation_plan::PLAN_MAX_NODES)
                .map(|n| PlanOperation::Add {
                    client_ref: format!("t{n}"),
                    parent: None,
                    position: None,
                    title: "task".into(),
                    description: None,
                    weight: None,
                    status: Some(PlanTaskStatus::Completed),
                })
                .collect();
            for chunk in operations.chunks(32) {
                revision = w
                    .handle()
                    .update_conversation_plan(PlanUpdate {
                        thread_id: THREAD.into(),
                        expected_revision: revision,
                        source_run_id: None,
                        operations: chunk.to_vec(),
                    })
                    .unwrap()
                    .revision;
            }
        }
        let nodes = w
            .runtime
            .conversation_plan_tree(THREAD, None, None)
            .unwrap()
            .nodes
            .len();
        w.script(
            "ROOT",
            vec![
                delegate(
                    "d1",
                    "CHILD-FULL work",
                    json!({"background":background,"name":"overflow"}),
                ),
                done(),
            ],
        )
        .await;
        w.script(
            "CHILD-FULL",
            vec![text_response("ran anyway", FinishReason::Stop)],
        )
        .await;
        let root = w.start_root();
        w.runtime.wait(root).await.unwrap();
        w.runtime.wait(RunId::new(2)).await.unwrap();
        let requests = w.requests_of("ROOT").await;
        let (returned, error) = result_of(requests.last().unwrap(), "d1").unwrap();
        assert!(!error, "{returned}");
        assert!(
            background || returned.contains("ran anyway"),
            "full={full}: {returned}"
        );
        assert_eq!(w.requests_of("CHILD-FULL").await.len(), 1);
        assert_eq!(
            w.revision(),
            revision,
            "full={full}: the plan was not touched"
        );
        assert_eq!(
            w.runtime
                .conversation_plan_tree(THREAD, None, None)
                .unwrap()
                .nodes
                .len(),
            nodes,
            "full={full}: no leaf was made"
        );
        assert!(
            w.handle()
                .conversation_plan_links(THREAD)
                .unwrap()
                .is_empty(),
            "full={full}: no link was made"
        );
        // Every event of the run is already on the bus: none of them is a plan diagnostic.
        for event in w.events.drain_pending_snapshot() {
            if let EventKind::Diagnostic(d) = event.kind {
                assert_ne!(d.code, "conversation_plan_link_failed", "{}", d.detail);
            }
        }
        // The projector has nothing to follow, so the child's end leaves the plan as it was.
        w.runtime.project_delegate_link(RunId::new(2));
        assert_eq!(w.revision(), revision);
    }
}

#[tokio::test]
async fn a_caller_with_no_plan_delegates_as_before_and_is_refused_a_named_leaf() {
    // A root that is not a conversation, and a conversation without a store.
    for conversation in [false, true] {
        let w = if conversation {
            let dir = tempfile::tempdir().unwrap();
            let config = storage::StorageConfig {
                db_path: dir.path().join("none.db"),
                ..Default::default()
            };
            let storage = storage::Storage::open(config.clone()).unwrap();
            let (runtime, model, events) = World::runtime(&config, &storage, false);
            World {
                _dir: dir,
                storage,
                config,
                runtime,
                model,
                events,
            }
        } else {
            World::new()
        };
        w.script(
            "ROOT",
            vec![
                delegate(
                    "named",
                    "CHILD-X named",
                    json!({"background":true,"plan_task_id":"p:1"}),
                ),
                delegate("plain", "CHILD-X plain", json!({"name":"plain"})),
                done(),
            ],
        )
        .await;
        w.script("CHILD-X", vec![text_response("fine", FinishReason::Stop)])
            .await;
        let root = w
            .runtime
            .delegate_chat(
                THREAD,
                Role::Orchestrator,
                "ROOT start".into(),
                RunConfig {
                    conversation,
                    ..Default::default()
                },
            )
            .unwrap();
        w.runtime.wait(root).await.unwrap();
        let requests = w.requests_of("ROOT").await;
        let last = requests.last().unwrap();
        let (named, error) = result_of(last, "named").unwrap();
        assert!(error && named.contains("nothing was started"), "{named}");
        let (plain, error) = result_of(last, "plain").unwrap();
        assert!(!error && plain.contains("fine"), "{plain}");
        assert_eq!(w.requests_of("CHILD-X").await.len(), 1);
        if w.runtime.has_run_store() {
            assert_eq!(
                w.runtime
                    .conversation_plan_summary(THREAD)
                    .unwrap()
                    .revision,
                0
            );
        }
    }
}

#[tokio::test]
async fn after_a_restart_a_leaf_whose_child_is_gone_is_interrupted_at_the_roots_turn_end() {
    let mut w = World::new();
    // The state a crash leaves: a link and a running leaf, and no run to follow.
    let bound = w
        .handle()
        .bind_conversation_plan_link(PlanLinkBind {
            thread_id: THREAD.into(),
            source: PlanLinkSource {
                kind: PlanLinkKind::Delegate,
                source_id: "run-4242".into(),
                parent_run_id: None,
                generation: 0,
            },
            target: PlanLinkTarget::Create {
                title: "lost".into(),
            },
            initial_status: PlanTaskStatus::InProgress,
            stamp: 0,
        })
        .unwrap();
    assert!(bound.changed);
    let leaf = World::task_id(1);
    w.script("ROOT", vec![done()]).await;
    let (runtime, model, events) = World::runtime(&w.config, &w.storage, true);
    w.runtime = runtime;
    w.model = model;
    w.events = events;
    w.script("ROOT", vec![done()]).await;
    let root = w.start_root();
    w.runtime.wait(root).await.unwrap();
    assert_eq!(w.status(&leaf), Some(PlanTaskStatus::Interrupted));
    assert_eq!(
        w.causes().last(),
        Some(&PlanChangeCause::RuntimeLink),
        "the settlement is the runtime following a link, not a turn-end interruption"
    );
}

#[tokio::test]
async fn a_saved_child_restored_by_a_message_is_followed_again_without_a_new_delegation() {
    saved_child_restored_by_a_message_is_followed_again(false).await;
}

// Given: a leaf that an earlier build created for a `delegate` without `plan_task_id`
// When: the saved child is restored by a message
// Then: the leaf is followed again like a named one: such links are neither migrated nor dropped
#[tokio::test]
async fn a_leaf_an_earlier_build_made_for_a_saved_child_is_followed_after_a_message_restores_it() {
    saved_child_restored_by_a_message_is_followed_again(true).await;
}

async fn saved_child_restored_by_a_message_is_followed_again(legacy: bool) {
    let mut w = World::new();
    let delegating = if legacy {
        delegate("d1", "CHILD-R work", json!({"background":true}))
    } else {
        delegate(
            "d1",
            "CHILD-R work",
            json!({"background":true,"plan_task_id":World::task_id(1)}),
        )
    };
    let mut script = vec![delegating, done()];
    if !legacy {
        script.insert(0, add_leaves("p1", &["saved"]));
    }
    w.script("ROOT", script).await;
    w.script("CHILD-R", vec![text_response("first", FinishReason::Stop)])
        .await;
    let root = w.start_root();
    w.runtime.wait(root).await.unwrap();
    let leaf = World::task_id(1);
    let child = RunId::new(2);
    w.runtime.wait(child).await.unwrap();
    if legacy {
        assert!(
            w.handle()
                .conversation_plan_links(THREAD)
                .unwrap()
                .is_empty()
        );
        // What the earlier build stored for the finished child: a created leaf, linked.
        w.handle()
            .bind_conversation_plan_link(PlanLinkBind {
                thread_id: THREAD.into(),
                source: PlanLinkSource {
                    kind: PlanLinkKind::Delegate,
                    source_id: child.to_string(),
                    parent_run_id: Some(root.to_string()),
                    generation: 0,
                },
                target: PlanLinkTarget::Create {
                    title: "worker run-2".into(),
                },
                initial_status: PlanTaskStatus::Completed,
                stamp: 0,
            })
            .unwrap();
    }
    w.leaf_is(&leaf, PlanTaskStatus::Completed).await;

    // A new runtime on the same storage has delegated nothing: only the saved link says that
    // the child has a leaf.
    let (runtime, model, events) = World::runtime(&w.config, &w.storage, true);
    w.runtime = runtime;
    w.model = model;
    w.events = events;
    w.script("ROOT", vec![done()]).await;
    w.runtime
        .resume_chat(
            root,
            RunConfig {
                conversation: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(w.status(&leaf), Some(PlanTaskStatus::Completed));
    let sender = w.runtime.clone();
    let again = |text: &str| {
        sender
            .send_agent_message(root, child, event_bus::AgentMessageKind::Send, text, None)
            .unwrap()
    };
    let second = w.gate("CHILD-R").await;
    w.script("CHILD-R", vec![text_response("second", FinishReason::Stop)])
        .await;
    again("again one");
    w.leaf_is(&leaf, PlanTaskStatus::InProgress).await;
    second.notify_one();
    w.leaf_is(&leaf, PlanTaskStatus::Completed).await;
    w.runtime.wait(child).await.unwrap();

    // The next turn of the same saved child ends badly.
    let third = w.gate("CHILD-R").await;
    w.model
        .add_keyed(
            "CHILD-R",
            [Err(RuntimeError::Model {
                reason: "ERRORCANARY-91".into(),
            })],
        )
        .await;
    again("again two");
    w.leaf_is(&leaf, PlanTaskStatus::InProgress).await;
    third.notify_one();
    w.leaf_is(&leaf, PlanTaskStatus::Blocked).await;
    assert!(
        w.causes()
            .iter()
            .all(|cause| *cause == PlanChangeCause::ModelUpdate
                || *cause == PlanChangeCause::RuntimeLink),
        "{:?}",
        w.causes()
    );
}

#[tokio::test]
async fn a_child_waiting_for_an_answer_is_blocked_only_while_a_blocking_question_is_open() {
    let mut w = World::new();
    let gate = w.gate("CHILD-Q").await;
    w.script(
        "ROOT",
        vec![
            add_leaves("p1", &["asks"]),
            delegate(
                "d1",
                "CHILD-Q work",
                json!({"background":true,"plan_task_id":World::task_id(1)}),
            ),
            done(),
        ],
    )
    .await;
    w.script(
        "CHILD-Q",
        vec![
            text_response("answered", FinishReason::Stop),
            text_response("answered again", FinishReason::Stop),
            text_response("answered once more", FinishReason::Stop),
        ],
    )
    .await;
    let root = w.start_root();
    w.runtime.wait(root).await.unwrap();
    let leaf = World::task_id(1);
    let child = RunId::new(2);
    w.leaf_is(&leaf, PlanTaskStatus::InProgress).await;

    // A question that does not need an answer changes nothing for the leaf.
    let optional = w
        .runtime
        .request_user_question(child, "QUESTIONCANARY optional".into(), vec![], false)
        .unwrap();
    let before = w.revision();
    assert_eq!(w.status(&leaf), Some(PlanTaskStatus::InProgress));
    assert_eq!(w.revision(), before);
    w.runtime.answer_user_question(&optional.id, "ok").unwrap();

    let required = w
        .runtime
        .request_user_question(
            child,
            "QUESTIONCANARY required".into(),
            vec!["A".into(), "B".into()],
            true,
        )
        .unwrap();
    w.leaf_is(&leaf, PlanTaskStatus::Blocked).await;
    w.runtime.answer_user_question(&required.id, "A").unwrap();
    w.leaf_is(&leaf, PlanTaskStatus::InProgress).await;
    // Every model call of the child waits at the gate; the answers may add a call.
    let release = tokio::spawn(async move {
        loop {
            gate.notify_one();
            tokio::task::yield_now().await;
        }
    });
    w.leaf_is(&leaf, PlanTaskStatus::Completed).await;
    release.abort();

    let node = w
        .runtime
        .conversation_plan_task(THREAD, &leaf)
        .unwrap()
        .node;
    let shown = format!(
        "{node:?} {:?}",
        w.runtime
            .conversation_plan_history(THREAD, None, None)
            .unwrap()
    );
    assert!(!shown.contains("QUESTIONCANARY"), "{shown}");
}

#[tokio::test]
async fn a_finished_child_continued_by_an_answer_is_followed_again_without_a_new_delegation() {
    let mut w = World::new();
    w.script(
        "ROOT",
        vec![
            add_leaves("p1", &["asked"]),
            delegate(
                "d1",
                "CHILD-A work",
                json!({"background":true,"plan_task_id":World::task_id(1)}),
            ),
            done(),
        ],
    )
    .await;
    w.script("CHILD-A", vec![text_response("first", FinishReason::Stop)])
        .await;
    let root = w.start_root();
    w.runtime.wait(root).await.unwrap();
    let leaf = World::task_id(1);
    let child = RunId::new(2);
    w.runtime.wait(child).await.unwrap();
    w.leaf_is(&leaf, PlanTaskStatus::Completed).await;
    let question = w
        .runtime
        .request_user_question(child, "Which one?".into(), vec![], false)
        .unwrap();

    // A new runtime has delegated nothing and keeps the root live: only the answer brings
    // the saved child back.
    let (runtime, model, events) = World::runtime(&w.config, &w.storage, true);
    w.runtime = runtime;
    w.model = model;
    w.events = events;
    w.script("ROOT", vec![done()]).await;
    w.runtime
        .resume_chat(
            root,
            RunConfig {
                conversation: true,
                ..Default::default()
            },
        )
        .unwrap();
    let gate = w.gate("CHILD-A").await;
    w.script(
        "CHILD-A",
        vec![
            text_response("second", FinishReason::Stop),
            text_response("third", FinishReason::Stop),
        ],
    )
    .await;
    w.runtime
        .answer_subagent_question(root, &question.id, "A")
        .await
        .unwrap();
    w.leaf_is(&leaf, PlanTaskStatus::InProgress).await;
    gate.notify_one();
    w.leaf_is(&leaf, PlanTaskStatus::Completed).await;
}

#[tokio::test]
async fn a_delegated_leaf_reads_back_its_run_while_it_runs_and_after_it_completes() {
    use storage::conversation_plan::{CurrentPlanLink, PlanNodeLinkRead};
    let mut w = World::new();
    let gate = w.gate("CHILD-READ").await;
    let leaf = World::task_id(1);
    w.script(
        "ROOT",
        vec![
            plan_add(
                "p1",
                0,
                json!([{"op":"add","client_ref":"m","title":"mine"}]),
            ),
            delegate(
                "d1",
                "CHILD-READ work",
                json!({"background":true,"plan_task_id":leaf}),
            ),
            done(),
        ],
    )
    .await;
    w.script("CHILD-READ", vec![text_response("fin", FinishReason::Stop)])
        .await;
    let root = w.start_root();
    w.runtime.wait(root).await.unwrap();
    w.leaf_is(&leaf, PlanTaskStatus::InProgress).await;
    let followed = vec![PlanNodeLinkRead {
        task_id: leaf.clone(),
        link: CurrentPlanLink::Delegate {
            run_id: RunId::new(2).to_string(),
        },
    }];
    let links = |w: &World| {
        w.runtime
            .conversation_plan_tree_with_links(THREAD, None, None)
            .unwrap()
            .links
    };
    let running = links(&w);
    assert_eq!((running.value, running.skipped), (followed.clone(), 0));
    gate.notify_one();
    w.leaf_is(&leaf, PlanTaskStatus::Completed).await;
    // Completed is a state the leaf holds, not an end of the link: only the end of the run's
    // tracking releases it.
    let completed = links(&w);
    assert_eq!((completed.value, completed.skipped), (followed, 0));
    // The model's add, the in-progress state and the completed state; the pending bind of
    // the existing leaf changed no revision.
    assert_eq!(
        w.runtime
            .conversation_plan_history(THREAD, None, None)
            .unwrap()
            .entries
            .len(),
        3
    );
}
