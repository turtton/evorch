//! The model refresh (F) on its own, over a fixed sequence of stored changes. F is called
//! directly, so the body pass and the background loop never run, and every step is
//! synchronous: nothing waits for a clock.
//!
//! `refresh_sequence_publishes_what_each_change_means` asserts what every step publishes.
//! `dump_refresh_sequence` (ignored) prints a normalized record of every step, so that two builds
//! of F can be compared byte for byte:
//! `cargo nextest run -p workbench-host --run-ignored only --no-capture dump_refresh_sequence`.

use super::*;
use event_bus::EventKind;
use rusqlite::params;
use sandbox::approval::{
    ApprovalDecision, ApprovalProvenance, ApprovalRequest, ApprovalWaitKind, PendingApproval,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use workbench_protocol::conversation::ReminderHold;
use workbench_protocol::envelope::Surface;

const CODE: &str = event_bus::event::diagnostic_codes::WORKBENCH_MODEL_ROW_SKIPPED;

/// Holds each run it is told to hold at the request estimate, Running, until its gate is dropped.
struct Gated {
    arrived: tokio::sync::Notify,
    gates: Mutex<VecDeque<std::sync::mpsc::Receiver<()>>>,
}

impl Gated {
    /// The next run to reach the estimate stops there until the returned sender is dropped.
    fn hold(&self) -> std::sync::mpsc::Sender<()> {
        let (gate, held) = std::sync::mpsc::channel();
        self.gates.lock().unwrap().push_back(held);
        gate
    }
}

#[async_trait::async_trait]
impl AgentModel for Gated {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test-model".into()
    }
    fn catalog_context_window(&self, _: &str) -> Option<u64> {
        let gate = self.gates.lock().unwrap().pop_front();
        if let Some(gate) = gate {
            self.arrived.notify_one();
            let _ = gate.recv();
        }
        Some(12_000)
    }
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        std::future::pending().await
    }
}

/// What one call of F did.
struct Step {
    events: Vec<UiEvent>,
    told: Vec<(String, Option<String>)>,
    epoch_changed: bool,
    removal: String,
    skips: String,
    models: Models,
}

impl Step {
    fn labels(&self) -> Vec<String> {
        self.events.iter().map(label).collect()
    }
}

fn label(event: &UiEvent) -> String {
    match event {
        UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread }) => {
            format!("thread:{}", thread.id.as_str())
        }
        UiEvent::Execution(ExecutionEvent::RunChanged { run }) => {
            format!("run:{}", run.id.as_str())
        }
        UiEvent::Questions(QuestionsEvent::QuestionChanged { question }) => {
            format!("question:{}", question.id.as_str())
        }
        UiEvent::Approvals(ApprovalsEvent::ApprovalChanged { approval }) => {
            format!("approval:{:?}", approval.state)
        }
        UiEvent::Conversation(ConversationEvent::InputReceiptChanged { receipt }) => {
            format!("receipt:{}", receipt.submission_id.as_str())
        }
        UiEvent::Lifecycle(WireLifecycleEvent::CoreStatusChanged { .. }) => "status".into(),
        other => format!("{other:?}"),
    }
}

struct World {
    dir: tempfile::TempDir,
    root: PathBuf,
    store: storage::Storage,
    runtime: AgentRuntime,
    model: Arc<Gated>,
    p: Arc<Projection>,
    diagnostics: event_bus::EventReceiver,
    /// Dropping a gate lets its run go on; they are dropped last.
    _gates: Vec<std::sync::mpsc::Sender<()>>,
    /// A pending approval is cancelled when its handle is dropped.
    pending: Vec<PendingApproval>,
    approval_ids: Vec<String>,
    steps: Vec<Value>,
}

impl World {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("host.db"),
            ..Default::default()
        };
        let store = storage::Storage::open(config.clone()).unwrap();
        // Large enough that the run events of the live runs never overflow it: the diagnostics
        // are counted after each step, and a lagged receiver would hide one.
        let bus = Arc::new(EventBus::new(4096));
        let model = Arc::new(Gated {
            arrived: Default::default(),
            gates: Default::default(),
        });
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus.clone())),
            model.clone(),
        )
        .with_sequential_run_ids()
        .with_run_store(runtime::RunStore::open(&config, store.handle()).unwrap());
        // The replay buffer keeps every event, so that each step can be read back from it.
        let limits = SubscriptionLimits {
            replay_events: usize::MAX,
            replay_bytes: usize::MAX,
            ..Default::default()
        };
        let p = Projection::with_activity_clock(
            runtime.clone(),
            &tokio::runtime::Handle::current(),
            limits,
            None,
            Arc::new(|| std::time::Duration::ZERO),
            BackgroundPhase::Staged,
        );
        p.configure(vec![(ProjectId::new("project").unwrap(), root.clone())]);
        let diagnostics = bus.subscribe();
        Self {
            dir,
            root,
            store,
            runtime,
            model,
            p,
            diagnostics,
            _gates: Vec::new(),
            pending: Vec::new(),
            approval_ids: Vec::new(),
            steps: Vec::new(),
        }
    }

    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.path().join("host.db")).unwrap()
    }

    fn thread(&self, sql: &rusqlite::Connection, id: &str, updated: i64) {
        sql.execute(
            "INSERT INTO threads(thread_id,project_id,project_root,title,created_at_ns,\
             updated_at_ns,source) VALUES(?1,'project',?2,?1,0,?3,'host')",
            params![id, self.root.to_string_lossy(), updated],
        )
        .unwrap();
    }

    /// A saved run of `thread`, a child of `parent` when it has one.
    fn saved_run(
        &self,
        sql: &rusqlite::Connection,
        thread: &str,
        run: &str,
        parent: Option<&str>,
        phase: &str,
    ) {
        sql.execute(
            "INSERT INTO run_contexts(run_id,role,name,parent_run_id,config_json,checkpoints_json,\
             terminal_phase,restorable,updated_at_ns) VALUES(?1,'worker',?1,?2,'{}','[]',?3,0,0)",
            params![run, parent, phase],
        )
        .unwrap();
        sql.execute(
            "INSERT INTO thread_runs(run_id,thread_id,root_run_id,depth) VALUES(?1,?2,?3,?4)",
            params![
                run,
                thread,
                parent.unwrap_or(run),
                i64::from(parent.is_some())
            ],
        )
        .unwrap();
    }

    fn question(&self, nonce: &str, run: &str) -> event_bus::UserQuestion {
        let question = event_bus::UserQuestion::new_single(
            nonce,
            run,
            run,
            run,
            "which?",
            vec!["A".into()],
            true,
        );
        self.store.handle().create_user_question(&question).unwrap();
        question
    }

    /// An accepted submission of `run` that a person sent, with the data to edit it.
    fn submission(&self, run: &str, prompt: &str) {
        let handle = self.store.handle();
        handle
            .append_host_input_accepted(
                &[],
                &[],
                None,
                &storage::HostInputReceipt {
                    provenance: storage::HostInputProvenance::User,
                    prompt_id: prompt.into(),
                    run_id: run.into(),
                    root_run_id: run.into(),
                    text: format!("words of {prompt}"),
                    status: storage::HostInputStatus::Accepted,
                    reason: None,
                    accepted_at_ns: 1_000,
                    status_at_ns: 1_000,
                    evidence_id: None,
                },
            )
            .unwrap();
        let provenance = Provenance::human(Surface::Desktop, ClientId::new("client").unwrap());
        handle
            .record_host_chat_submission(
                &storage::HostChatSubmission {
                    submission_id: prompt.into(),
                    fingerprint: format!("fingerprint-{prompt}"),
                    run_id: run.into(),
                    provenance_json: serde_json::to_string(&provenance).unwrap(),
                    accepted_at_ns: 1_000,
                },
                storage::HostChatSubmissionEdit::new(&format!("words of {prompt}"), 0, 0).as_ref(),
            )
            .unwrap();
    }

    fn deliver(&self, prompt: &str) {
        self.store
            .handle()
            .transition_host_inputs(&[storage::HostInputTransition::new(
                prompt,
                storage::HostInputStatus::Delivered,
                None,
            )])
            .unwrap();
    }

    /// Starts a run of `thread` and waits until it is Running at the request estimate.
    async fn live_run(&mut self, thread: &str) -> String {
        self._gates.push(self.model.hold());
        let run = self
            .runtime
            .delegate_chat(
                thread,
                Role::Worker,
                "hello".into(),
                runtime::RunConfig {
                    project_root: Some(self.root.clone()),
                    ..Default::default()
                },
            )
            .unwrap();
        self.model.arrived.notified().await;
        // Starting a run stamps its thread with the wall clock, which the record cannot hold.
        self.sql()
            .execute(
                "UPDATE threads SET updated_at_ns = 1000 WHERE thread_id = ?1",
                [thread],
            )
            .unwrap();
        run.to_string()
    }

    /// The thread, its runs, receipts and questions, and the reminders of two threads of the
    /// sidebar, one of them archived. Returns the live run that also has a saved row.
    async fn seed(&mut self) -> String {
        let sql = self.sql();
        for (thread, updated) in [
            ("t-a", 90),
            ("t-e", 80),
            ("t-live", 70),
            ("t-live2", 60),
            ("t-gone", 50),
            ("t-r1", 40),
            ("t-r2", 30),
        ] {
            self.thread(&sql, thread, updated);
        }
        // t-a: a finished root and a child that waits.
        self.saved_run(&sql, "t-a", "run-a0", None, "done");
        self.saved_run(&sql, "t-a", "run-a1", Some("run-a0"), "waiting");
        // t-e: two running roots, the later one inserted first.
        self.saved_run(&sql, "t-e", "run-e2", None, "running");
        self.saved_run(&sql, "t-e", "run-e1", None, "running");
        self.saved_run(&sql, "t-gone", "run-g0", None, "done");
        for thread in ["t-r1", "t-r2"] {
            sql.execute(
                "INSERT INTO reminders(id,project_id,thread_id,created_at_ns,due_at_ns,body,\
                 creator_kind,creation_key,time_spec,state,revision) VALUES (?1,'project',?1,0,\
                 300000000000,'work','human',?1,'{\"absolute\":300000000000}','scheduled',1)",
                [thread],
            )
            .unwrap();
        }
        drop(sql);

        // One pending question on a running root of t-e, also linked to the run of t-a: it is
        // counted for the thread of its requester, not for the one that lists it.
        let pending = self.question("open", "run-e2");
        self.store
            .handle()
            .bind_user_questions("run-e2", "run-a0", std::slice::from_ref(&pending.id))
            .unwrap();
        // An answered one on the finished root of t-a.
        let answered = self.question("answered", "run-a0");
        self.store
            .handle()
            .answer_user_question_group(
                &answered.group_id,
                &[storage::GroupAnswerItem {
                    question_id: answered.id.clone(),
                    answer: "A".into(),
                    expected_routing_revision: None,
                }],
                &event_bus::AnswerOrigin::Host {
                    channel: Default::default(),
                },
                &[],
            )
            .unwrap();
        self.question("gone", "run-g0");
        // Receipts of the waiting child of t-a: one already delivered, one still queued.
        self.submission("run-a1", "prompt-delivered");
        self.deliver("prompt-delivered");
        self.submission("run-a1", "prompt-queued");
        self.submission("run-g0", "prompt-gone");

        // The sidebar file, which holds the archive state of the threads with reminders.
        let store = workspace_state::SidebarStore::new(self.dir.path().join("sidebar.json"));
        let mut document = workspace_state::SidebarDocument::default();
        let project = workspace_state::ProjectId::new("project");
        document
            .sidebar
            .add_project(project.clone(), "repo", &self.root)
            .unwrap();
        for id in ["t-r1", "t-r2"] {
            document
                .sidebar
                .threads
                .push(workspace_state::ThreadRecord::new(
                    workspace_state::ThreadId::new(id),
                    project.clone(),
                    id,
                ));
        }
        document
            .sidebar
            .set_family_archived(&workspace_state::ThreadId::new("t-r2"), true, 1)
            .unwrap();
        document.sidebar.refresh_derived();
        store.write(&store.lock().unwrap(), &document).unwrap();
        self.p.set_reminder_archive(Some(
            crate::areas::workspace::SidebarArchiveReader::at_path(store.path()),
        ));

        // A live run whose saved row (finished) is replaced by what the runtime says.
        let live = self.live_run("t-live").await;
        self.store
            .handle()
            .upsert_run_context(&storage::RunContextRecord {
                run_id: live.clone(),
                role: "worker".into(),
                name: live.clone(),
                parent_run_id: None,
                config_json: r#"{"thread_id":"t-live"}"#.into(),
                messages_json: "[]".into(),
                checkpoints_json: "[]".into(),
                terminal_phase: "Done".into(),
                restorable: false,
                updated_at_ns: 1,
                host_inputs_json: "[]".into(),
            })
            .unwrap();
        live
    }

    /// One call of F, and everything it did.
    fn refresh(&mut self, name: &str) -> Step {
        let (before, epoch, sequence) = {
            let state = self.p.state.lock().unwrap();
            (state.models.clone(), state.epoch, state.sequence)
        };
        {
            let mut refresh = self.p.model_refresh.lock().unwrap();
            self.p.refresh_models_serialized(&mut refresh, &[]).unwrap();
        }
        let skips = format!("{:?}", self.p.model_refresh.lock().unwrap().skips);
        // F tells the bus about a skipped row before it returns, so the notice is already here.
        let (received, lagged) = self.diagnostics.drain_pending_snapshot_counting_lag();
        assert_eq!(lagged, 0, "{name}: the diagnostics receiver lagged");
        let told: Vec<_> = received
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::Diagnostic(d) if d.code == CODE => Some((d.detail, d.thread_id)),
                _ => None,
            })
            .collect();
        let state = self.p.state.lock().unwrap();
        let epoch_changed = state.epoch != epoch;
        // After an epoch change the replay holds only what the step published since.
        let published: Vec<_> = state
            .replay
            .iter()
            .filter(|entry| epoch_changed || entry.cursor.sequence.get() > sequence)
            .collect();
        let events: Vec<_> = published.iter().map(|entry| entry.event.clone()).collect();
        let removal = format!("{:?}", Removal::between(&before, &state.models));
        let record = json!({
            "step": name,
            "models": models_json(&state.models),
            "skips": skips,
            "diagnostics": told,
            "events": published.iter().map(|entry| json!({
                "event": serde_json::to_value(&entry.event).unwrap(),
                "lost": serde_json::to_value(&entry.lost).unwrap(),
            })).collect::<Vec<_>>(),
            "epoch_changed": epoch_changed,
            "removal": removal,
        });
        let models = state.models.clone();
        drop(state);
        assert_revisions(name, &models);
        self.steps.push(record);
        Step {
            events,
            told,
            epoch_changed,
            removal,
            skips,
            models,
        }
    }

    fn register_approval(&mut self, run: &str, thread: &str) -> sandbox::approval::ApprovalId {
        let pending = self
            .p
            .approval_registry()
            .register(
                ApprovalRequest {
                    kind: ApprovalWaitKind::Prepared,
                    run_id: run,
                    thread_id: Some(thread),
                    tool_name: "shell",
                    call_id: "call",
                    input: Some(json!({"command": "ls"})),
                },
                std::time::Duration::from_secs(3600),
            )
            .unwrap();
        let id = pending.id().clone();
        self.approval_ids.push(id.value.clone());
        self.pending.push(pending);
        id
    }

    fn approve(&self, id: &sandbox::approval::ApprovalId) {
        let registry = self.p.approval_registry();
        let revision = registry.get(id).unwrap().revision;
        registry
            .resolve(
                id,
                revision,
                ApprovalDecision::Approve,
                ApprovalProvenance::DESKTOP,
            )
            .unwrap();
    }

    /// The record of every step so far with what differs between runs replaced: an approval's
    /// identity and the core epoch it was issued in, and the temporary paths.
    fn dump(&self) -> String {
        let mut steps = Value::Array(self.steps.clone());
        mask_epochs(&mut steps);
        let mut text = serde_json::to_string_pretty(&steps).unwrap();
        text = text.replace(&self.root.to_string_lossy().into_owned(), "<root>");
        text = text.replace(&self.dir.path().to_string_lossy().into_owned(), "<dir>");
        for (n, id) in self.approval_ids.iter().enumerate() {
            text = text.replace(id, &format!("approval-{n}"));
        }
        text
    }
}

fn mask_epochs(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                if key == "core_epoch" {
                    *value = Value::from("<epoch>");
                } else {
                    mask_epochs(value);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(mask_epochs),
        _ => {}
    }
}

fn models_json(models: &Models) -> Value {
    json!({
        "projects": models.projects,
        "threads": models.threads,
        "runs": models.runs,
        "questions": models.questions,
        "approvals": models.approvals,
        "receipts": models.receipts,
        "waiting_lanes": models.waiting_lanes,
        "shell_jobs": models.shell_jobs,
    })
}

/// Every revision is the hash of its summary with the revision field zeroed.
fn assert_revisions(step: &str, models: &Models) {
    for run in models.runs.values() {
        let zeroed = RunSummary {
            revision: Revision(0),
            ..run.clone()
        };
        assert_eq!(
            run.revision,
            queries::revision(&zeroed),
            "{step}: revision of run {}",
            run.id.as_str()
        );
    }
    for thread in models.threads.values() {
        let zeroed = ThreadSummary {
            revision: Revision(0),
            ..thread.summary.clone()
        };
        assert_eq!(
            thread.summary.revision,
            queries::revision(&zeroed),
            "{step}: revision of thread {}",
            thread.summary.id.as_str()
        );
    }
}

fn skipped(kind: &str, thread: &str) -> (String, Option<String>) {
    (format!("kind={kind} count=1"), Some(thread.into()))
}

struct Sequence {
    world: World,
    live: String,
    live2: String,
    steps: Vec<Step>,
}

/// F1..F9 in order.
async fn sequence() -> Sequence {
    let mut world = World::new().await;
    let live = world.seed().await;
    let mut steps = Vec::new();
    // F1: first read.
    steps.push(world.refresh("first read"));
    // F2: nothing changed.
    steps.push(world.refresh("unchanged"));
    // F3: an approval to decide for the waiting run of t-a.
    let approval = world.register_approval("run-a1", "t-a");
    steps.push(world.refresh("approval pending"));
    // F4: decided.
    world.approve(&approval);
    steps.push(world.refresh("approval decided"));
    // F5: the queued submission is delivered, through SQLite.
    world.deliver("prompt-queued");
    steps.push(world.refresh("submission delivered"));
    // F6: a second live run, on a thread that had no active run.
    let live2 = world.live_run("t-live2").await;
    steps.push(world.refresh("live run added"));
    // F7: a thread is deleted.
    {
        let sql = world.sql();
        sql.execute(
            "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES('t-gone','t-gone',0)",
            [],
        )
        .unwrap();
        sql.execute(
            "INSERT INTO run_tombstones(run_id,thread_id,family_key) VALUES('run-g0','t-gone','t-gone')",
            [],
        )
        .unwrap();
    }
    steps.push(world.refresh("thread deleted"));
    // F8: the saved row of a run and a question payload become unreadable.
    {
        let sql = world.sql();
        sql.execute(
            "UPDATE run_contexts SET name = ?1 WHERE run_id = 'run-a0'",
            [vec![0xff_u8, 0x00, 0xfe]],
        )
        .unwrap();
        sql.execute(
            "UPDATE user_questions SET payload = ?1 WHERE id = 'question-answered-0'",
            [vec![0xff_u8, 0x00, 0xfe]],
        )
        .unwrap();
    }
    steps.push(world.refresh("rows unreadable"));
    // F9: nothing changed, the damage is still there.
    steps.push(world.refresh("unchanged again"));
    Sequence {
        world,
        live,
        live2,
        steps,
    }
}

fn run_of<'a>(models: &'a Models, id: &str) -> &'a RunSummary {
    models.runs.get(id).unwrap_or_else(|| panic!("run {id}"))
}

fn thread_of<'a>(models: &'a Models, id: &str) -> &'a ThreadView {
    models
        .threads
        .get(id)
        .unwrap_or_else(|| panic!("thread {id}"))
}

/// Everything but the runs and threads in `except` is as it was.
fn assert_same_but(before: &Models, after: &Models, runs: &[&str], threads: &[&str]) {
    for (id, run) in &before.runs {
        if !runs.contains(&id.as_str()) {
            assert_eq!(after.runs.get(id), Some(run), "run {id}");
        }
    }
    for (id, thread) in &before.threads {
        if !threads.contains(&id.as_str()) {
            assert_eq!(after.threads.get(id), Some(thread), "thread {id}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refresh_sequence_publishes_what_each_change_means() {
    let Sequence {
        world,
        live,
        live2,
        steps,
    } = sequence().await;
    let [f1, f2, f3, f4, f5, f6, f7, f8, f9] = steps.as_slice() else {
        panic!("nine steps")
    };

    // F1: everything is new. The first running run, by id, is the thread's active run; a
    // pending question of the requester's thread outranks Running; the live run replaces the
    // saved row of the same id; the archived thread's reminder is held.
    assert!(!f1.events.is_empty());
    assert!(!f1.epoch_changed);
    assert!(f1.told.is_empty());
    let t_e = thread_of(&f1.models, "t-e");
    assert_eq!(t_e.active_run.as_ref().map(|r| r.as_str()), Some("run-e1"));
    assert_eq!(t_e.pending_questions, 1);
    assert_eq!(t_e.summary.state, ThreadState::WaitingForUser);
    let t_a = thread_of(&f1.models, "t-a");
    assert_eq!(t_a.active_run.as_ref().map(|r| r.as_str()), Some("run-a1"));
    assert_eq!(
        t_a.pending_questions, 0,
        "the linked question is counted for its requester"
    );
    assert_eq!(t_a.summary.state, ThreadState::Running);
    let t_live = thread_of(&f1.models, "t-live");
    assert_eq!(
        t_live.active_run.as_ref().map(|r| r.as_str()),
        Some(live.as_str())
    );
    assert_eq!(t_live.summary.state, ThreadState::Running);
    assert_eq!(run_of(&f1.models, &live).phase, RunPhase::Running);
    assert_eq!(run_of(&f1.models, "run-a0").phase, RunPhase::Done);
    assert_eq!(thread_of(&f1.models, "t-live2").active_run, None);
    let reminders = |id: &str| {
        thread_of(&f1.models, id)
            .summary
            .reminders
            .clone()
            .unwrap_or_else(|| panic!("{id} has reminders"))
    };
    assert_eq!(reminders("t-r2").held, Some(ReminderHold::Archived));
    assert_eq!(reminders("t-r1").held, None);
    assert_eq!(
        f1.models.receipts["prompt-delivered"].state,
        InputReceiptState::Delivered
    );
    assert!(f1.models.receipts["prompt-delivered"].preview.is_none());
    assert_eq!(
        f1.models.receipts["prompt-queued"].state,
        InputReceiptState::Accepted
    );
    assert!(f1.models.receipts["prompt-queued"].preview.is_some());

    // F2: nothing changed, so nothing is published or reported.
    assert!(f2.events.is_empty(), "{:?}", f2.labels());
    assert!(f2.told.is_empty());
    assert!(!f2.epoch_changed);
    assert_eq!(f2.skips, f1.skips);
    assert_same_but(&f1.models, &f2.models, &[], &[]);

    // F3: the pending approval moves its run and that run's thread, and nothing else.
    assert_eq!(
        f3.labels(),
        ["thread:t-a", "run:run-a1", "approval:Pending"]
    );
    assert_eq!(
        run_of(&f3.models, "run-a1").phase,
        RunPhase::WaitingForApproval
    );
    assert_eq!(run_of(&f3.models, "run-a1").waiting_kind, None);
    assert_ne!(
        run_of(&f3.models, "run-a1").revision,
        run_of(&f2.models, "run-a1").revision
    );
    let t_a = thread_of(&f3.models, "t-a");
    assert_eq!(t_a.pending_approvals, 1);
    assert_eq!(t_a.summary.state, ThreadState::WaitingForApproval);
    assert_same_but(&f2.models, &f3.models, &["run-a1"], &["t-a"]);

    // F4: decided, the run and its thread are as they were before the approval.
    assert_eq!(
        f4.labels(),
        ["thread:t-a", "run:run-a1", "approval:Approved"]
    );
    assert_eq!(run_of(&f4.models, "run-a1"), run_of(&f2.models, "run-a1"));
    assert_eq!(thread_of(&f4.models, "t-a"), thread_of(&f2.models, "t-a"));
    assert_same_but(&f2.models, &f4.models, &[], &[]);

    // F5: exactly the delivered submission is published, without its preview.
    assert_eq!(f5.labels(), ["receipt:prompt-queued"]);
    assert_eq!(
        f5.models.receipts["prompt-queued"].state,
        InputReceiptState::Delivered
    );
    assert!(f5.models.receipts["prompt-queued"].preview.is_none());

    // F6: the second live run and, with it, the active run of its thread and the status.
    assert_eq!(
        f6.labels(),
        [
            "thread:t-live2".to_owned(),
            format!("run:{live2}"),
            "status".to_owned()
        ]
    );
    let t_live2 = thread_of(&f6.models, "t-live2");
    assert_eq!(
        t_live2.active_run.as_ref().map(|r| r.as_str()),
        Some(live2.as_str())
    );
    assert_eq!(t_live2.summary.state, ThreadState::Running);

    // F7: a deleted thread is a removal: the epoch moves and the removal is counted.
    assert!(f7.epoch_changed);
    assert!(!f7.models.threads.contains_key("t-gone"));
    assert!(!f7.models.runs.contains_key("run-g0"));
    assert!(!f7.models.receipts.contains_key("prompt-gone"));
    assert!(!f7.models.questions.contains_key("question-gone-0"));
    assert!(f7.removal.contains("threads_gone: 1"), "{}", f7.removal);
    assert!(f7.removal.contains("runs_gone: 1"), "{}", f7.removal);
    assert!(f7.removal.contains("questions_gone: 1"), "{}", f7.removal);
    assert!(f7.removal.contains("receipts_gone: 1"), "{}", f7.removal);

    // F8: the unreadable rows are left out and reported once, each for its thread.
    assert!(f8.epoch_changed, "a published run is gone");
    assert!(!f8.models.runs.contains_key("run-a0"));
    assert!(!f8.models.questions.contains_key("question-answered-0"));
    assert!(f8.models.threads.contains_key("t-a"));
    let mut told = f8.told.clone();
    told.sort();
    assert_eq!(
        told,
        [skipped("question", "t-a"), skipped("run_context", "t-a")]
    );
    assert!(f8.removal.contains("runs_gone: 1"), "{}", f8.removal);
    assert!(f8.removal.contains("questions_gone: 1"), "{}", f8.removal);

    // F9: the same damage is neither published again nor reported again.
    assert!(f9.events.is_empty(), "{:?}", f9.labels());
    assert!(f9.told.is_empty());
    assert!(!f9.epoch_changed);
    assert_eq!(f9.skips, f8.skips);
    assert_same_but(&f8.models, &f9.models, &[], &[]);
    drop(world);
}

/// Prints the record of the sequence between two marker lines, for comparing two builds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "refresh sequence dump"]
async fn dump_refresh_sequence() {
    let Sequence { world, .. } = sequence().await;
    println!(
        "REFRESH_SEQUENCE_BEGIN\n{}\nREFRESH_SEQUENCE_END",
        world.dump()
    );
}
