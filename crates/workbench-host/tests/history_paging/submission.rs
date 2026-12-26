//! `CommittedMessage::submission_id`: a user row read from an input receipt names the
//! submission it was accepted as, on every route and on every way a message is sent.
use super::structured::read_all;
use super::*;
use event_bus::{EventKind, LifecycleEvent};
use providers::{ChatResponse, ContentBlock, FinishReason, Message};
use runtime::quiesce::ProviderInput;
use runtime::{AgentInvocationContext, Role, RunConfig, RuntimeError};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};
use workbench_protocol::namespaces::ConversationCommand;

mod retained_wait;

fn submission(message: &CommittedMessage) -> Option<&str> {
    message.submission_id.as_ref().map(SubmissionId::as_str)
}
fn says(message: &CommittedMessage, words: &str) -> bool {
    matches!(&message.content, MessageContent::Inline { text } if text == words)
}
/// The submission each row carrying `words` names, one entry per row.
fn named(rows: &[CommittedMessage], words: &str) -> Vec<Option<String>> {
    rows.iter()
        .filter(|m| says(m, words))
        .map(|m| submission(m).map(str::to_owned))
        .collect()
}

#[test]
fn both_history_routes_and_the_stream_name_the_submission_of_every_receipt_row() {
    let f = current_thread_fixture();
    let mut sub = f.subscribe();
    let large = "L".repeat(16385);
    for (id, text, at) in [
        ("short", "short words", 10),
        ("large", large.as_str(), 20),
        // The same words twice are two submissions, told apart by id alone.
        ("same-1", "again", 30),
        ("same-2", "again", 40),
    ] {
        input(&f, id, text, at, storage::HostInputStatus::Delivered);
    }
    saved_event(&f, 100, answer("run-1", "answer"));
    f.host.projection().refresh().unwrap();
    let live: Vec<_> = (0..5).map(|_| next_message(&f, &mut sub)).collect();

    let identity = |rows: &[CommittedMessage]| {
        rows.iter()
            .map(|m| (m.index.get(), m.role, submission(m).map(str::to_owned)))
            .collect::<Vec<_>>()
    };
    let user = |index, id: &str| (index, MessageRole::User, Some(id.to_owned()));
    let expected = vec![
        user(0, "short"),
        user(1, "large"),
        user(2, "same-1"),
        user(3, "same-2"),
        (4, MessageRole::Assistant, None),
    ];
    assert_eq!(identity(&live), expected);
    assert!(matches!(live[1].content, MessageContent::Body(_)));
    for message in &live {
        message.validate().unwrap();
    }

    for direction in [HistoryDirection::Forward, HistoryDirection::Backward] {
        assert_eq!(identity(&read_all(&f, direction, true)), expected);
    }
    dirty(&f);
    for direction in [HistoryDirection::Forward, HistoryDirection::Backward] {
        assert_eq!(identity(&read_all(&f, direction, false)), expected);
    }
    rebuild(&f);
    assert_eq!(
        identity(&read_all(&f, HistoryDirection::Forward, true)),
        expected
    );

    // A reminder is delivered through a receipt too, but no client submitted it.
    let sql = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
    sql.execute(
        "INSERT INTO reminders (id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creation_key,time_spec,state,delivered_at_ns,receiver_run_id,wake_kind)
         VALUES ('r',?1,'thread-1',0,1000000,'check','human','r','test','delivered',3000000,'run-1','running')",
        [common::project().as_str()],
    )
    .unwrap();
    let provenance = serde_json::json!({"kind":"reminder","notification_id":"reminder:r",
        "destination_thread_id":"thread-1"});
    sql.execute(
        "INSERT INTO host_input_receipts (prompt_id,run_id,root_run_id,text,status,accepted_at_ns,status_at_ns,provenance_json)
         VALUES ('harness-notice:reminder:r','run-1','run-1','','delivered',3000000,3000000,?1)",
        [provenance.to_string()],
    )
    .unwrap();
    drop(sql);
    for indexed in [true, false] {
        if indexed {
            rebuild(&f);
        } else {
            dirty(&f);
        }
        let rows = read_all(&f, HistoryDirection::Forward, indexed);
        let reminders: Vec<_> = rows
            .iter()
            .filter(|m| m.role == MessageRole::Reminder)
            .collect();
        assert_eq!(reminders.len(), 1);
        assert_eq!(submission(reminders[0]), None);
    }
}

#[test]
fn the_event_row_of_a_first_prompt_is_replaced_by_one_row_naming_its_submission() {
    let f = current_thread_fixture();
    f.thread("thread-2", "run-2", "Second");
    input(&f, "first", "hello", 10, storage::HostInputStatus::Accepted);
    let mut sub = f.subscribe();
    saved_event(
        &f,
        20,
        LifecycleEvent::TaskPromptPublished {
            run_id: "run-1".into(),
            agent_name: "Worker".into(),
            role: "Worker".into(),
            parent_run_id: None,
            prompt: "expanded".into(),
            user_text: Some("hello".into()),
            skills: vec![],
        },
    );
    f.host.projection().refresh().unwrap();
    let event_row = next_message(&f, &mut sub);
    assert!(says(&event_row, "hello"));
    assert_eq!(submission(&event_row), None);
    assert_eq!(messages(&f), std::slice::from_ref(&event_row));

    deliver(&f, "first");
    saved_event(&f, 30, answer("run-2", "elsewhere"));
    f.host.projection().refresh().unwrap();
    let (before, _) = events_until_message(&f, &mut sub, "run-2");
    assert_eq!(before, [invalidated("thread-1")]);
    let rows = messages(&f);
    assert_eq!(
        rows,
        [CommittedMessage {
            submission_id: Some(SubmissionId::new("first").unwrap()),
            ..event_row
        }]
    );
}

/// One request of a run, held until the test releases it.
struct Call {
    run: String,
    release: oneshot::Sender<()>,
}

/// Answers an agent request only when the test releases it.
struct GatedModel {
    calls: mpsc::UnboundedSender<Call>,
    /// The next answer calls the `wait` tool instead of ending the turn.
    wait_next: Arc<AtomicBool>,
    /// The last request of each run, which a restart checkpoint records.
    inputs: Mutex<BTreeMap<String, ProviderInput>>,
}

#[async_trait::async_trait]
impl runtime::AgentModel for GatedModel {
    async fn complete(
        &self,
        context: &AgentInvocationContext,
        _: Role,
        messages: &[Message],
        tools: &[providers::ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        if context.purpose == event_bus::RequestPurpose::Agent {
            self.inputs.lock().unwrap().insert(
                context.run_id.clone(),
                provider_input(&context.run_id, messages, tools),
            );
            let (release, released) = oneshot::channel();
            let call = Call {
                run: context.run_id.clone(),
                release,
            };
            if self.calls.send(call).is_ok() && released.await.is_ok() {
                let (block, finish_reason) = if self.wait_next.swap(false, Ordering::SeqCst) {
                    let wait = ContentBlock::ToolUse {
                        id: "wait".into(),
                        name: "wait".into(),
                        input: serde_json::json!({}),
                    };
                    (wait, FinishReason::ToolUse)
                } else {
                    let done = ContentBlock::Text {
                        text: "done".into(),
                    };
                    (done, FinishReason::Stop)
                };
                return Ok(ChatResponse {
                    message: Message {
                        role: providers::Role::Assistant,
                        content: vec![block],
                    },
                    usage: Default::default(),
                    usage_reported: true,
                    finish_reason,
                });
            }
        }
        std::future::pending().await
    }

    fn selected_model(&self, role: Role, _: Option<&str>) -> String {
        format!("test-{}", role.name().to_lowercase())
    }

    fn checkpoint_provider_input(&self, run_id: &str) -> Option<ProviderInput> {
        self.inputs.lock().unwrap().get(run_id).cloned()
    }

    fn validate_checkpoint_compatibility(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[runtime::RoutePinRecord],
        _: Option<&ProviderInput>,
    ) -> Result<(), RuntimeError> {
        Ok(())
    }
}

fn provider_input(run: &str, messages: &[Message], tools: &[providers::ToolSpec]) -> ProviderInput {
    ProviderInput {
        profile: "test".into(),
        protocol: model::ApiProtocol::OpenAiCompletions,
        edit_tool: config::EditToolConfig::Edit,
        affinity_key: run.into(),
        replay: None,
        request: providers::ChatRequest {
            sdk_boundary: None,
            model: "test".into(),
            messages: messages.to_vec(),
            tools: tools.to_vec(),
            tool_choice: None,
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            service_tier: None,
            output_schema: None,
            observation: None,
            responses_replay: None,
            access_program: None,
        },
    }
}

/// A real runtime over a store, on an executor that runs only while the test waits for it,
/// so the state between a command and the run's next step can be read. Runtime events reach
/// storage only when the test hands them to the recorder.
struct Live {
    rt: tokio::runtime::Runtime,
    dir: tempfile::TempDir,
    store: storage::Storage,
    runtime: AgentRuntime,
    host: CommandHost,
    bridge: recorder::storage_bridge::StorageBridge,
    events: event_bus::EventReceiver,
    calls: mpsc::UnboundedReceiver<Call>,
    /// Requests of other runs than the one waited for, left unanswered.
    held: Vec<Call>,
    sub: workbench_host::subscriptions::Subscription,
    wait_next: Arc<AtomicBool>,
}

impl Live {
    fn new() -> Self {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = storage::Storage::open(Self::config(dir.path())).unwrap();
        Self::on(rt, dir, store)
    }

    /// The host of a later incarnation: a new runtime over the same store.
    fn restarted(self) -> Self {
        Self::on(self.rt, self.dir, self.store)
    }

    fn config(dir: &std::path::Path) -> storage::StorageConfig {
        storage::StorageConfig {
            db_path: dir.join("host.db"),
            ..Default::default()
        }
    }

    fn on(rt: tokio::runtime::Runtime, dir: tempfile::TempDir, store: storage::Storage) -> Self {
        let bus = Arc::new(event_bus::EventBus::new(1024));
        let events = bus.subscribe_for_storage();
        let (sender, calls) = mpsc::unbounded_channel();
        let wait_next = Arc::new(AtomicBool::new(false));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(GatedModel {
                calls: sender,
                wait_next: wait_next.clone(),
                inputs: Mutex::default(),
            }),
        )
        .with_run_store(
            runtime::RunStore::open(&Self::config(dir.path()), store.handle()).unwrap(),
        );
        let host = common::host_with_project(&rt, runtime.clone(), dir.path());
        let bridge = recorder::storage_bridge::StorageBridge::new(store.handle(), "session");
        let sub = host
            .projection()
            .subscribe_with_snapshot(&Subscribe {
                scope: SubscriptionScope::All,
                after: None,
            })
            .unwrap();
        Self {
            rt,
            dir,
            store,
            runtime,
            host,
            bridge,
            events,
            calls,
            held: Vec::new(),
            sub,
            wait_next,
        }
    }

    fn send(&mut self, message: SendChat) -> runtime::RunId {
        self.host
            .handle_command(
                Command::Conversation(ConversationCommand::SendChat(message)),
                common::web(),
            )
            .unwrap()
            .run_id
            .unwrap()
            .as_str()
            .parse()
            .unwrap()
    }

    /// Runs the executor until `run` asks the model, and returns what releases that answer.
    fn next_request(&mut self, run: runtime::RunId) -> oneshot::Sender<()> {
        let run = run.to_string();
        loop {
            let call = self
                .rt
                .block_on(self.calls.recv())
                .expect("the model is alive");
            if call.run == run {
                return call.release;
            }
            self.held.push(call);
        }
    }

    /// Answers the held request and runs the executor until the turn is completed.
    fn complete_turn(&mut self, run: runtime::RunId, release: oneshot::Sender<()>) {
        release.send(()).unwrap();
        let run = run.to_string();
        loop {
            let event = self.rt.block_on(self.events.recv()).unwrap();
            self.bridge.handle_event(&event).unwrap();
            if matches!(
                &event.kind,
                EventKind::Lifecycle(LifecycleEvent::TurnCompleted { run_id, .. }) if *run_id == run
            ) {
                return;
            }
        }
    }

    /// Records what the runtime has published and returns what clients are told of it,
    /// without letting any run take another step.
    fn published(&mut self) -> Vec<UiEvent> {
        for event in self.events.drain_pending_snapshot() {
            self.bridge.handle_event(&event).unwrap();
        }
        self.host.projection().refresh().unwrap();
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let mut published = Vec::new();
        while let std::task::Poll::Ready(Some(envelope)) =
            std::future::Future::poll(std::pin::pin!(self.sub.recv()), &mut cx)
        {
            if let UiEvent::Projection(ProjectionEvent::ResyncRequired { reason }) = &envelope.event
            {
                panic!("unexpected resync: {reason:?}");
            }
            published.push(envelope.event);
        }
        published
    }

    fn rows(&self, thread: &str) -> Vec<CommittedMessage> {
        let Query::Conversation(ConversationQuery::ReadCommittedHistory(mut query)) =
            history(PageRequest {
                cursor: None,
                limit: 200,
            })
        else {
            panic!()
        };
        query.thread = ThreadId::new(thread).unwrap();
        let reply = self
            .host
            .handle_query(
                &SessionId::new("session").unwrap(),
                &Query::Conversation(ConversationQuery::ReadCommittedHistory(query)),
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap();
        let QueryReply::Conversation(ConversationReply::CommittedHistory(page)) = reply else {
            panic!("{reply:?}")
        };
        assert!(page.next_cursor.is_none());
        page.items
    }
}

fn committed<'a>(events: &'a [UiEvent], words: &str) -> Vec<Option<&'a str>> {
    events
        .iter()
        .filter_map(|event| match event {
            UiEvent::Conversation(ConversationEvent::MessageCommitted { message })
                if says(message, words) =>
            {
                Some(submission(message))
            }
            _ => None,
        })
        .collect()
}
/// A message sent while the run is working is no row until it is delivered.
fn assert_follow_up_is_a_row_once_delivered(
    live: &mut Live,
    run: runtime::RunId,
    release: oneshot::Sender<()>,
    thread: &str,
) {
    let target = live.send(common::send(thread, "follow-up", "one more thing"));
    assert_eq!(target, run);
    let before = live.published();
    assert_eq!(
        committed(&before, "one more thing"),
        Vec::<Option<&str>>::new()
    );
    let rows = live.rows(thread);
    assert_eq!(named(&rows, "one more thing"), Vec::<Option<String>>::new());
    assert!(rows.iter().all(|m| submission(m) != Some("follow-up")));

    release.send(()).unwrap();
    let _next = live.next_request(run);
    live.published();
    assert_eq!(
        named(&live.rows(thread), "one more thing"),
        [Some("follow-up".to_owned())]
    );
}

#[test]
fn a_new_run_shows_its_first_prompt_without_an_id_until_delivery() {
    let mut live = Live::new();
    let run = live
        .host
        .handle_command(
            Command::Conversation(ConversationCommand::CreateExecution(common::send(
                "thread-1", "sub-1", "hello",
            ))),
            common::web(),
        )
        .unwrap()
        .run_id
        .unwrap()
        .as_str()
        .parse()
        .unwrap();
    let before = live.published();
    assert_eq!(committed(&before, "hello"), [None]);
    assert_eq!(named(&live.rows("thread-1"), "hello"), [None]);

    let _request = live.next_request(run);
    let after = live.published();
    let notices = after
        .iter()
        .filter(|event| **event == invalidated("thread-1"))
        .count();
    assert_eq!(notices, 1);
    assert_eq!(
        named(&live.rows("thread-1"), "hello"),
        [Some("sub-1".to_owned())]
    );
}

#[test]
fn a_send_to_a_running_run_is_a_row_only_once_delivered() {
    let mut live = Live::new();
    let run = live.send(common::send("thread-1", "sub-1", "hello"));
    let release = live.next_request(run);
    live.published();
    assert_follow_up_is_a_row_once_delivered(&mut live, run, release, "thread-1");
}

#[test]
fn a_follow_up_to_a_lane_is_a_row_only_once_delivered() {
    let mut live = Live::new();
    let config = RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        project_root: Some(live.dir.path().into()),
        ..Default::default()
    };
    let lead = {
        let _executor = live.rt.enter();
        live.runtime
            .delegate_chat("lead", Role::Orchestrator, "manage lanes".into(), config)
            .unwrap()
    };
    let _lead_request = live.next_request(lead);
    let brief = serde_json::from_value(serde_json::json!({
        "objective": "objective", "inputs": [], "deliverables": ["patch"],
        "acceptance_criteria": ["review"], "constraints": [], "workspace": {},
        "report_policy": "attached"
    }))
    .unwrap();
    let lane = {
        let _executor = live.rt.enter();
        live.runtime.open_lane(lead, "open-1", brief).unwrap()
    };
    let release = live.next_request(lane.root_run_id);
    seed_thread_binding(&live, &lane.thread_id);
    live.published();
    assert_follow_up_is_a_row_once_delivered(&mut live, lane.root_run_id, release, &lane.thread_id);
}

/// The project a client's message to `thread` is checked against.
fn seed_thread_binding(live: &Live, thread: &str) {
    live.store
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: thread.into(),
            project_id: Some(common::project().to_string()),
            project_root: Some(live.dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        }])
        .unwrap();
}

#[test]
fn a_follow_up_to_a_restored_run_is_a_row_with_its_id_at_once() {
    let mut live = Live::new();
    let run = live.send(common::send("thread-1", "sub-1", "hello"));
    let release = live.next_request(run);
    live.complete_turn(run, release);
    live.runtime.cancel(run).unwrap();
    live.rt.block_on(live.runtime.wait(run)).unwrap();
    live.published();

    let mut live = live.restarted();
    let target = live.send(common::send("thread-1", "sub-2", "and after the restart"));
    assert_eq!(target, run);
    // The run has not taken a step yet: the receipt row is already there, and it is the only one.
    live.published();
    assert_eq!(
        named(&live.rows("thread-1"), "and after the restart"),
        [Some("sub-2".to_owned())]
    );

    let _request = live.next_request(run);
    live.published();
    let rows = live.rows("thread-1");
    assert_eq!(
        named(&rows, "and after the restart"),
        [Some("sub-2".to_owned())]
    );
    assert_eq!(named(&rows, "hello"), [Some("sub-1".to_owned())]);
}

// The new root of a fork is a restored run, so it publishes no prompt event, and its receipt is
// accepted before it is delivered: there is no row until then.
#[test]
fn the_new_root_of_a_fork_is_a_row_naming_its_submission_once_delivered() {
    let mut live = Live::new();
    let source = live.send(common::send("thread-1", "sub-1", "hello"));
    let release = live.next_request(source);
    live.complete_turn(source, release);
    live.published();
    let context_len = live
        .rows("thread-1")
        .iter()
        .find_map(|m| m.context_len)
        .expect("the turn boundary of the source");

    let mut fork = common::send("thread-fork", "sub-fork", "another direction");
    fork.fork_seed = Some(ForkSeed {
        source_run_id: RunId::new(source.to_string()).unwrap(),
        context_len,
    });
    let run = live.send(fork);
    assert_ne!(run, source);
    let before = live.published();
    assert_eq!(
        committed(&before, "another direction"),
        Vec::<Option<&str>>::new()
    );
    assert!(live.rows("thread-fork").is_empty());

    let _request = live.next_request(run);
    let after = live.published();
    assert_eq!(committed(&after, "another direction"), [Some("sub-fork")]);
    assert_eq!(
        named(&live.rows("thread-fork"), "another direction"),
        [Some("sub-fork".to_owned())]
    );
}
