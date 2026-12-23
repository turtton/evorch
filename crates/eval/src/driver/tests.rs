use std::collections::BTreeMap;
use std::path::PathBuf;

use event_bus::{DiagnosticEvent, UserQuestion};
use providers::ContentBlock;
use runtime::{AgentRuntime, RunStore};
use storage::thread_start::ThreadStartSnapshot;

use super::*;
use crate::source::{UserTurn, UserTurnKind};
use crate::test_support::{ScriptedModel, Step, decision, text, tool};

/// Prices the scripted models: $1000 per million input tokens, so 1 000 input tokens cost $1.
fn scripted_prices() -> Arc<PriceTable> {
    let mut entry = config::ModelEntryConfig::enabled("scripted");
    entry.input_price = Some(1_000.0);
    entry.output_price = Some(1_000.0);
    entry.cache_read_price = Some(100.0);
    entry.cache_write_price = Some(1_000.0);
    let profile = config::ProviderProfileConfig {
        provider_type: config::ProviderTypeConfig::OpenAiCompatible,
        models: vec![entry],
        ..config::ProviderProfileConfig::default()
    };
    Arc::new(PriceTable::new(
        BTreeMap::from([("scripted".to_owned(), profile)]),
        None,
    ))
}

struct Harness {
    _dir: tempfile::TempDir,
    _storage: storage::Storage,
    bus: Arc<EventBus>,
    runtime: AgentRuntime,
    agent: Arc<ScriptedModel>,
    user: Arc<ScriptedModel>,
    prices: Arc<PriceTable>,
    thread: OriginalThread,
}

impl Harness {
    fn new(
        agent: impl IntoIterator<Item = Step>,
        agent_tokens: u64,
        user: impl IntoIterator<Item = Step>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("evorch.db"),
            ..storage::StorageConfig::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(1024));
        let agent = ScriptedModel::with_tokens(agent, agent_tokens);
        agent.attach(&bus);
        let user = ScriptedModel::new(user);
        user.attach(&bus);
        let runtime = AgentRuntime::new(
            Arc::clone(&bus),
            Arc::new(tools::ToolExecutor::new(Arc::clone(&bus))),
            Arc::clone(&agent) as Arc<dyn runtime::AgentModel>,
        )
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
        let thread = OriginalThread {
            thread_id: "thread-1".into(),
            role: runtime::Role::Worker,
            root_run_id: "original-root".into(),
            project_root: PathBuf::from("/original/repo"),
            source_toplevel: PathBuf::from("/original/repo"),
            captured_at_ns: 0,
            snapshot: ThreadStartSnapshot {
                repo_prefix: String::new(),
                head_commit: "0".repeat(40),
                head_ref: None,
                diff: Vec::new(),
                untracked: Vec::new(),
            },
            turns: vec![
                turn(UserTurnKind::InitialPrompt, "fix the bug"),
                turn(UserTurnKind::Message, "also add a test"),
            ],
        };
        Self {
            _dir: dir,
            _storage: storage,
            bus,
            runtime,
            agent,
            user,
            thread,
            prices: scripted_prices(),
        }
    }

    async fn drive(&self, budget: &EvalBudgetConfig) -> ReplayOutcome {
        self.drive_via(budget, &self.runtime).await
    }

    async fn drive_via(&self, budget: &EvalBudgetConfig, desk: &dyn Desk) -> ReplayOutcome {
        self.drive_cancellable(budget, desk, None).await
    }

    async fn drive_cancellable(
        &self,
        budget: &EvalBudgetConfig,
        desk: &dyn Desk,
        cancel: Option<CancelSignal>,
    ) -> ReplayOutcome {
        let simulator = UserSimulator::new(
            Arc::clone(&self.user) as Arc<dyn runtime::AgentModel>,
            &self.thread.thread_id,
        );
        drive_with(
            Replay {
                runtime: &self.runtime,
                bus: &self.bus,
                thread: &self.thread,
                simulator: &simulator,
                budget,
                prices: Arc::clone(&self.prices),
                chat: RunConfig {
                    conversation: true,
                    interactive: true,
                    keep_alive: true,
                    ..RunConfig::default()
                },
                cancel,
            },
            desk,
        )
        .await
    }

    fn root_phases(&self) -> Vec<AgentRunPhase> {
        self.runtime
            .list_agents()
            .into_iter()
            .map(|agent| agent.phase)
            .collect()
    }

    fn simulator_payloads(&self) -> Vec<serde_json::Value> {
        self.user
            .requests()
            .iter()
            .map(|messages| {
                let Some(ContentBlock::Text { text }) = messages[1].content.first() else {
                    panic!("simulator payload");
                };
                serde_json::from_str(text).unwrap()
            })
            .collect()
    }
}

/// A question store that lets someone else answer at the one moment the driver cannot
/// see coming: after its last check that the question still waits, as it sends its own
/// answer.
struct AnsweredJustBefore<'a> {
    runtime: &'a AgentRuntime,
    other_answer: &'a str,
    interrupted: std::sync::atomic::AtomicBool,
}

impl Desk for AnsweredJustBefore<'_> {
    fn is_answered(&self, id: &str) -> bool {
        self.runtime.is_answered(id)
    }

    fn answer_group(
        &self,
        group_id: &str,
        answers: &[(String, String)],
    ) -> Result<GroupOutcome, String> {
        if !self
            .interrupted
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let others: Vec<_> = answers
                .iter()
                .map(|(id, _)| (id.clone(), self.other_answer.to_owned()))
                .collect();
            answer_group_of(self.runtime, group_id, &others);
        }
        self.runtime.answer_group(group_id, answers)
    }
}

fn turn(kind: UserTurnKind, text: &str) -> UserTurn {
    UserTurn {
        kind,
        text: text.into(),
        question: None,
        reference: None,
    }
}

fn user(text: &str) -> Entry {
    Entry::User { text: text.into() }
}

fn assistant(text: &str) -> Entry {
    Entry::Assistant { text: text.into() }
}

fn sent_texts(model: &ScriptedModel) -> Vec<String> {
    model
        .requests()
        .iter()
        .flat_map(|messages| messages.iter())
        .filter(|message| message.role == providers::Role::User)
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn simulated_reply_reaches_the_agent_and_finish_stops_the_replay() {
    // Given: an agent answering twice and a user who follows up once, then finishes.
    let harness = Harness::new(
        [text("found the bug"), text("test added")],
        10,
        [decision("reply", "also add a test"), decision("finish", "")],
    );

    // When: the replay runs.
    let outcome = harness.drive(&EvalBudgetConfig::default()).await;

    // Then: the follow-up was delivered, the user's view was recorded and the run stopped.
    assert_eq!(outcome.status, Status::Completed, "{}", outcome.reason);
    assert!(outcome.reason.contains("finished"), "{}", outcome.reason);
    assert_eq!(outcome.user_turns, 2);
    assert_eq!(
        outcome.conversation,
        [
            user("fix the bug"),
            assistant("found the bug"),
            user("also add a test"),
            assistant("test added"),
        ]
    );
    assert!(
        sent_texts(&harness.agent)
            .iter()
            .any(|text| text.contains("also add a test"))
    );
    assert_eq!(outcome.tokens, 20, "simulator requests are not counted");
    assert_eq!(
        outcome.final_output,
        FinalOutput::Available {
            source: FinalSource::CompletedTurn,
            text: "test added".into(),
        },
        "the last completed turn is final, not the earlier progress"
    );
    assert_eq!(harness.root_phases(), [AgentRunPhase::Stopped]);
    let payloads = harness.simulator_payloads();
    assert_eq!(payloads.len(), 2);
    assert_eq!(
        payloads[0]["original_user_messages"][1]["text"],
        "also add a test"
    );
    assert_eq!(
        payloads[0]["replay_conversation"][1],
        serde_json::json!({"kind": "assistant", "text": "found the bug"})
    );
    assert!(payloads[0]["pending_question"].is_null());
}

#[tokio::test]
async fn a_cancel_stops_the_root_before_the_replay_returns() {
    // Given: an agent whose first request is in flight and never answers.
    let entered = Arc::new(tokio::sync::Notify::new());
    let harness = Harness::new(
        [Step::Gated {
            entered: Arc::clone(&entered),
            release: Arc::new(tokio::sync::Notify::new()),
            then: Box::new(Step::Hang),
        }],
        10,
        [],
    );
    let (cancel, signal) = watch::channel(false);
    let budget = EvalBudgetConfig::default();

    // When: the replay is asked to stop while that request is in flight.
    let (outcome, ()) = tokio::join!(
        harness.drive_cancellable(&budget, &harness.runtime, Some(signal)),
        async {
            entered.notified().await;
            cancel.send_replace(true);
        }
    );

    // Then: it ends as incomplete, and the run is already stopped when it returns.
    assert_eq!(outcome.status, Status::Incomplete, "{}", outcome.reason);
    assert!(outcome.reason.contains("cancelled"), "{}", outcome.reason);
    let phases = harness.root_phases();
    assert_eq!(phases.len(), 1, "{phases:?}");
    assert!(
        matches!(phases[0], AgentRunPhase::Stopped | AgentRunPhase::Error),
        "{phases:?}"
    );
}

#[tokio::test]
async fn a_cancel_before_the_start_runs_nothing() {
    // Given: a stop request that arrived before the replay began.
    let harness = Harness::new([text("never sent")], 10, []);
    let (_cancel, signal) = watch::channel(true);

    // When: the replay is driven.
    let budget = EvalBudgetConfig::default();
    let outcome = harness
        .drive_cancellable(&budget, &harness.runtime, Some(signal))
        .await;

    // Then: no run was started.
    assert_eq!(outcome.status, Status::Incomplete, "{}", outcome.reason);
    assert!(harness.root_phases().is_empty());
    assert_eq!(outcome.final_output, FinalOutput::NotStarted);
    assert!(sent_texts(&harness.agent).is_empty());
}

#[tokio::test]
async fn questions_from_the_root_are_answered_by_the_simulated_user() {
    // Given: an agent that asks which file to change, and a user who answers then finishes.
    let harness = Harness::new(
        [
            tool(
                "ask_user",
                serde_json::json!({"title": "Which file?", "questions":[{"heading": "File", "body": "Which file?"}]}),
            ),
            text("asked"),
        ],
        10,
        [decision("answer", "lib.rs"), decision("finish", "")],
    );

    // When: the replay runs.
    let outcome = harness.drive(&EvalBudgetConfig::default()).await;

    // Then: the simulator saw the question and its answer reached the agent.
    assert_eq!(outcome.status, Status::Completed, "{}", outcome.reason);
    let payloads = harness.simulator_payloads();
    assert_eq!(
        payloads[0]["pending_question"]["title"],
        "File: Which file?"
    );
    assert!(outcome.conversation.iter().any(|entry| matches!(
        entry,
        Entry::Question { title, .. } if title == "File: Which file?"
    )));
    assert!(outcome.conversation.iter().any(|entry| matches!(
        entry,
        Entry::Answer { title, text, .. } if title == "File: Which file?" && text == "lib.rs"
    )));
    assert_eq!(outcome.user_turns, 2);
    assert!(payloads[1]["pending_question"].is_null(), "{payloads:?}");
    assert!(
        harness
            .runtime
            .list_agents()
            .iter()
            .all(|agent| agent.phase == AgentRunPhase::Stopped)
    );
}

#[tokio::test]
async fn a_question_answered_while_the_user_decides_is_not_answered_again() {
    // Given: an agent that asks a question, and a simulated user whose answer is still
    // being decided when the question is answered by someone else.
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let harness = Harness::new(
        [
            tool(
                "ask_user",
                serde_json::json!({"title": "Which file?", "questions":[{"heading": "File", "body": "Which file?"}]}),
            ),
            text("asked"),
        ],
        10,
        [
            Step::Gated {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                then: Box::new(decision("answer", "lib.rs")),
            },
            decision("finish", ""),
        ],
    );
    let interloper = async {
        entered.notified().await;
        let requests = harness.user.requests();
        let Some(ContentBlock::Text { text }) = requests[0][1].content.first() else {
            panic!("simulator payload");
        };
        let payload: serde_json::Value = serde_json::from_str(text).unwrap();
        let id = payload["pending_question"]["id"].as_str().unwrap();
        answer_by_id(&harness.runtime, id, "main.rs");
        release.notify_one();
    };

    // When: the replay runs and the other answer lands before the decision is returned.
    let budget = EvalBudgetConfig::default();
    let (outcome, ()) = tokio::join!(harness.drive(&budget), interloper);

    // Then: the stale decision is dropped instead of failing the replay with
    // `question already answered`, and the question is not shown to the user again.
    assert_eq!(outcome.status, Status::Completed, "{}", outcome.reason);
    assert!(
        !outcome
            .conversation
            .iter()
            .any(|entry| matches!(entry, Entry::Answer { .. })),
        "{:?}",
        outcome.conversation
    );
    assert_eq!(outcome.user_turns, 1);
    let payloads = harness.simulator_payloads();
    assert_eq!(payloads.len(), 2);
    assert!(payloads[1]["pending_question"].is_null(), "{payloads:?}");
}

#[tokio::test(start_paused = true)]
async fn the_default_runtime_budget_does_not_stop_a_replay_after_two_hours() {
    // Given: an agent whose first request stays in flight past two hours of virtual time
    // before it runs a tool, and an evaluation deadline far beyond that.
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let harness = Harness::new(
        [
            Step::Gated {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                then: Box::new(tool("inbox", serde_json::json!({}))),
            },
            text("done"),
        ],
        10,
        [decision("finish", "")],
    );
    let budget = EvalBudgetConfig {
        max_elapsed_secs: 1_000_000,
        ..EvalBudgetConfig::default()
    };

    // When: the tool result is checkpointed against the replay root's runtime budget.
    let (outcome, ()) = tokio::join!(harness.drive(&budget), async {
        entered.notified().await;
        tokio::time::advance(std::time::Duration::from_secs(2 * 60 * 60 + 60)).await;
        release.notify_one();
    });

    // Then: the root is not stopped by an elapsed-time cap that nobody configured.
    assert_eq!(outcome.status, Status::Completed, "{}", outcome.reason);
}

#[tokio::test]
async fn exhausted_budgets_cancel_the_replay_as_incomplete() {
    // Given: replays that exceed the cost, user turn and elapsed time budgets.
    let tokens = Harness::new(
        [text("first"), text("second")],
        1_000,
        [decision("reply", "more"), decision("reply", "more")],
    );
    let turns = Harness::new([text("first")], 10, [decision("reply", "more")]);
    let hanging = Harness::new([Step::Hang], 10, []);

    // When: each runs under its budget.
    let tokens = (
        tokens
            .drive(&EvalBudgetConfig {
                max_cost_usd: 1.5,
                ..EvalBudgetConfig::default()
            })
            .await,
        tokens,
    );
    let turns = (
        turns
            .drive(&EvalBudgetConfig {
                max_user_turns: 1,
                ..EvalBudgetConfig::default()
            })
            .await,
        turns,
    );
    let hanging = (
        hanging
            .drive(&EvalBudgetConfig {
                max_elapsed_secs: 1,
                ..EvalBudgetConfig::default()
            })
            .await,
        hanging,
    );

    // Then: each is incomplete, names its budget and leaves no live run.
    for ((outcome, harness), budget) in
        [(tokens, "cost"), (turns, "user turn"), (hanging, "elapsed")]
    {
        assert_eq!(outcome.status, Status::Incomplete, "{}", outcome.reason);
        assert!(outcome.reason.contains(budget), "{}", outcome.reason);
        assert_eq!(outcome.final_output, FinalOutput::NotCompleted);
        assert!(
            harness
                .root_phases()
                .iter()
                .all(|phase| matches!(phase, AgentRunPhase::Stopped | AgentRunPhase::Error)),
            "{:?}",
            harness.root_phases()
        );
    }
}

fn completed(
    input_tokens: u64,
    cache_read_tokens: u64,
    purpose: RequestPurpose,
    service_tier: Option<event_bus::ServiceTier>,
    usage_reported: bool,
) -> Event {
    Event::new(ProviderEvent::RequestCompleted {
        generation: None,
        cursor_transport: None,
        usage_reported,
        request_id: "request".into(),
        provider: "scripted".into(),
        profile: None,
        protocol: "test".into(),
        model: "scripted".into(),
        streaming: false,
        duration_ms: 1,
        input_tokens,
        output_tokens: 0,
        cache_read_tokens,
        cache_write_tokens: 0,
        finish_reason: "stop".into(),
        run_id: None,
        reasoning_tokens: None,
        purpose: Some(purpose),
        service_tier,
        access_program: None,
    })
}

#[tokio::test]
async fn cache_reads_count_at_their_own_price_and_simulator_requests_not_at_all() {
    // Given: an observer priced at $1000/M input and $100/M cache read.
    let bus = EventBus::new(8);
    let mut observed = Observed {
        prices: Some(scripted_prices()),
        ..Observed::default()
    };
    let request = |input_tokens, cache_read_tokens, purpose| {
        completed(input_tokens, cache_read_tokens, purpose, None, true)
    };

    // When: an agent request reads 9 000 of its 10 000 input tokens from the cache,
    // and the simulated user sends one of the same size.
    observed.observe(&request(10_000, 9_000, RequestPurpose::Agent), &bus);
    observed.observe(&request(10_000, 0, RequestPurpose::UserSimulation), &bus);

    // Then: only the agent request is priced, 1 000 × $1000/M + 9 000 × $100/M = $1.90,
    // not the $10 that 10 000 uncached tokens would cost.
    assert!(
        (observed.cost.usd - 1.9).abs() < 1e-9,
        "{}",
        observed.cost.usd
    );
    let budget = |max_cost_usd| EvalBudgetConfig {
        max_cost_usd,
        ..EvalBudgetConfig::default()
    };
    assert_eq!(observed.budget_breach(&budget(1.9)), None);
    assert!(
        observed
            .budget_breach(&budget(1.8))
            .is_some_and(|breach| breach.contains("cost budget exhausted"))
    );
}

#[tokio::test]
async fn a_request_charged_at_a_substituted_or_missing_price_is_reported_not_silently_undercounted()
{
    // Given: prices with no fast set, so a fast request would be charged at the standard
    // price, and an agent request the provider reported no usage for.
    let bus = EventBus::new(8);
    let observe = |event: Event| {
        let mut observed = Observed {
            prices: Some(scripted_prices()),
            ..Observed::default()
        };
        observed.observe(&event, &bus);
        observed
    };

    // When: a standard, a fast and an unreported request are observed.
    let standard = observe(completed(1_000, 0, RequestPurpose::Agent, None, true));
    let fast = observe(completed(
        1_000,
        0,
        RequestPurpose::Agent,
        Some(event_bus::ServiceTier::Priority),
        true,
    ));
    let unreported = observe(completed(0, 0, RequestPurpose::Agent, None, false));

    // Then: only the standard request is fully priced; the others say the budget saw less.
    assert_eq!(standard.cost_note(), None);
    assert!(fast.cost_note().is_some());
    assert!(unreported.cost_note().is_some());
}

#[test]
fn a_nan_cost_limit_is_exceeded_at_once() {
    // Given: a limit that is not a number.
    let observed = Observed::default();

    // When / Then: no request has cost anything yet and the budget is already exhausted.
    assert!(
        observed
            .budget_breach(&EvalBudgetConfig {
                max_cost_usd: f64::NAN,
                ..EvalBudgetConfig::default()
            })
            .is_some()
    );
}

#[tokio::test]
async fn requests_of_a_model_without_a_price_do_not_trip_the_cost_budget_and_say_so() {
    // Given: a replay whose model has no price, under a zero cost budget.
    let mut harness = Harness::new([text("done")], 1_000_000, [decision("finish", "")]);
    harness.prices = Arc::new(PriceTable::new(BTreeMap::new(), None));

    // When: it runs.
    let outcome = harness
        .drive(&EvalBudgetConfig {
            max_cost_usd: 0.0,
            ..EvalBudgetConfig::default()
        })
        .await;

    // Then: it completes, and the outcome says the cost budget did not cover it.
    assert_eq!(outcome.status, Status::Completed, "{}", outcome.reason);
    assert!(
        outcome.reason.contains("cost budget counted only"),
        "{}",
        outcome.reason
    );
}

#[tokio::test]
async fn approval_requests_are_denied_and_escalation_denials_recorded() {
    // Given: an observer of a replay whose tools ask for approval or escalation.
    let bus = Arc::new(EventBus::new(64));
    let mut events = bus.subscribe();
    let mut observed = Observed {
        root: Some("root".into()),
        ..Observed::default()
    };

    let registry = sandbox::approval::ApprovalRegistry::for_bus(&bus);
    let pending = registry
        .register(
            sandbox::approval::ApprovalRequest {
                kind: sandbox::approval::ApprovalWaitKind::Prepared,
                run_id: "root",
                thread_id: Some("thread"),
                tool_name: "web_fetch",
                call_id: "approval-1",
                input: Some(serde_json::json!({"url":"https://example.com"})),
            },
            std::time::Duration::from_secs(300),
        )
        .unwrap();
    let token = pending.id().value.clone();
    observed.observe(&events.recv().await.unwrap(), &bus);
    assert_eq!(
        pending.wait().await,
        sandbox::approval::ApprovalOutcome::Denied
    );
    // When: a real approval request and a denied escalation are observed.
    for kind in [
        EventKind::Tool(ToolEvent::ToolStarted {
            tool_name: "shell".into(),
            call_id: "call-1".into(),
            input: Some(serde_json::json!({"command": "git push"})),
            run_id: Some("root".into()),
            parent_call_id: None,
        }),
        EventKind::Diagnostic(DiagnosticEvent {
            source: "sandbox".into(),
            severity: DiagnosticSeverity::Warning,
            code: diagnostic_codes::ESCALATION_REVIEW.into(),
            detail: "denied: shell escalation is disabled".into(),
            run_id: Some("root".into()),
            thread_id: None,
            call_id: Some("call-1".into()),
        }),
    ] {
        observed.observe(&Event::new(kind), &bus);
    }

    // Then: the approval was refused on the bus and both denials are recorded.
    let resolved = events.drain_pending_snapshot();
    assert!(resolved.iter().any(|event| matches!(
        &event.kind,
        EventKind::Tool(ToolEvent::ApprovalResolved { call_id, approved: false, .. }) if call_id == &token
    )));
    assert_eq!(observed.tool_calls, 1);
    assert_eq!(
        observed
            .denied
            .iter()
            .map(|denied| (denied.tool.as_str(), denied.reason.as_str()))
            .collect::<Vec<_>>(),
        [
            (
                "web_fetch",
                "approval requests are denied in evaluation replays"
            ),
            ("shell", "denied: shell escalation is disabled"),
        ]
    );
    assert!(observed.denied[1].input.contains("git push"));
}

#[test]
fn user_visible_questions_are_tracked_until_answered() {
    // Given: an observer and a root question followed by its answer.
    let bus = EventBus::new(8);
    let mut observed = Observed {
        root: Some("root".into()),
        ..Observed::default()
    };
    let question = UserQuestion {
        responder: None,
        routing_revision: 0,
        management_revision: None,
        id: "q-1".into(),
        run_id: "root".into(),
        root_run_id: "root".into(),
        root_name: "chat:Worker:thread-1".into(),
        recipient_run_ids: Vec::new(),
        group_id: "qgroup-1".into(),
        group_title: "Which file?".into(),
        group_index: 0,
        group_size: 1,
        created_at_ns: 1,
        heading: "File".into(),
        body: "Which file?".into(),
        options: vec!["a".into()],
        blocking: true,
        answer: None,
        answer_origin: None,
        cancelled: false,
    };
    let answered = UserQuestion {
        answer: Some("a".into()),
        ..question.clone()
    };

    // When / Then: the question is pending until its answer is observed.
    observed.observe(
        &Event::new(ToolEvent::UserQuestionUpdated { question }),
        &bus,
    );
    assert_eq!(observed.pending.len(), 1);
    observed.observe(
        &Event::new(ToolEvent::UserQuestionUpdated { question: answered }),
        &bus,
    );
    assert!(observed.pending.is_empty());
    assert_eq!(observed.conversation.len(), 1);
}

#[tokio::test]
async fn final_report_published_by_finish_is_kept_in_the_conversation() {
    // Given: a root that reports its result through `finish` after a progress message,
    // and a user who has nothing to add.
    let mut harness = Harness::new(
        [
            text("working on it"),
            tool("finish", serde_json::json!({"result": "all fixed"})),
        ],
        10,
        [decision("reply", "go on"), decision("finish", "")],
    );
    harness.thread.role = runtime::Role::Orchestrator;

    // When: the replay runs.
    let outcome = harness.drive(&EvalBudgetConfig::default()).await;

    // Then: the final report is the last thing the user saw, and nothing is flagged.
    assert_eq!(outcome.status, Status::Completed, "{}", outcome.reason);
    assert_eq!(
        outcome.conversation.last(),
        Some(&assistant("all fixed")),
        "{:?}",
        outcome.conversation
    );
    assert_eq!(
        outcome.final_output,
        FinalOutput::Available {
            source: FinalSource::CompletedRun,
            text: "all fixed".into(),
        }
    );
    assert!(
        !outcome.reason.contains("missing"),
        "a captured report is not flagged: {}",
        outcome.reason
    );
}

#[test]
fn final_report_repeating_the_last_response_is_recorded_once() {
    // Given: a root response that `finish` then publishes again verbatim, and a
    // second report from a child run.
    let bus = EventBus::new(8);
    let mut observed = Observed {
        root: Some("root".into()),
        ..Observed::default()
    };
    let publish = |run_id: &str, text: &str| {
        Event::new(MessageEvent::FinalResultPublished {
            run_id: run_id.into(),
            text: text.into(),
        })
    };

    // When: the response, its repeat, a child's report and a blank report arrive.
    observed.observe(
        &Event::new(MessageEvent::MessageCompleted {
            run_id: "root".into(),
            text: "done".into(),
        }),
        &bus,
    );
    observed.observe(&publish("root", "done"), &bus);
    observed.observe(&publish("child", "child report"), &bus);
    observed.observe(&publish("root", "  "), &bus);

    // Then: only the root's one distinct message is kept.
    assert_eq!(observed.conversation, [assistant("done")]);
}

#[test]
fn a_completed_replay_without_a_report_names_the_gap() {
    // Given: observations whose last entry is still the user's input.
    let missing = Observed {
        conversation: vec![user("fix the bug")],
        lagged_events: 3,
        ..Observed::default()
    };
    let answered = Observed {
        conversation: vec![user("fix the bug"), assistant("fixed")],
        ..Observed::default()
    };

    // When / Then: only the completed replay lacking a report is described, with
    // the lag that may explain it.
    let note = missing_report(Status::Completed, &missing).unwrap();
    assert!(note.contains("final report is missing"), "{note}");
    assert!(note.contains("skipped 3 events"), "{note}");
    assert_eq!(missing_report(Status::Completed, &answered), None);
    assert_eq!(missing_report(Status::Incomplete, &missing), None);
}

#[tokio::test]
async fn events_a_small_bus_overwrote_before_the_observer_stops_are_counted() {
    // Given: an observer on a capacity-2 bus that has not run yet while four
    // events arrive, so two are overwritten before it reads or stops.
    let bus = Arc::new(EventBus::new(2));
    let observer = Observer::start(&bus, scripted_prices());
    for index in 0..4 {
        bus.emit(Event::new(MessageEvent::MessageCompleted {
            run_id: "root".into(),
            text: index.to_string(),
        }));
    }

    // When: the observer stops, by its normal lag handling or its final drain.
    let observed = observer.finish().await;

    // Then: at least the two overwritten events are counted. Lag handling in
    // `recv` emits its own fault event, which can overwrite one more slot.
    assert!(observed.lagged_events >= 2, "{}", observed.lagged_events);
}

fn root_question(id: &str, answer: Option<&str>) -> UserQuestion {
    UserQuestion {
        responder: None,
        routing_revision: 0,
        management_revision: None,
        id: id.into(),
        run_id: "root".into(),
        root_run_id: "root".into(),
        root_name: "chat:Worker:thread-1".into(),
        recipient_run_ids: Vec::new(),
        group_id: format!("qgroup-{id}"),
        group_title: "Which file?".into(),
        group_index: 0,
        group_size: 1,
        created_at_ns: 1,
        heading: "File".into(),
        body: "Which file?".into(),
        options: Vec::new(),
        blocking: true,
        answer: answer.map(Into::into),
        answer_origin: None,
        cancelled: false,
    }
}

#[test]
fn an_answered_question_never_becomes_pending_again() {
    // Given: an observer and a question the driver answered itself.
    let bus = EventBus::new(8);
    let mut observed = Observed {
        root: Some("root".into()),
        ..Observed::default()
    };
    let update = |question| Event::new(ToolEvent::UserQuestionUpdated { question });
    observed.observe(&update(root_question("q-1", None)), &bus);
    observed.mark_answered("q-1");
    assert!(observed.pending.is_empty());

    // When: the question is announced unanswered again, then reported answered late.
    observed.observe(&update(root_question("q-1", None)), &bus);
    observed.observe(&update(root_question("q-1", Some("a"))), &bus);

    // Then: it stays out of the pending list and is shown in the conversation once.
    assert!(observed.pending.is_empty());
    assert_eq!(observed.conversation.len(), 1);
}

#[test]
fn a_missed_answer_event_is_made_up_from_the_question_store() {
    // Given: two pending questions, one of which the store already holds an answer for
    // (its answer event was skipped by an observer that fell behind the bus).
    let bus = EventBus::new(8);
    let state = Mutex::new(Observed {
        root: Some("root".into()),
        ..Observed::default()
    });
    for id in ["q-1", "q-2"] {
        lock(&state).observe(
            &Event::new(ToolEvent::UserQuestionUpdated {
                question: root_question(id, None),
            }),
            &bus,
        );
    }

    // When: pending questions are reconciled with the store.
    reconcile_answered(&state, |id| id == "q-1");

    // Then: only the unanswered question is left to ask the simulated user about.
    let state = lock(&state);
    assert_eq!(
        state
            .pending
            .iter()
            .map(|question| question.id.as_str())
            .collect::<Vec<_>>(),
        ["q-2"]
    );
    assert!(state.answered.contains("q-1"));
}

#[tokio::test]
async fn a_question_answered_after_the_last_check_is_dropped_not_failed() {
    // Given: for each other answer (different from, and identical to, the simulated
    // user's), a question that is answered by someone else after the driver's last
    // check and before its own answer is stored.
    for other_answer in ["main.rs", "lib.rs"] {
        let harness = Harness::new(
            [
                tool(
                    "ask_user",
                    serde_json::json!({"title": "Which file?", "questions":[{"heading": "File", "body": "Which file?"}]}),
                ),
                text("asked"),
            ],
            10,
            [decision("answer", "lib.rs"), decision("finish", "")],
        );
        let desk = AnsweredJustBefore {
            runtime: &harness.runtime,
            other_answer,
            interrupted: std::sync::atomic::AtomicBool::new(false),
        };

        // When: the replay runs.
        let outcome = harness.drive_via(&EvalBudgetConfig::default(), &desk).await;

        // Then: the simulated user's answer is dropped without failing the replay, and
        // it is neither recorded as the user's answer nor counted as a user turn.
        assert_eq!(
            outcome.status,
            Status::Completed,
            "{other_answer}: {}",
            outcome.reason
        );
        assert!(
            !outcome
                .conversation
                .iter()
                .any(|entry| matches!(entry, Entry::Answer { .. })),
            "{other_answer}: {:?}",
            outcome.conversation
        );
        assert_eq!(outcome.user_turns, 1, "{other_answer}");
        let payloads = harness.simulator_payloads();
        assert_eq!(payloads.len(), 2, "{other_answer}");
        assert!(payloads[1]["pending_question"].is_null(), "{payloads:?}");
    }
}

#[tokio::test]
async fn a_recorded_answer_in_the_original_conversation_is_replayed_by_one_simulated_answer() {
    // Given: an original conversation in which the user answered a question, replayed
    // against an agent that asks it again.
    let mut harness = Harness::new(
        [
            tool(
                "ask_user",
                serde_json::json!({"title": "Which file?", "questions":[{"heading": "File", "body": "Which file?"}]}),
            ),
            text("asked"),
        ],
        10,
        [decision("answer", "lib.rs"), decision("finish", "")],
    );
    harness.thread.turns = vec![
        turn(UserTurnKind::InitialPrompt, "fix the bug"),
        UserTurn {
            kind: UserTurnKind::Answer,
            text: "lib.rs".into(),
            question: Some("Which file?".into()),
            reference: None,
        },
    ];

    // When: the replay runs.
    let outcome = harness.drive(&EvalBudgetConfig::default()).await;

    // Then: the simulated user saw the recorded answer as context and the pending
    // question, and answered it exactly once: one stored answer, one answer entry, one
    // user turn, one answer delivered to the agent.
    assert_eq!(outcome.status, Status::Completed, "{}", outcome.reason);
    let payloads = harness.simulator_payloads();
    assert_eq!(
        payloads[0]["original_user_messages"][1],
        serde_json::json!({"kind": "answer", "text": "lib.rs", "question": "Which file?"})
    );
    assert_eq!(
        payloads[0]["pending_question"]["title"],
        "File: Which file?"
    );
    assert!(payloads[1]["pending_question"].is_null(), "{payloads:?}");
    let answers: Vec<_> = outcome
        .conversation
        .iter()
        .filter(|entry| matches!(entry, Entry::Answer { .. }))
        .collect();
    assert_eq!(answers.len(), 1, "{:?}", outcome.conversation);
    assert_eq!(outcome.user_turns, 2);
    let delivered = sent_texts(&harness.agent)
        .iter()
        .filter(|text| text.contains("[user-answer id="))
        .count();
    assert_eq!(delivered, 1);
}

/// Answers the given questions of one group as the host would, all at once.
fn answer_group_of(runtime: &AgentRuntime, group_id: &str, answers: &[(String, String)]) {
    let items: Vec<storage::GroupAnswerItem> = answers
        .iter()
        .map(|(id, text)| storage::GroupAnswerItem {
            question_id: id.clone(),
            answer: text.clone(),
            expected_routing_revision: None,
        })
        .collect();
    runtime
        .answer_user_question_group_from_host(group_id, &items)
        .unwrap();
}

/// Answers a group of one question by its question ID.
pub(super) fn answer_by_id(runtime: &AgentRuntime, id: &str, text: &str) {
    let question = runtime.user_question(id).unwrap().unwrap();
    answer_group_of(
        runtime,
        &question.group_id,
        &[(id.to_owned(), text.to_owned())],
    );
}

#[tokio::test]
async fn only_the_last_completed_turn_is_final_when_the_user_finishes_after_several() {
    // Given: three answered turns and a user who finishes after the third.
    let harness = Harness::new(
        [text("plan"), text("progress"), text("the final answer")],
        10,
        [
            decision("reply", "go on"),
            decision("reply", "and then?"),
            decision("finish", ""),
        ],
    );

    // When: the replay runs.
    let outcome = harness.drive(&EvalBudgetConfig::default()).await;

    // Then: the final output is the third turn's, whatever came before.
    assert_eq!(outcome.status, Status::Completed, "{}", outcome.reason);
    assert_eq!(
        outcome.final_output,
        FinalOutput::Available {
            source: FinalSource::CompletedTurn,
            text: "the final answer".into(),
        }
    );
}

#[tokio::test]
async fn a_completed_replay_whose_last_turn_is_blank_has_no_final_output() {
    // Given: a root whose only answer is blank and a user who finishes.
    let harness = Harness::new([text("   ")], 10, [decision("finish", "")]);

    // When: the replay runs.
    let outcome = harness.drive(&EvalBudgetConfig::default()).await;

    // Then: it completed without a final output, and no other text fills in.
    assert_eq!(outcome.status, Status::Completed, "{}", outcome.reason);
    assert_eq!(outcome.final_output, FinalOutput::NoFinalOutput);
}
