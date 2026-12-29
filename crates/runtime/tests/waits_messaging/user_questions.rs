use crate::support;
use crate::support::SingleQuestion as _;
use event_bus::{AgentRunPhase, EventBus, EventKind, LifecycleEvent, ToolEvent};
use providers::FinishReason;
use runtime::{AgentRuntime, Role, RunConfig, RunStore};
use std::{sync::Arc, time::Duration};
use storage::{Storage, StorageConfig};
use support::{ScriptedModel, text_response, tool_response};
use tools::ToolExecutor;

#[tokio::test]
async fn question_yields_runs_independent_work_then_wakes_once_with_free_text() {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("questions.db"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let model = Arc::new(ScriptedModel::new([
        Ok(tool_response(
            "ask",
            "ask_user",
            serde_json::json!({"title":"どの方式？","questions":[{"heading":"どの方式？","body":"どの方式？","options":["A","B"]}]}),
        )),
        Ok(tool_response(
            "independent",
            "user_answers",
            serde_json::json!({}),
        )),
        Ok(text_response(
            "Independent work finished; waiting.",
            FinishReason::Stop,
        )),
        Ok(text_response("Applied the answer.", FinishReason::Stop)),
    ]));
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_sequential_run_ids()
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    let run = runtime.delegate_background(Role::Worker, "work".into(), RunConfig::default());
    let (mut question, mut continued) = (None, false);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match events.recv().await.unwrap().kind {
                EventKind::Tool(ToolEvent::UserQuestionUpdated { question: q }) => {
                    question = Some(q)
                }
                EventKind::Lifecycle(LifecycleEvent::RunProgress {
                    activity: event_bus::RunActivity::Model,
                    ..
                }) if question.is_some() => continued = true,
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    to: AgentRunPhase::Waiting,
                    ..
                }) => break,
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert!(
        continued,
        "the model must continue after asking without polling the user"
    );
    assert_eq!(
        runtime.inspect_agent(run).unwrap().phase,
        AgentRunPhase::Waiting
    );
    let question = question.unwrap();
    assert_eq!(
        storage::Database::open(&config)
            .unwrap()
            .pending_user_questions()
            .unwrap()
            .len(),
        1
    );
    runtime
        .answer_user_question(&question.id, "C: 自由回答")
        .unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(10), runtime.wait(run))
            .await
            .unwrap()
            .unwrap(),
        AgentRunPhase::Done
    );
    let observed = model.observed().await;
    let last = serde_json::to_string(observed.last().unwrap()).unwrap();
    assert!(last.contains("C: 自由回答"));
    assert_eq!(last.matches("[user-answer id=").count(), 1);
    runtime
        .answer_user_question(&question.id, "C: 自由回答")
        .unwrap();
    assert!(
        runtime
            .answer_user_question(&question.id, "different")
            .is_err()
    );
}

#[tokio::test]
async fn delayed_user_answer_does_not_exhaust_elapsed_budget() {
    // Given: 永続化の初期処理を実時間で待てる elapsed budget を持つ run。
    let max_elapsed = Duration::from_secs(30);
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("questions.db"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let model = Arc::new(ScriptedModel::new([
        Ok(tool_response(
            "ask",
            "ask_user",
            serde_json::json!({"title":"どの方式？","questions":[{"heading":"どの方式？","body":"どの方式？","options":["A","B"]}]}),
        )),
        Ok(text_response("Waiting for the answer.", FinishReason::Stop)),
        Ok(text_response("Applied the answer.", FinishReason::Stop)),
    ]));
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_sequential_run_ids()
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    let run_config = RunConfig {
        budget: runtime::budget_tracker::BudgetSettings {
            max_elapsed: runtime::budget_tracker::ResourceLimit::Bounded(max_elapsed),
            ..Default::default()
        },
        ..Default::default()
    };
    let run = runtime.delegate_background(Role::Worker, "work".into(), run_config);
    let mut question = None;
    let mut observed_events = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = events.recv().await.unwrap();
            let waiting = match &event.kind {
                EventKind::Tool(ToolEvent::UserQuestionUpdated { question: q }) => {
                    question = Some(q.clone());
                    false
                }
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    to: AgentRunPhase::Waiting,
                    ..
                }) => true,
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    to: AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped,
                    ..
                }) => panic!(
                    "run terminated before Waiting: {event:#?}; prior events: {observed_events:#?}"
                ),
                EventKind::Diagnostic(d)
                    if d.source == "budget_tracker"
                        && d.code == event_bus::event::diagnostic_codes::BUDGET_EXHAUSTED =>
                {
                    panic!("budget exhausted before Waiting: {d:#?}");
                }
                _ => false,
            };
            observed_events.push(event);
            if waiting {
                break;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("run did not enter Waiting; observed events: {observed_events:#?}"));
    assert_eq!(
        runtime.inspect_agent(run).unwrap().phase,
        AgentRunPhase::Waiting
    );
    let question = question.unwrap();

    // When: Waiting の通知は budget.pause() 後なので、この区間だけ仮想時間を進める。
    // 永続化などの実 I/O を仮想時計で待たず、上限を超える回答待ちは確実に作る。
    tokio::time::pause();
    tokio::time::advance(max_elapsed * 4).await;
    tokio::time::resume();
    assert_eq!(
        runtime.inspect_agent(run).unwrap().phase,
        AgentRunPhase::Waiting
    );
    runtime.answer_user_question(&question.id, "A").unwrap();
    let phase = tokio::time::timeout(Duration::from_secs(10), runtime.wait(run))
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = events.recv().await.unwrap();
            let terminal = matches!(
                &event.kind,
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    to: AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped,
                    ..
                })
            );
            observed_events.push(event);
            if terminal {
                break;
            }
        }
    })
    .await
    .unwrap();

    // Then: 回答を適用して完了し、elapsed budget 超過の診断は出ない。
    assert_eq!(phase, AgentRunPhase::Done);
    assert_eq!(
        observed_events
            .iter()
            .filter(|event| matches!(&event.kind, EventKind::Diagnostic(d)
                if d.source == "budget_tracker"
                    && d.code == event_bus::event::diagnostic_codes::BUDGET_EXHAUSTED))
            .count(),
        0
    );
    let observed = model.observed().await;
    let last = serde_json::to_string(observed.last().unwrap()).unwrap();
    assert!(last.contains("[user-answer id="));
}

#[tokio::test]
async fn pending_question_survives_cancel_and_storage_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("questions.db"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let model = Arc::new(ScriptedModel::new([
        Ok(tool_response(
            "ask",
            "ask_user",
            serde_json::json!({"title":"Confirm scope","questions":[{"heading":"Confirm scope","body":"Confirm scope"}]}),
        )),
        Ok(text_response("waiting", FinishReason::Stop)),
    ]));
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model)
        .with_sequential_run_ids()
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    let run = runtime.delegate_background(Role::Worker, "work".into(), RunConfig::default());
    let question = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let EventKind::Tool(ToolEvent::UserQuestionUpdated { question }) =
                events.recv().await.unwrap().kind
            {
                break question;
            }
        }
    })
    .await
    .unwrap();
    runtime.cancel(run).unwrap();
    assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Error);
    drop(runtime);
    drop(storage);
    let storage = Storage::open(config.clone()).unwrap();
    let db = storage::Database::open(&config).unwrap();
    assert_eq!(db.pending_user_questions().unwrap(), vec![question.clone()]);
    storage
        .handle()
        .answer_user_question_group(
            &question.group_id,
            &[storage::GroupAnswerItem {
                question_id: question.id.clone(),
                answer: "resume later".into(),
                expected_routing_revision: None,
            }],
            &event_bus::AnswerOrigin::Host {
                channel: Default::default(),
            },
            &[],
        )
        .unwrap();
    assert_eq!(
        db.user_question(&question.id)
            .unwrap()
            .unwrap()
            .answer
            .as_deref(),
        Some("resume later")
    );
}

#[tokio::test]
async fn unconfigured_question_storage_is_an_explicit_tool_error() {
    let bus = Arc::new(EventBus::new(128));
    let model = Arc::new(ScriptedModel::new([
        Ok(tool_response(
            "ask",
            "ask_user",
            serde_json::json!({"title":"scope?","questions":[{"heading":"scope?","body":"scope?"}]}),
        )),
        Ok(text_response("storage error handled", FinishReason::Stop)),
    ]));
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_sequential_run_ids();
    let run = runtime.delegate_background(Role::Worker, "work".into(), RunConfig::default());
    runtime.wait(run).await.unwrap();
    assert!(
        serde_json::to_string(&model.observed().await[1])
            .unwrap()
            .contains("durable question storage is not configured")
    );
}

struct FinishRaceModel {
    runtime: std::sync::Mutex<Option<AgentRuntime>>,
    db_path: std::path::PathBuf,
    fail_read: bool,
    natural_stop: bool,
    calls: std::sync::atomic::AtomicUsize,
    observed: std::sync::Mutex<Vec<Vec<providers::Message>>>,
}

#[async_trait::async_trait]
impl runtime::AgentModel for FinishRaceModel {
    async fn complete(
        &self,
        invocation: &runtime::AgentInvocationContext,
        _: Role,
        messages: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        self.observed.lock().unwrap().push(messages.to_vec());
        match self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => Ok(tool_response(
                "ask",
                "ask_user",
                serde_json::json!({"title":"Required scope","questions":[{"heading":"Required scope","body":"Required scope"}]}),
            )),
            1 => {
                // The response was computed without the answer. Publish an
                // answer (or a read failure) before returning its finish call.
                if self.fail_read {
                    rusqlite::Connection::open(&self.db_path)
                        .unwrap()
                        .execute_batch("DROP TABLE user_questions")
                        .unwrap();
                } else {
                    let runtime = self.runtime.lock().unwrap().as_ref().unwrap().clone();
                    let id = invocation.run_id.parse::<runtime::RunId>().unwrap();
                    let question = runtime.user_answers(id).unwrap().remove(0);
                    runtime
                        .answer_user_question(&question.id, "Use option A")
                        .unwrap();
                }
                if self.natural_stop {
                    Ok(text_response(
                        "old response without user answer",
                        FinishReason::Stop,
                    ))
                } else {
                    Ok(tool_response(
                        "finish",
                        "finish",
                        serde_json::json!({"result":"old response without user answer"}),
                    ))
                }
            }
            _ => Ok(text_response(
                "Applied the newly arrived answer",
                FinishReason::Stop,
            )),
        }
    }
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "race-fixture".into()
    }
}

async fn finish_race(
    fail_read: bool,
    natural_stop: bool,
) -> (AgentRunPhase, Vec<Vec<providers::Message>>) {
    let directory = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: directory.path().join("race.sqlite3"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let model = Arc::new(FinishRaceModel {
        runtime: std::sync::Mutex::new(None),
        db_path: config.db_path.clone(),
        fail_read,
        natural_stop,
        calls: std::sync::atomic::AtomicUsize::new(0),
        observed: std::sync::Mutex::new(Vec::new()),
    });
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_sequential_run_ids()
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    *model.runtime.lock().unwrap() = Some(runtime.clone());
    let run = runtime.delegate_background(Role::Orchestrator, "work".into(), RunConfig::default());
    let phase = tokio::time::timeout(std::time::Duration::from_secs(5), runtime.wait(run))
        .await
        .unwrap()
        .unwrap();
    *model.runtime.lock().unwrap() = None;
    let observed = model.observed.lock().unwrap().clone();
    (phase, observed)
}

#[tokio::test]
async fn finish_cannot_skip_an_answer_arriving_during_model_request() {
    let (phase, observed) = finish_race(false, false).await;
    assert_eq!(phase, AgentRunPhase::Done);
    assert_eq!(
        observed.len(),
        3,
        "finish must be rejected until a new model turn consumes the answer"
    );
    let last = serde_json::to_string(observed.last().unwrap()).unwrap();
    assert!(last.contains("Use option A"));
    assert!(last.contains("New user answers have arrived"));
    assert!(!last.contains("ADR 0002"));
    assert_eq!(last.matches("[user-answer id=").count(), 1);
}

#[tokio::test]
async fn failed_question_read_cannot_be_interpreted_as_no_pending_answers() {
    let (phase, _) = finish_race(true, false).await;
    assert_eq!(phase, AgentRunPhase::Error);
}

async fn question_waiting(events: &mut event_bus::EventReceiver, run: runtime::RunId) {
    loop {
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
            events.recv().await.unwrap().kind
            && run_id == run.to_string()
        {
            match to {
                AgentRunPhase::Waiting => return,
                AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped => {
                    panic!("run {run} ended ({to:?}) before reaching Waiting");
                }
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn new_chat_run_inherits_both_pending_questions_and_receives_each_answer_once() {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("inherit.sqlite3"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let model = Arc::new(ScriptedModel::new([
        Ok(tool_response(
            "ask",
            "ask_user",
            serde_json::json!({"title":"Required decision","questions":[{"heading":"Required decision","body":"Required decision"},{"heading":"Required followup","body":"Required followup"}]}),
        )),
        Ok(text_response("waiting", FinishReason::Stop)),
        Ok(text_response("resumed; still waiting", FinishReason::Stop)),
        Ok(text_response("applied answer", FinishReason::Stop)),
        Ok(text_response("applied other answer", FinishReason::Stop)),
    ]));
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_sequential_run_ids()
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    let old = runtime
        .delegate_chat("thread", Role::Worker, "work".into(), RunConfig::default())
        .unwrap();
    question_waiting(&mut events, old).await;
    let questions = runtime.user_answers(old).unwrap();
    let [first, second]: [_; 2] = questions.clone().try_into().unwrap();
    assert_eq!(first.heading, "Required decision");
    assert_eq!(second.heading, "Required followup");
    runtime.cancel(old).unwrap();
    runtime.wait(old).await.unwrap();
    let resumed = runtime
        .delegate_chat(
            "thread",
            Role::Worker,
            "continue".into(),
            RunConfig::default(),
        )
        .unwrap();
    assert_ne!(old, resumed);
    question_waiting(&mut events, resumed).await;
    assert_eq!(
        runtime.user_answers(resumed).unwrap(),
        questions
            .into_iter()
            .map(|question| event_bus::UserQuestion {
                recipient_run_ids: vec![resumed.to_string()],
                ..question
            })
            .collect::<Vec<_>>()
    );
    for question in [&first, &second] {
        assert!(runtime.has_active_question_recipient(&question.id).unwrap());
    }
    // One answer of a group of two is not a group answer: nothing is stored.
    let item = |id: &str, answer: &str| storage::GroupAnswerItem {
        question_id: id.into(),
        answer: answer.into(),
        expected_routing_revision: None,
    };
    assert!(
        runtime
            .answer_user_question_group_from_host(&first.group_id, &[item(&first.id, "scope A")])
            .is_err()
    );
    for question in [&first, &second] {
        assert!(
            runtime
                .user_question(&question.id)
                .unwrap()
                .unwrap()
                .answer
                .is_none()
        );
    }
    runtime
        .answer_user_question_group_from_host(
            &first.group_id,
            &[item(&first.id, "scope A"), item(&second.id, "followup B")],
        )
        .unwrap();
    assert_eq!(runtime.wait(resumed).await.unwrap(), AgentRunPhase::Done);
    let messages = model.observed().await;
    let last = serde_json::to_string(messages.last().unwrap()).unwrap();
    assert_eq!(last.matches("[user-answer id=").count(), 2);
    for (question, answer) in [(&first, "scope A"), (&second, "followup B")] {
        let saved = runtime.user_question(&question.id).unwrap().unwrap();
        assert_eq!(saved.run_id, old.to_string());
        assert_eq!(saved.answer.as_deref(), Some(answer));
        assert!(!runtime.has_active_question_recipient(&question.id).unwrap());
    }
    // The next continuation already has the answer in its history and does not
    // inherit its delivery obligation again.
    model
        .add_keyed(
            "work",
            [Ok(text_response(
                "continued after answer",
                FinishReason::Stop,
            ))],
        )
        .await;
    let next = runtime
        .delegate_chat(
            "thread",
            Role::Worker,
            "continue again".into(),
            RunConfig::default(),
        )
        .unwrap();
    assert_eq!(runtime.wait(next).await.unwrap(), AgentRunPhase::Done);
    assert!(runtime.user_answers(next).unwrap().is_empty());
    let messages = model.observed().await;
    assert_eq!(
        serde_json::to_string(messages.last().unwrap())
            .unwrap()
            .matches("[user-answer id=")
            .count(),
        2
    );
}

#[tokio::test]
async fn invalid_second_question_creates_nothing_and_optional_batch_does_not_block() {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("batch.sqlite3"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(128));
    let model = Arc::new(ScriptedModel::new([
        Ok(tool_response(
            "invalid",
            "ask_user",
            serde_json::json!({"title":"Valid alone","questions":[{"heading":"Valid alone","body":"Valid alone"}, {"heading":"界","body":"界".repeat(1366)}
            ]}),
        )),
        Ok(tool_response(
            "optional",
            "ask_user",
            serde_json::json!({"title":"Optional A","questions":[{"heading":"Optional A","body":"Optional A","blocking":false}, {"heading":"Optional B","body":"Optional B","blocking":false}
            ]}),
        )),
        Ok(text_response(
            "Finished without waiting for optional answers",
            FinishReason::Stop,
        )),
    ]));
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    let run = runtime.delegate_background(Role::Worker, "work".into(), RunConfig::default());
    assert_eq!(
        runtime.wait_or_blocked_on_user(run).await.unwrap(),
        runtime::RunWait::Ended(AgentRunPhase::Done)
    );
    let observed = model.observed().await;
    assert!(observed[1].iter().flat_map(|message| &message.content).any(|block| matches!(block,
        providers::ContentBlock::ToolResult { tool_call_id, is_error: true, .. } if tool_call_id == "invalid"
    )));
    let questions = runtime.user_answers(run).unwrap();
    assert_eq!(
        questions
            .iter()
            .map(|question| question.heading.as_str())
            .collect::<Vec<_>>(),
        ["Optional A", "Optional B"]
    );
    assert!(
        questions
            .iter()
            .all(|question| !question.blocking && question.answer.is_none())
    );
}

#[tokio::test]
async fn failed_question_inheritance_refuses_to_spawn_a_new_chat_run() {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("inherit-failure.sqlite3"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let model = Arc::new(ScriptedModel::new([
        Ok(tool_response(
            "ask",
            "ask_user",
            serde_json::json!({"title":"Required decision","questions":[{"heading":"Required decision","body":"Required decision"}]}),
        )),
        Ok(text_response("waiting", FinishReason::Stop)),
    ]));
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model)
        .with_sequential_run_ids()
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    let old = runtime
        .delegate_chat("thread", Role::Worker, "work".into(), RunConfig::default())
        .unwrap();
    question_waiting(&mut events, old).await;
    runtime.cancel(old).unwrap();
    runtime.wait(old).await.unwrap();
    rusqlite::Connection::open(&config.db_path)
        .unwrap()
        .execute_batch("DROP TABLE user_question_links")
        .unwrap();
    let error = runtime
        .delegate_chat(
            "thread",
            Role::Worker,
            "continue".into(),
            RunConfig::default(),
        )
        .unwrap_err();
    assert!(error.to_string().contains("question inheritance failed"));
    assert_eq!(runtime.list_agents().len(), 1);
}

#[tokio::test]
async fn run_keeps_reading_injecting_and_continuing_past_the_unanswered_capacity() {
    const ASKED: usize = 34;
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("long-run.sqlite3"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(4096));
    let mut events = bus.subscribe();
    let mut script = Vec::new();
    for i in 0..ASKED {
        script.push(Ok(tool_response(
            &format!("ask-{i}"),
            "ask_user",
            serde_json::json!({"title":format!("Decision {i}"),"questions":[{"heading":format!("Decision {i}"),"body":format!("Decision {i}")}]}),
        )));
        script.push(Ok(text_response("waiting", FinishReason::Stop)));
    }
    script.push(Ok(tool_response(
        "read",
        "user_answers",
        serde_json::json!({}),
    )));
    script.push(Ok(text_response("all applied", FinishReason::Stop)));
    script.push(Ok(text_response("continued", FinishReason::Stop)));
    let model = Arc::new(ScriptedModel::new(script));
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_sequential_run_ids()
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    let run = runtime
        .delegate_chat("thread", Role::Worker, "work".into(), RunConfig::default())
        .unwrap();
    // Each answer frees its slot, so the lifetime total passes the 32 unanswered
    // limit while the run keeps reading and injecting every answer.
    for i in 0..ASKED {
        question_waiting(&mut events, run).await;
        let pending: Vec<_> = runtime
            .user_answers(run)
            .unwrap()
            .into_iter()
            .filter(|question| question.answer.is_none())
            .collect();
        assert_eq!(pending.len(), 1, "question {i}");
        runtime
            .answer_user_question(&pending[0].id, &format!("answer {i}"))
            .unwrap();
    }
    assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Done);
    assert_eq!(runtime.user_answers(run).unwrap().len(), ASKED);

    let observed = model.observed().await;
    let last = serde_json::to_string(observed.last().unwrap()).unwrap();
    assert_eq!(last.matches("[user-answer id=").count(), ASKED);
    // The model-facing listing is bounded to the 32 most recent answered questions.
    let listed: Vec<event_bus::UserQuestion> = observed
        .iter()
        .flatten()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            providers::ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } if tool_call_id == "read" => content.iter().find_map(|part| match part {
                providers::ToolResultContent::Text { text } => serde_json::from_str(text).ok(),
                _ => None,
            }),
            _ => None,
        })
        .expect("user_answers result is in the history");
    assert_eq!(listed.len(), 32);
    assert_eq!(listed[0].group_title, "Decision 2");
    assert_eq!(listed[31].group_title, format!("Decision {}", ASKED - 1));

    // A continuation restores the whole history without reinjecting an answer.
    let next = runtime
        .delegate_chat(
            "thread",
            Role::Worker,
            "continue again".into(),
            RunConfig::default(),
        )
        .unwrap();
    assert_eq!(runtime.wait(next).await.unwrap(), AgentRunPhase::Done);
    let observed = model.observed().await;
    let last = serde_json::to_string(observed.last().unwrap()).unwrap();
    assert_eq!(last.matches("[user-answer id=").count(), ASKED);
}

#[tokio::test]
async fn same_run_restore_does_not_reinject_an_answer_already_in_persisted_history() {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("same-run.sqlite3"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let model = Arc::new(ScriptedModel::new([
        Ok(tool_response(
            "ask",
            "ask_user",
            serde_json::json!({"title":"Required scope","questions":[{"heading":"Required scope","body":"Required scope"}]}),
        )),
        Ok(text_response("waiting", FinishReason::Stop)),
        Ok(tool_response(
            "finish",
            "finish",
            serde_json::json!({"result":"applied answer"}),
        )),
        Ok(tool_response(
            "finish-again",
            "finish",
            serde_json::json!({"result":"continued"}),
        )),
    ]));
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_sequential_run_ids()
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    let run = runtime.delegate_background(Role::Orchestrator, "work".into(), RunConfig::default());
    question_waiting(&mut events, run).await;
    let question = runtime.user_answers(run).unwrap().remove(0);
    runtime.answer_user_question(&question.id, "A").unwrap();
    let phase = runtime.wait(run).await.unwrap();
    assert_eq!(
        phase,
        AgentRunPhase::Done,
        "observed={:?}",
        model.observed().await
    );
    assert_eq!(
        runtime
            .continue_goal(run, "continue".into(), RunConfig::default())
            .unwrap(),
        run
    );
    assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Done);
    let observed = model.observed().await;
    assert_eq!(
        serde_json::to_string(observed.last().unwrap())
            .unwrap()
            .matches("[user-answer id=")
            .count(),
        1
    );
}

#[tokio::test]
async fn natural_stop_cannot_skip_an_answer_arriving_during_model_request() {
    let (phase, observed) = finish_race(false, true).await;
    assert_eq!(phase, AgentRunPhase::Done);
    assert_eq!(observed.len(), 3);
    let last = serde_json::to_string(observed.last().unwrap()).unwrap();
    assert!(last.contains("Use option A"));
    assert_eq!(last.matches("[user-answer id=").count(), 1);
}

struct PendingQuestionRecipientModel {
    admission: bool,
}
#[async_trait::async_trait]
impl runtime::AgentModel for PendingQuestionRecipientModel {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "pending-fixture".into()
    }
    fn requires_admission(&self) -> bool {
        self.admission
    }
    async fn admit(
        &self,
        _: &runtime::AgentInvocationContext,
        _: Role,
    ) -> Result<(), runtime::RuntimeError> {
        std::future::pending().await
    }
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn answer_is_refused_for_a_recipient_without_review_lineage_even_before_provider_admission() {
    for admission in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("questions.db"),
            ..Default::default()
        };
        let storage = Storage::open(config.clone()).unwrap();
        let question = event_bus::UserQuestion::new_single(
            "source",
            "run-1",
            "run-1",
            "chat:Worker:thread",
            "scope",
            vec![],
            true,
        );
        storage.handle().create_user_question(&question).unwrap();
        let bus = Arc::new(EventBus::new(128));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(ToolExecutor::new(bus)),
            Arc::new(PendingQuestionRecipientModel { admission }),
        )
        .with_sequential_run_ids()
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
        let run = runtime.delegate_background(Role::Worker, "work".into(), RunConfig::default());
        storage
            .handle()
            .bind_user_questions(
                "run-1",
                &run.to_string(),
                std::slice::from_ref(&question.id),
            )
            .unwrap();
        assert!(runtime.has_active_question_recipient(&question.id).unwrap());
        // The live recipient has no review lineage to record the user's word against, so the
        // answer is refused and nothing is stored, whether or not the provider was admitted.
        let error = runtime.answer_user_question(&question.id, "A").unwrap_err();
        assert!(
            error.contains("review lineage is unavailable for question recipient"),
            "{error}"
        );
        assert!(
            runtime
                .user_question(&question.id)
                .unwrap()
                .unwrap()
                .answer
                .is_none()
        );
        assert!(runtime.has_active_question_recipient(&question.id).unwrap());
        runtime.cancel(run).unwrap();
    }
}

struct ResolvingParentModel {
    parent_turns: std::sync::atomic::AtomicUsize,
    child_turns: std::sync::atomic::AtomicUsize,
    ask_user: bool,
}

fn child_group_from_tool_result(messages: &[providers::Message]) -> (String, Vec<String>) {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            providers::ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } if tool_call_id == "questions" => content.iter().find_map(|content| {
                let providers::ToolResultContent::Text { text } = content else {
                    panic!("expected text result");
                };
                serde_json::from_str::<serde_json::Value>(text)
                    .ok()
                    .and_then(|value| {
                        let questions = value.as_array().unwrap();
                        assert_eq!(questions.len(), 2);
                        let group = questions[0]["group_id"].as_str()?.to_owned();
                        assert_eq!(questions[1]["group_id"], group.as_str());
                        Some((
                            group,
                            questions
                                .iter()
                                .map(|q| q["id"].as_str().unwrap().to_owned())
                                .collect(),
                        ))
                    })
            }),
            _ => None,
        })
        .unwrap_or_else(|| panic!("parent did not receive child question: {messages:?}"))
}

#[async_trait::async_trait]
impl runtime::AgentModel for ResolvingParentModel {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        role: Role,
        messages: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        if role == Role::Worker {
            return Ok(
                match self
                    .child_turns
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                {
                    0 => tool_response(
                        "child-question",
                        "ask_user",
                        serde_json::json!({"title":"Which implementation?","questions":[{"heading":"Which implementation?","body":"Which implementation?"},{"heading":"Which tests?","body":"Which tests?"}]}),
                    ),
                    1 => text_response("Waiting for the answer", FinishReason::Stop),
                    _ => {
                        assert!(serde_json::to_string(messages).unwrap().contains("Use A"));
                        text_response("Child applied answer", FinishReason::Stop)
                    }
                },
            );
        }
        assert_eq!(role, Role::Orchestrator);
        let turn = self
            .parent_turns
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let answer_turn = if self.ask_user { 4 } else { 3 };
        Ok(match turn {
            0 => tool_response(
                "delegate",
                "delegate",
                serde_json::json!({"target": {"role": "worker"},"prompt":"CHILD"}),
            ),
            1 if !self.ask_user => text_response("I am done", FinishReason::Stop),
            n if n == (if self.ask_user { 1 } else { 2 }) => {
                let history = serde_json::to_string(messages).unwrap();
                assert!(history.contains("needs_user_input"));
                if !self.ask_user {
                    assert!(history.contains("Direct children need answers"));
                }
                tool_response(
                    "questions",
                    "subagent_questions",
                    serde_json::json!({"run_id":"run-2"}),
                )
            }
            2 if self.ask_user => tool_response(
                "parent-question",
                "ask_user",
                serde_json::json!({"title":"Which implementation?","questions":[{"heading":"Which implementation?","body":"Which implementation?","blocking":true}]}),
            ),
            3 if self.ask_user => text_response("Waiting for user judgment", FinishReason::Stop),
            n if n == answer_turn => {
                if self.ask_user {
                    assert!(serde_json::to_string(messages).unwrap().contains("Use A"));
                }
                let (group_id, ids) = child_group_from_tool_result(messages);
                // The whole group is answered by one call, never question by question.
                tool_response(
                    "answer-child-group",
                    "answer_subagent_question",
                    serde_json::json!({
                        "group_id":group_id,
                        "answers":[
                            {"question_id":ids[0],"answer":"Use A"},
                            {"question_id":ids[1],"answer":"Run B"}
                        ]
                    }),
                )
            }
            n if n == answer_turn + 1 => {
                tool_response("wait-child", "wait", serde_json::json!({"run_id":"run-2"}))
            }
            _ => text_response("Parent completed", FinishReason::Stop),
        })
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "question-routing-fixture".into()
    }
}

async fn resolve_child_question_through_parent(ask_user: bool) {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("questions.db"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let model = Arc::new(ResolvingParentModel {
        parent_turns: std::sync::atomic::AtomicUsize::new(0),
        child_turns: std::sync::atomic::AtomicUsize::new(0),
        ask_user,
    });
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model)
        .with_sequential_run_ids()
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    let parent =
        runtime.delegate_background(Role::Orchestrator, "PARENT".into(), RunConfig::default());
    if ask_user {
        let question = loop {
            if let EventKind::Tool(ToolEvent::UserQuestionUpdated { question }) =
                events.recv().await.unwrap().kind
                && question.run_id == parent.to_string()
            {
                break question;
            }
        };
        runtime.answer_user_question(&question.id, "Use A").unwrap();
    }
    assert_eq!(runtime.wait(parent).await.unwrap(), AgentRunPhase::Done);
    let child = runtime::RunId::new(2);
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    let questions = runtime.user_answers(child).unwrap();
    let [implementation, tests]: [_; 2] = questions.try_into().unwrap();
    for (question, title, answer) in [
        (implementation, "Which implementation?", "Use A"),
        (tests, "Which tests?", "Run B"),
    ] {
        assert_eq!(question.heading, title);
        assert_eq!(question.answer.as_deref(), Some(answer));
        assert_eq!(
            question.answer_origin,
            Some(event_bus::AnswerOrigin::ParentAgent {
                answered_by_run_id: parent.to_string()
            })
        );
    }
    assert_eq!(
        runtime.user_answers(parent).unwrap().len(),
        usize::from(ask_user)
    );
}

#[tokio::test]
async fn orchestrator_answers_child_question_without_user_round_trip() {
    resolve_child_question_through_parent(false).await;
}

#[tokio::test]
async fn orchestrator_can_request_user_judgment_then_answer_child() {
    resolve_child_question_through_parent(true).await;
}

#[tokio::test]
async fn only_direct_orchestrator_parent_can_read_or_answer_child_question() {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("questions.db"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(128));
    let gate = Arc::new(tokio::sync::Notify::new());
    let model = Arc::new(ScriptedModel::gated([], gate));
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model)
        .with_sequential_run_ids()
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    let parent =
        runtime.delegate_background(Role::Orchestrator, "parent".into(), RunConfig::default());
    let unrelated =
        runtime.delegate_background(Role::Orchestrator, "other".into(), RunConfig::default());
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    let question = runtime
        .request_user_question(child, "Choose?".into(), Vec::new(), true)
        .unwrap();

    assert_eq!(
        runtime.subagent_questions(parent, child).unwrap(),
        vec![question.clone()]
    );
    assert!(runtime.subagent_questions(unrelated, child).is_err());
    assert!(
        runtime
            .answer_subagent_question(unrelated, &question.id, "A")
            .await
            .is_err()
    );
    assert!(
        runtime
            .answer_subagent_question(child, &question.id, "A")
            .await
            .is_err()
    );
    assert_eq!(runtime.user_question(&question.id).unwrap(), Some(question));
}

struct ChildQuestionReaderModel {
    start: tokio::sync::Notify,
    read_done: tokio::sync::Notify,
    parent_turns: std::sync::atomic::AtomicUsize,
    parent_history: std::sync::Mutex<Vec<providers::Message>>,
}

#[async_trait::async_trait]
impl runtime::AgentModel for ChildQuestionReaderModel {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        role: Role,
        messages: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        if role == Role::Worker {
            std::future::pending::<()>().await;
        }
        match self
            .parent_turns
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        {
            0 => {
                self.start.notified().await;
                Ok(tool_response(
                    "read",
                    "subagent_questions",
                    serde_json::json!({"run_id":"run-2"}),
                ))
            }
            _ => {
                *self.parent_history.lock().unwrap() = messages.to_vec();
                self.read_done.notify_one();
                // Finishing would wake the parent again for the open child question.
                std::future::pending().await
            }
        }
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "child-question-reader-fixture".into()
    }
}

#[tokio::test]
async fn subagent_questions_lists_every_unanswered_and_a_bounded_answered_window() {
    const ANSWERED: usize = 40;
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("questions.db"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let model = Arc::new(ChildQuestionReaderModel {
        start: tokio::sync::Notify::new(),
        read_done: tokio::sync::Notify::new(),
        parent_turns: std::sync::atomic::AtomicUsize::new(0),
        parent_history: std::sync::Mutex::new(Vec::new()),
    });
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_sequential_run_ids()
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    let parent =
        runtime.delegate_background(Role::Orchestrator, "parent".into(), RunConfig::default());
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    assert_eq!(child, runtime::RunId::new(2));
    // Each answer frees its slot, so the child's lifetime total passes the
    // unanswered capacity while the full history stays stored.
    for i in 0..ANSWERED {
        let question = runtime
            .request_user_question(child, format!("Answered {i}"), Vec::new(), true)
            .unwrap();
        runtime
            .answer_user_question(&question.id, &format!("answer {i}"))
            .unwrap();
    }
    let pending = runtime
        .request_user_question(child, "Still open".into(), Vec::new(), true)
        .unwrap();
    assert_eq!(
        runtime.subagent_questions(parent, child).unwrap().len(),
        ANSWERED + 1
    );

    model.start.notify_one();
    // The parent run stays open while its child does, so wait for the read itself.
    model.read_done.notified().await;

    let history = model.parent_history.lock().unwrap().clone();
    let listed: Vec<event_bus::UserQuestion> = history
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            providers::ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } if tool_call_id == "read" => content.iter().find_map(|part| match part {
                providers::ToolResultContent::Text { text } => serde_json::from_str(text).ok(),
                _ => None,
            }),
            _ => None,
        })
        .expect("subagent_questions result is in the parent history");
    assert_eq!(listed.len(), 33);
    assert_eq!(listed[0].group_title, format!("Answered {}", ANSWERED - 32));
    assert_eq!(listed[31].group_title, format!("Answered {}", ANSWERED - 1));
    assert_eq!(listed[32].id, pending.id);
    assert!(listed[32].answer.is_none());
}

#[tokio::test]
async fn offline_cancelled_question_neither_blocks_finish_nor_is_injected_as_an_answer() {
    let dir = tempfile::tempdir().unwrap();
    let config_dir = dir.path().join("config");
    std::fs::create_dir(&config_dir).unwrap();
    let config = StorageConfig {
        db_path: config_dir.join("evorch-events.db"),
        ..Default::default()
    };
    let (old, question_id) = {
        let storage = Storage::open(config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(256));
        let mut events = bus.subscribe();
        let model = Arc::new(ScriptedModel::new([
            Ok(tool_response(
                "ask",
                "ask_user",
                serde_json::json!({"title":"Required decision","questions":[{"heading":"Required decision","body":"Required decision"}]}),
            )),
            Ok(text_response("waiting", FinishReason::Stop)),
        ]));
        let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model)
            .with_sequential_run_ids()
            .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
        let old = runtime
            .delegate_chat("thread", Role::Worker, "work".into(), RunConfig::default())
            .unwrap();
        question_waiting(&mut events, old).await;
        let question = runtime.user_answers(old).unwrap().remove(0);
        assert!(question.blocking && question.is_pending());
        runtime.cancel(old).unwrap();
        runtime.wait(old).await.unwrap();
        drop(runtime);
        storage.close();
        (old, question.id)
    };

    // The offline cleanup runs with nothing open, as the operator would run it.
    std::fs::write(config_dir.join("sidebar.json"), r#"{"threads":[]}"#).unwrap();
    let preview = storage::maintenance::preview_archive_blocker_cleanup(
        &storage::maintenance::CleanupPreviewOptions {
            db: config.db_path.clone(),
            config_dir: config_dir.clone(),
            sidebar: config_dir.join("sidebar.json"),
        },
    )
    .unwrap();
    assert!(preview.apply_allowed);
    assert_eq!(preview.counts.questions_to_cancel, 1);
    let plan = dir.path().join("plan.json");
    std::fs::write(&plan, serde_json::to_vec(&preview).unwrap()).unwrap();
    let summary = storage::maintenance::apply_archive_blocker_cleanup(
        &storage::maintenance::CleanupApplyOptions {
            db: config.db_path.clone(),
            config_dir: config_dir.clone(),
            ownership_root: dir.path().join("threads"),
            sidebar: config_dir.join("sidebar.json"),
            plan,
            backup: dir.path().join("backup.db"),
        },
    )
    .unwrap();
    assert_eq!(summary.status, "applied");

    // A restart restores the thread: the cancelled question is carried but never
    // blocks the finish, is never delivered as an answer, and cannot be answered.
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let model = Arc::new(ScriptedModel::new([Ok(text_response(
        "done without any answer",
        FinishReason::Stop,
    ))]));
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_sequential_run_ids()
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    let stored = runtime.user_question(&question_id).unwrap().unwrap();
    assert!(stored.cancelled && stored.answer.is_none() && stored.answer_origin.is_none());
    assert_eq!(stored.run_id, old.to_string());
    let resumed = runtime
        .delegate_chat(
            "thread",
            Role::Worker,
            "continue".into(),
            RunConfig::default(),
        )
        .unwrap();
    assert_eq!(runtime.wait(resumed).await.unwrap(), AgentRunPhase::Done);
    assert!(!runtime.has_active_question_recipient(&question_id).unwrap());
    let sent = serde_json::to_string(&model.observed().await).unwrap();
    assert!(
        !sent.contains("[user-answer id="),
        "a cancelled question was injected as an answer"
    );
    let listed = runtime.user_answers(resumed).unwrap();
    assert!(listed.iter().all(|q| q.cancelled && q.answer.is_none()));
    let refused = runtime.answer_user_question(&question_id, "late");
    assert!(refused.unwrap_err().contains("cancel"));
    assert!(
        runtime
            .user_question(&question_id)
            .unwrap()
            .unwrap()
            .answer
            .is_none()
    );
}
