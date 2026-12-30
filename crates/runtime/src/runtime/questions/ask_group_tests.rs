//! `ask_user` with `supersedes`: the races with an answer, what is published after the commit,
//! and the handoff boundaries. Every turn of a run is answered by the test itself.
use super::*;
use crate::conversation_plan::Caller;
use crate::runtime::cancellation::HookPoint;
use crate::{Role, RunConfig, RunStore};
use event_bus::{AgentRunPhase, EventBus, EventKind, ToolEvent, UserQuestion};
use providers::{ContentBlock, Message, ToolResultContent};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use storage::lane_delivery::LaneQuestionCreated;
use tokio::sync::{mpsc, oneshot};

const THREAD: &str = "source-thread";

struct Turn {
    run: String,
    messages: Vec<Message>,
    reply: oneshot::Sender<ContentBlock>,
}

struct Scripted(mpsc::UnboundedSender<Turn>);

#[async_trait::async_trait]
impl crate::AgentModel for Scripted {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "ask-group".into()
    }
    async fn complete(
        &self,
        invocation: &crate::AgentInvocationContext,
        _: Role,
        messages: &[Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        let (reply, block) = oneshot::channel();
        let _ = self.0.send(Turn {
            run: invocation.run_id.clone(),
            messages: messages.to_vec(),
            reply,
        });
        let block = block.await.unwrap_or(ContentBlock::Text {
            text: "idle".into(),
        });
        let finish_reason = if matches!(block, ContentBlock::ToolUse { .. }) {
            providers::FinishReason::ToolUse
        } else {
            providers::FinishReason::Stop
        };
        Ok(providers::ChatResponse {
            message: Message {
                role: providers::Role::Assistant,
                content: vec![block],
            },
            finish_reason,
            usage: Default::default(),
            usage_reported: true,
        })
    }
}

struct Harness {
    runtime: AgentRuntime,
    turns: mpsc::UnboundedReceiver<Turn>,
    events: event_bus::EventReceiver,
    _storage: storage::Storage,
    config: storage::StorageConfig,
    _dir: tempfile::TempDir,
}

impl Harness {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("ask-group.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(4096));
        let events = bus.subscribe();
        let (sender, turns) = mpsc::unbounded_channel();
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(Scripted(sender)),
        )
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
        Self {
            runtime,
            turns,
            events,
            _storage: storage,
            config,
            _dir: dir,
        }
    }

    async fn turn(&mut self, run: RunId) -> Turn {
        let turn = self.turns.recv().await.unwrap();
        assert_eq!(turn.run, run.to_string(), "another run took the turn");
        turn
    }

    async fn root(&mut self, role: Role) -> (RunId, Turn) {
        let root = self
            .runtime
            .delegate_chat(
                THREAD,
                role,
                "coordinate".into(),
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    conversation: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let turn = self.turn(root).await;
        (root, turn)
    }

    /// Answers the turn with one tool call and returns the next turn, with what the call
    /// returned and whether it failed.
    async fn call(
        &mut self,
        turn: Turn,
        id: &str,
        name: &str,
        input: Value,
    ) -> (Turn, bool, String) {
        let run: RunId = turn.run.parse().unwrap();
        send(turn, id, name, input);
        let next = self.turn(run).await;
        let (failed, output) = result(&next.messages, id);
        (next, failed, output)
    }

    /// Asks `questions` and returns the stored group.
    async fn ask(
        &mut self,
        turn: Turn,
        id: &str,
        questions: &[(&str, bool)],
    ) -> (Turn, Vec<UserQuestion>) {
        let (next, failed, output) = self
            .call(turn, id, "ask_user", ask(id, questions, None))
            .await;
        assert!(!failed, "{output}");
        let group = self.group(&group_of(&output));
        (next, group)
    }

    fn group(&self, group_id: &str) -> Vec<UserQuestion> {
        self.runtime.user_question_group(group_id).unwrap().unwrap()
    }

    fn stored(&self, run: RunId) -> Vec<UserQuestion> {
        self.runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .user_questions(run)
            .unwrap()
    }

    /// Every row of the tables a creation can write, as text.
    fn dump(&self) -> Vec<String> {
        let db = rusqlite::Connection::open(&self.config.db_path).unwrap();
        let mut rows = Vec::new();
        for table in [
            "user_questions",
            "user_question_refs",
            "user_question_supersessions",
            "lane_question_routes",
            "lane_handoff_questions",
        ] {
            let mut statement = db
                .prepare(&format!("SELECT * FROM {table} ORDER BY 1, 2"))
                .unwrap();
            let columns = statement.column_count();
            let mut found = statement.query([]).unwrap();
            while let Some(row) = found.next().unwrap() {
                let values: Vec<String> = (0..columns)
                    .map(|at| format!("{:?}", row.get::<_, rusqlite::types::Value>(at).unwrap()))
                    .collect();
                rows.push(format!("{table}: {}", values.join(" | ")));
            }
        }
        rows
    }

    /// The `UserQuestionUpdated` events published so far up to the one for `last`.
    async fn published_until(&mut self, last: &str) -> Vec<UserQuestion> {
        let mut published = Vec::new();
        loop {
            if let EventKind::Tool(ToolEvent::UserQuestionUpdated { question }) =
                self.events.recv().await.unwrap().kind
            {
                let done = question.id == last && question.is_pending();
                published.push(question);
                if done {
                    return published;
                }
            }
        }
    }
}

fn send(turn: Turn, id: &str, name: &str, input: Value) {
    turn.reply
        .send(ContentBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
        })
        .ok()
        .unwrap();
}

fn result(messages: &[Message], id: &str) -> (bool, String) {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
            } if tool_call_id == id => Some((
                *is_error,
                content
                    .iter()
                    .filter_map(|part| match part {
                        ToolResultContent::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect(),
            )),
            _ => None,
        })
        .expect("the call has a result")
}

fn ask(title: &str, questions: &[(&str, bool)], supersedes: Option<&str>) -> Value {
    let questions: Vec<Value> = questions
        .iter()
        .map(|(body, blocking)| json!({"heading": "Scope", "body": body, "blocking": blocking}))
        .collect();
    let mut input = json!({"title": title, "questions": questions});
    if let Some(group) = supersedes {
        input["supersedes"] = group.into();
    }
    input
}

fn prompt(body: &str) -> QuestionPrompt {
    QuestionPrompt {
        heading: "Scope".into(),
        body: body.into(),
        options: Vec::new(),
        blocking: true,
    }
}

fn group_of(output: &str) -> String {
    let value: Value = serde_json::from_str(output).unwrap();
    value["group_id"].as_str().unwrap().to_owned()
}

fn answers(group: &[UserQuestion]) -> Vec<storage::GroupAnswerItem> {
    group
        .iter()
        .map(|question| storage::GroupAnswerItem {
            question_id: question.id.clone(),
            answer: format!("answer to {}", question.body),
            expected_routing_revision: Some(question.routing_revision),
        })
        .collect()
}

/// Answers `group` from another thread and waits for it, inside a hook of the creating run.
fn answer_on_another_thread(
    runtime: &AgentRuntime,
    handle: &tokio::runtime::Handle,
    group: &[UserQuestion],
) {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let _inside = handle.enter();
                runtime
                    .answer_user_question_group_from_host(&group[0].group_id, &answers(group))
                    .unwrap();
            })
            .join()
            .unwrap();
    });
}

/// R6 (a): an answer that commits first leaves the replacement refused and nothing created.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_that_commits_first_refuses_the_replacement() {
    let mut h = Harness::new();
    let (root, turn) = h.root(Role::Orchestrator).await;
    let (turn, old) = h.ask(turn, "old", &[("Which scope?", false)]).await;

    let (runtime, handle, group) = (
        h.runtime.clone(),
        tokio::runtime::Handle::current(),
        old.clone(),
    );
    h.runtime.on_execution(
        HookPoint::AskBeforeCommit,
        &h.runtime.execution_snapshot(root).unwrap(),
        move || answer_on_another_thread(&runtime, &handle, &group),
    );
    let input = ask(
        "new",
        &[("Which of the two?", false)],
        Some(&old[0].group_id),
    );
    let (_turn, failed, output) = h.call(turn, "new", "ask_user", input).await;

    assert!(failed);
    assert!(output.contains("supersede_rejected: answered"), "{output}");
    let stored = h.stored(root);
    assert_eq!(stored.len(), 1);
    assert!(stored[0].answer.is_some() && !stored[0].cancelled);
}

/// R5 and R6 (b): the replaced group is closed without an answer everywhere the run and the
/// clients look, published before the new one, and can no longer be answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_group_is_closed_for_the_run_and_the_clients() {
    let mut h = Harness::new();
    let (root, turn) = h.root(Role::Orchestrator).await;
    let (turn, old) = h
        .ask(
            turn,
            "old",
            &[("Which scope?", true), ("Which order?", false)],
        )
        .await;

    let input = ask(
        "new",
        &[("Which of the two?", false)],
        Some(&old[0].group_id),
    );
    let (turn, failed, output) = h.call(turn, "new", "ask_user", input).await;
    assert!(!failed, "{output}");
    let new = h.group(&group_of(&output));

    let cached = h.runtime.wait_questions(root);
    for question in &old {
        let found = cached.iter().find(|q| q.id == question.id).unwrap();
        assert!(found.cancelled && found.answer.is_none());
    }
    assert!(!h.runtime.has_pending_user_questions(root));

    // The creation of the old group published it pending; the replacement publishes it
    // closed, then the new group.
    let published = h.published_until(&new[0].id).await;
    let tail: Vec<(&str, bool)> = published[published.len() - 3..]
        .iter()
        .map(|question| (question.id.as_str(), question.cancelled))
        .collect();
    assert_eq!(
        tail,
        [
            (old[0].id.as_str(), true),
            (old[1].id.as_str(), true),
            (new[0].id.as_str(), false),
        ]
    );

    let (_turn, failed, listed) = h.call(turn, "list", "user_answers", json!({})).await;
    assert!(!failed, "{listed}");
    let listed: Vec<Value> = serde_json::from_str(&listed).unwrap();
    let keys = |question: &Value| -> Vec<String> {
        question.as_object().unwrap().keys().cloned().collect()
    };
    let (closed, open): (Vec<&Value>, Vec<&Value>) = listed
        .iter()
        .partition(|question| question["group_id"] == old[0].group_id.as_str());
    assert_eq!((closed.len(), open.len()), (2, 1));
    for question in closed {
        assert_eq!(question["cancelled"], true);
        assert!(question["answer"].is_null());
        let mut expected = keys(open[0]);
        expected.push("cancelled".into());
        expected.sort();
        assert_eq!(keys(question), expected);
    }

    assert!(matches!(
        h.runtime
            .answer_user_question_group_from_host(&old[0].group_id, &answers(&old)),
        Err(AnswerQuestionError::Cancelled)
    ));
}

/// R6 (c): the answer to the new group is cached before the creating call publishes its own
/// pending copy, which must not take the cache back. The creation is called while the run's
/// model turn is held, so that no later turn can re-read the cache from storage.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_cached_before_the_creation_publishes_stays_answered() {
    let mut h = Harness::new();
    let (root, turn) = h.root(Role::Orchestrator).await;
    let (turn, old) = h.ask(turn, "old", &[("Which scope?", true)]).await;

    let (runtime, handle, replaced) = (
        h.runtime.clone(),
        tokio::runtime::Handle::current(),
        old[0].group_id.clone(),
    );
    h.runtime.on_execution(
        HookPoint::AskAfterCommit,
        &h.runtime.execution_snapshot(root).unwrap(),
        move || {
            let pending: Vec<UserQuestion> = runtime
                .shared
                .run_store
                .get()
                .unwrap()
                .user_questions(root)
                .unwrap()
                .into_iter()
                .filter(|q| q.group_id != replaced && q.is_pending())
                .collect();
            assert_eq!(pending.len(), 2);
            answer_on_another_thread(&runtime, &handle, &pending);
        },
    );
    let mailbox = h.runtime.run_mailbox(root).unwrap();
    let created = tokio::task::spawn_blocking({
        let (runtime, replaced) = (h.runtime.clone(), old[0].group_id.clone());
        let prompts = ["Which of the two?", "Which first?"].map(prompt).to_vec();
        move || {
            runtime.request_user_question_group(
                &Caller {
                    run: root,
                    mailbox: &mailbox,
                },
                "new".into(),
                prompts,
                Vec::new(),
                Some(replaced),
                None,
            )
        }
    })
    .await
    .unwrap()
    .unwrap();
    let LaneQuestionCreated::Created(new) = created else {
        panic!("capacity");
    };

    let cached = h.runtime.wait_questions(root);
    for question in &new {
        let found = cached.iter().find(|q| q.id == question.id).unwrap();
        assert!(found.answer.is_some(), "{found:?}");
    }
    assert!(cached.iter().find(|q| q.id == old[0].id).unwrap().cancelled);

    // The replaced group is published before the new pending one.
    let published = h.published_until(&new[1].id).await;
    let closed = published
        .iter()
        .position(|q| q.id == old[0].id && q.cancelled)
        .unwrap();
    let opened = published
        .iter()
        .position(|q| q.id == new[0].id && q.is_pending())
        .unwrap();
    assert!(closed < opened);

    // Returns: a cache taken back to pending would leave this wait with nothing to end it.
    let (turn, failed, waited) = h.call(turn, "wait", "wait", json!({})).await;
    assert!(!failed, "{waited}");
    let sent = serde_json::to_string(&turn.messages).unwrap();
    assert!(sent.contains("answer to Which of the two?"), "{sent}");
}

/// R2: input naming a ref is refused without echoing any of its values, and stores nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_ref_input_is_named_by_position_only() {
    let mut h = Harness::new();
    let (root, mut turn) = h.root(Role::Orchestrator).await;
    let secret = "zzsecretzz";
    let valid = json!({"kind": "run", "run_id": "run-1"});
    let with_refs = |refs: Value| {
        let mut input = ask("title", &[("Which scope?", false)], None);
        input["refs"] = refs;
        input
    };
    let schema = "invalid arguments: ask_user input does not match the schema at";
    let cases: [(&str, Value, String); 9] = [
        (
            "unknown kind",
            with_refs(json!([{"kind": secret, "id": "x"}])),
            format!("{schema} refs[0]"),
        ),
        (
            "extra field",
            with_refs(json!([valid, {"kind": "artifact", "id": "a", "extra": secret}])),
            format!("{schema} refs[1]"),
        ),
        (
            "string number",
            with_refs(json!([{"kind": "pull_request", "repo": "o/r", "number": secret}])),
            format!("{schema} refs[0]"),
        ),
        (
            "nine refs",
            with_refs(Value::Array(
                (0..9)
                    .map(|at| json!({"kind": "run", "run_id": format!("run-{at}-{secret}")}))
                    .collect(),
            )),
            format!("{schema} refs"),
        ),
        (
            "plan task with an extra field",
            with_refs(json!([{"kind": "plan_task", "task_id": secret, "extra": secret}])),
            format!("{schema} refs[0]"),
        ),
        (
            "numeric task id",
            with_refs(json!([{"kind": "plan_task", "task_id": 918273645}])),
            format!("{schema} refs[0]"),
        ),
        (
            "not an array",
            with_refs(json!({"kind": "plan_task", "task_id": secret})),
            format!("{schema} refs"),
        ),
        (
            "malformed target",
            with_refs(json!([{"kind": "run", "run_id": secret}])),
            "invalid arguments: refs[0] is not a valid ref".into(),
        ),
        (
            "repeated target",
            with_refs(json!([valid, valid])),
            "invalid arguments: refs[1] repeats an earlier ref".into(),
        ),
    ];
    for (name, input, expected) in cases {
        let (next, failed, output) = h.call(turn, name, "ask_user", input).await;
        turn = next;
        assert!(failed, "{name}");
        assert!(output.contains(&expected), "{name}: {output}");
        for value in [secret, "918273645"] {
            assert!(!output.contains(value), "{name}: {output}");
        }
    }

    // A task the plan lacks is refused with the text history reads leave out.
    let input = with_refs(json!([{"kind": "plan_task", "task_id": secret}]));
    let (turn, failed, output) = h.call(turn, "unknown-task", "ask_user", input).await;
    assert!(failed);
    assert!(
        output.starts_with(crate::meta::ASK_PLAN_REF_REFUSAL) && !output.contains(secret),
        "{output}"
    );

    // A bad group ID, then an input without refs, which keeps the diagnostic it had.
    let (turn, failed, output) = h
        .call(
            turn,
            "bad-supersedes",
            "ask_user",
            ask("title", &[("Which scope?", false)], Some(secret)),
        )
        .await;
    assert!(failed);
    assert!(
        output.contains("supersedes is not a question group ID") && !output.contains(secret),
        "{output}"
    );
    let mut plain = ask("title", &[("Which scope?", false)], None);
    plain["questions"][0]["blocking"] = secret.into();
    let (_turn, failed, output) = h.call(turn, "plain", "ask_user", plain).await;
    assert!(failed);
    assert!(output.contains(secret), "{output}");
    assert!(h.stored(root).is_empty());
}

/// R7 (a): after the root binding moved, the old execution cannot replace anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_execution_that_lost_its_root_binding_replaces_nothing() {
    let mut h = Harness::new();
    let (root, turn) = h.root(Role::Orchestrator).await;
    let (turn, old) = h.ask(turn, "old", &[("Which scope?", false)]).await;
    let target = h.runtime.reserve_run_id();
    h.runtime.handoff_thread_goal(root, target, || {}).unwrap();
    let before = h.dump();

    let input = ask(
        "new",
        &[("Which of the two?", false)],
        Some(&old[0].group_id),
    );
    let (_turn, failed, output) = h.call(turn, "new", "ask_user", input).await;

    assert!(failed);
    assert!(output.contains("binding_conflict"), "{output}");
    assert_eq!(h.dump(), before);
}

/// R7 (b): a root binding handoff that arrives while a replacement is being committed waits
/// for the commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_root_handoff_waits_for_a_replacement_in_progress() {
    let mut h = Harness::new();
    let (root, turn) = h.root(Role::Orchestrator).await;
    let (turn, old) = h.ask(turn, "old", &[("Which scope?", false)]).await;

    let (entered, holding) = oneshot::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    h.runtime.on_execution(
        HookPoint::AskBeforeCommit,
        &h.runtime.execution_snapshot(root).unwrap(),
        move || {
            entered.send(()).unwrap();
            released.recv().unwrap();
        },
    );
    let input = ask(
        "new",
        &[("Which of the two?", false)],
        Some(&old[0].group_id),
    );
    send(turn, "new", "ask_user", input);
    holding.await.unwrap();

    let gate = h.runtime.shared.plan_authority.get(THREAD);
    let replaced_at_handoff = Arc::new(AtomicUsize::new(usize::MAX));
    let handoff = tokio::task::spawn_blocking({
        let runtime = h.runtime.clone();
        let target = runtime.reserve_run_id();
        let config = h.config.clone();
        let seen = replaced_at_handoff.clone();
        move || {
            runtime.handoff_thread_goal_prepared(root, target, None, || {
                let db = storage::Database::open(&config).unwrap();
                let rows = db.question_supersessions_lenient(THREAD).unwrap().value;
                seen.store(rows.len(), Ordering::SeqCst);
            })
        }
    });
    // A thread about to block on a mutex cannot signal it: its clone of the gate, beside
    // ours and the holder's, shows that it got there.
    while Arc::strong_count(&gate) < 3 {
        tokio::task::yield_now().await;
    }
    assert_eq!(replaced_at_handoff.load(Ordering::SeqCst), usize::MAX);
    release.send(()).unwrap();

    let turn = h.turn(root).await;
    let (failed, output) = result(&turn.messages, "new");
    assert!(!failed, "{output}");
    handoff.await.unwrap().unwrap();
    // The handoff got through the gate only after the replacement had committed.
    assert_eq!(replaced_at_handoff.load(Ordering::SeqCst), 1);
}

/// R7 (c): the new root that continues a finished conversation inherits its question and may
/// replace it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_root_that_continues_a_conversation_replaces_the_inherited_group() {
    let mut h = Harness::new();
    let (root, turn) = h.root(Role::Orchestrator).await;
    let (turn, old) = h.ask(turn, "old", &[("Which scope?", false)]).await;
    send(turn, "finish", "finish", json!({"result": "done"}));
    assert_eq!(h.runtime.wait(root).await.unwrap(), AgentRunPhase::Done);

    let (next, turn) = h.root(Role::Orchestrator).await;
    assert_ne!(next, root);
    assert!(
        h.group(&old[0].group_id)[0]
            .recipient_run_ids
            .contains(&next.to_string())
    );
    let input = ask(
        "new",
        &[("Which of the two?", false)],
        Some(&old[0].group_id),
    );
    let (_turn, failed, output) = h.call(turn, "new", "ask_user", input).await;

    assert!(!failed, "{output}");
    assert!(h.group(&old[0].group_id)[0].cancelled);
    assert!(h.group(&group_of(&output))[0].is_pending());
}

/// R7 (d): a real Worker to lane handoff. Neither the source, which lost its root, nor the new
/// lane root replaces the transferred group.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transferred_group_is_replaced_by_neither_side_of_a_lane_handoff() {
    let mut h = Harness::new();
    let (source, turn) = h.root(Role::Worker).await;
    let (turn, old) = h.ask(turn, "old", &[("Which scope?", false)]).await;
    let mailbox = h.runtime.run_mailbox(source).unwrap();
    send(
        turn,
        "handoff",
        "handoff_to_lane",
        json!({
            "original_request": "finish the request",
            "escalation_reason": "needs coordination",
            "findings": [], "files_touched": [], "blockers": [],
            "workspace_state": "clean", "suggested_next": "split the work"
        }),
    );
    // The committed lane root takes the next turn.
    let turn = h.turns.recv().await.unwrap();
    let target: RunId = turn.run.parse().unwrap();
    assert_ne!(target, source);
    assert!(
        h.runtime.wait(source).await.unwrap() == AgentRunPhase::Done,
        "the source ended by the handoff"
    );
    let before = h.dump();

    let refused = h.runtime.request_user_question_group(
        &Caller {
            run: source,
            mailbox: &mailbox,
        },
        "again".into(),
        vec![prompt("Which of the two?")],
        Vec::new(),
        Some(old[0].group_id.clone()),
        None,
    );
    let refused = refused.err().unwrap();
    assert!(refused.contains("binding_conflict"), "{refused}");
    assert_eq!(h.dump(), before);

    let input = ask(
        "new",
        &[("Which of the two?", false)],
        Some(&old[0].group_id),
    );
    let (_turn, failed, output) = h.call(turn, "new", "ask_user", input).await;
    assert!(failed);
    assert!(
        output.contains("supersede_rejected: lane_routed"),
        "{output}"
    );
    assert_eq!(h.dump(), before);
    assert!(h.group(&old[0].group_id)[0].is_pending());
}
