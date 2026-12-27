use super::*;
use event_bus::LifecycleEvent;
use std::collections::BTreeMap;

#[derive(Default)]
struct LegacyScanner {
    positions: std::collections::BTreeMap<String, u64>,
    parts: std::collections::BTreeMap<(String, String), PendingParts>,
    initial_receipts: std::collections::BTreeSet<String>,
    first_prompt: std::collections::BTreeMap<String, Vec<([u8; 32], u64)>>,
    last_assistant: std::collections::BTreeMap<String, Vec<([u8; 32], u64)>>,
    starts: std::collections::BTreeMap<(String, String), Option<storage::history::ToolInput>>,
}
impl LegacyScanner {
    fn observe(&mut self, kind: &EventKind, tokenized: bool) -> Option<RawMessage> {
        let mut tool = None;
        let mut presentation = None;
        let (run, role, parts) = if let EventKind::Message(MessageEvent::MessagePart {
            run_id,
            response_id,
            text,
            index,
            total,
        }) = kind
        {
            let key = (run_id.clone(), response_id.clone());
            if *index == 0 {
                self.parts.insert(key.clone(), (0, *total, vec![]));
            }
            let pending = self.parts.get_mut(&key)?;
            if pending.0 != *index || pending.1 != *total || *total == 0 || *total > 4096 {
                self.parts.remove(&key);
                return None;
            }
            pending.0 += 1;
            pending.2.push((text.clone(), tokenized));
            if pending.0 != *total {
                return None;
            }
            let parts = self.parts.remove(&key)?.2;
            (run_id.as_str(), MessageRole::Assistant, parts)
        } else {
            let mut start = None;
            if let Some((run, call, input)) = storage::history::rows::tool_start(kind, tokenized) {
                self.starts.insert((run.to_owned(), call.to_owned()), input);
            } else if let EventKind::Tool(event_bus::ToolEvent::ToolCompleted {
                call_id,
                run_id: Some(run),
                ..
            }) = kind
            {
                start = self
                    .starts
                    .remove(&(run.clone(), call_id.clone()))
                    .flatten();
            }
            let row = committed_row(kind, tokenized, start)?;
            tool = row.tool;
            presentation = row.presentation;
            (row.run, message_role(row.role), row.parts)
        };
        let prompt = matches!(
            kind,
            EventKind::Lifecycle(LifecycleEvent::TaskPromptPublished { .. })
        );
        self.message_with(
            run,
            role,
            parts,
            tool,
            presentation,
            prompt,
            matches!(
                kind,
                EventKind::Message(MessageEvent::FinalResultPublished { .. })
            ),
        )
    }
    fn input(&mut self, input: storage::host_input::DeliveredHostInput) -> Option<RawMessage> {
        if input.first_in_run {
            self.initial_receipts.insert(input.run_id.clone());
        }
        if let Some(value) = input.text {
            let raw = self.message(
                &input.run_id,
                MessageRole::User,
                vec![(value, false)],
                false,
                false,
            );
            return raw.map(|raw| RawMessage {
                submission_id: Some(input.prompt_id),
                ..raw
            });
        }
        let index = self.positions.entry(input.run_id.clone()).or_default();
        let raw = RawMessage {
            run: input.run_id,
            index: *index,
            role: MessageRole::User,
            parts: vec![],
            submission_id: Some(input.prompt_id.clone()),
            input: Some(InputBody {
                id: input.prompt_id,
                bytes: input.text_bytes,
            }),
            tool: None,
            presentation: None,
            context_len: None,
            compaction: None,
            reminder: None,
            discord_report: None,
            agent_input: None,
        };
        *index += 1;
        Some(raw)
    }
    fn message(
        &mut self,
        run: &str,
        role: MessageRole,
        parts: Vec<(String, bool)>,
        prompt: bool,
        finish: bool,
    ) -> Option<RawMessage> {
        self.message_with(run, role, parts, None, None, prompt, finish)
    }
    #[allow(clippy::too_many_arguments)]
    fn message_with(
        &mut self,
        run: &str,
        role: MessageRole,
        parts: Vec<(String, bool)>,
        tool: Option<storage::history::ToolRow>,
        presentation: Option<storage::history::PresentationRow>,
        prompt: bool,
        finish: bool,
    ) -> Option<RawMessage> {
        use sha2::{Digest, Sha256};
        let mut normalized: Vec<(String, bool)> = Vec::new();
        for (part, tokenized) in parts {
            let deferred = tokenized && storage::BodyRef::from_token(&part).is_some();
            if !deferred && let Some((last, false)) = normalized.last_mut() {
                last.push_str(&part);
            } else {
                normalized.push((part, deferred));
            }
        }
        let key: Vec<_> = normalized
            .iter()
            .map(|(part, deferred)| {
                if *deferred {
                    let r = storage::BodyRef::from_token(part).unwrap();
                    (r.hash, r.byte_len)
                } else {
                    (Sha256::digest(part.as_bytes()).into(), part.len() as u64)
                }
            })
            .collect();
        if (matches!(role, MessageRole::Assistant | MessageRole::Reasoning)
            && key.iter().all(|(_, n)| *n == 0))
            || (finish && self.last_assistant.get(run) == Some(&key))
        {
            return None;
        }
        if prompt {
            if self.first_prompt.get(run) == Some(&key) {
                return None;
            }
            if !self.first_prompt.contains_key(run) {
                self.first_prompt.insert(run.to_owned(), key.clone());
                // The first accepted receipt ID of this run, replayed before its
                // first task, establishes identity without comparing bodies.
                // Later changed instructions are not that initial submission.
                if self.initial_receipts.contains(run) {
                    return None;
                }
            }
        }
        if role == MessageRole::Assistant {
            self.last_assistant.insert(run.to_owned(), key);
        }
        let parts = normalized;
        let index = self.positions.entry(run.to_owned()).or_default();
        let raw = RawMessage {
            run: run.to_owned(),
            index: *index,
            role,
            parts,
            input: None,
            submission_id: None,
            tool,
            presentation,
            context_len: None,
            compaction: None,
            reminder: None,
            discord_report: None,
            agent_input: None,
        };
        *index += 1;
        Some(raw)
    }
}

fn legacy_committed_messages(
    db: &storage::Database,
    runs: &[String],
    high_water: i64,
) -> Result<Vec<RawMessage>, storage::StorageError> {
    let mut inputs = Vec::new();
    for run in runs {
        inputs.extend(db.delivered_host_input_history(run)?);
    }
    inputs.sort_by(|a, b| (a.accepted_at_ns, &a.prompt_id).cmp(&(b.accepted_at_ns, &b.prompt_id)));
    let mut inputs = inputs.into_iter().peekable();
    let mut raw = Vec::new();
    let mut scanner = LegacyScanner::default();
    let mut failure = None;
    db.for_each_event_for_runs_deferred(runs, 0, high_water, |row| match row {
        storage::DeferredRow::Failed(_) => {
            failure = Some(storage::StorageError::Io(
                "unreadable committed history".into(),
            ))
        }
        storage::DeferredRow::Event(row) => {
            let at = match row
                .event
                .meta
                .wall_clock
                .duration_since(std::time::UNIX_EPOCH)
            {
                Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
                Err(e) => -i64::try_from(e.duration().as_nanos()).unwrap_or(i64::MAX),
            };
            // Match the GUI's durable replay: accepted user inputs precede the
            // first event at or after their acceptance timestamp (ID breaks ties).
            while inputs.peek().is_some_and(|r| r.accepted_at_ns <= at) {
                if let Some(message) = scanner.input(inputs.next().unwrap()) {
                    raw.push(message);
                }
            }
            if let Some(message) = scanner.observe(
                &row.event.kind,
                row.format == storage::StoredFormat::Tokenized,
            ) {
                raw.push(message);
            }
        }
    })?;
    if let Some(e) = failure {
        return Err(e);
    }
    // A receipt is authoritative even if its notification has not been stored.
    for input in inputs {
        if let Some(message) = scanner.input(input) {
            raw.push(message);
        }
    }
    Ok(raw)
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
}

pub(super) fn append(store: &storage::Storage, clock: i64, kind: impl Into<EventKind>) {
    let mut event = event_bus::Event::new(kind);
    event.meta.wall_clock = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(clock as u64);
    store.handle().append_event(None, &event).unwrap();
}

pub(super) fn receipt(
    store: &storage::Storage,
    run: &str,
    id: &str,
    text: &str,
    at: i64,
    status: storage::HostInputStatus,
) {
    store
        .handle()
        .append_host_input_accepted(
            &[],
            &[],
            None,
            &storage::HostInputReceipt {
                provenance: storage::HostInputProvenance::User,
                prompt_id: id.into(),
                run_id: run.into(),
                root_run_id: run.into(),
                text: text.into(),
                status,
                reason: None,
                accepted_at_ns: at,
                status_at_ns: at,
                evidence_id: None,
            },
        )
        .unwrap();
}

fn per_run(messages: &[RawMessage]) -> BTreeMap<String, Vec<serde_json::Value>> {
    let mut runs = BTreeMap::<_, Vec<_>>::new();
    for message in messages {
        runs.entry(message.run.clone())
            .or_default()
            .push(serde_json::to_value(message).unwrap());
    }
    runs
}

#[test]
fn fixed_digest_matches_vector_oracle_at_parts_boundaries() {
    use sha2::{Digest, Sha256};
    fn token(index: usize, len: u64) -> (String, bool) {
        let hash = Sha256::digest(index.to_be_bytes());
        let text = format!("\u{e000}evorch-body:v1:{hash:x}:{len}");
        assert!(storage::BodyRef::from_token(&text).is_some());
        (text, true)
    }
    for count in [0, 1, 2, 4096] {
        let base: Vec<_> = (0..count).map(|i| token(i, 1)).collect();
        let mut reversed = base.clone();
        reversed.reverse();
        let mut longer = base.clone();
        if let Some(first) = longer.first_mut() {
            *first = token(0, 2);
        }
        let mut extra = base.clone();
        extra.push(token(0, 0));
        let cases = [
            base.clone(),
            reversed,
            longer,
            extra,
            vec![token(0, 0); count],
            vec![("a".into(), false), ("bc".into(), false)],
            vec![("abc".into(), false)],
        ];
        let mut old = LegacyScanner::default();
        let mut new = storage::history::Reducer::default();
        for parts in cases {
            for (role, prompt, finish) in [
                (MessageRole::Assistant, false, false),
                (MessageRole::Assistant, false, true),
                (MessageRole::User, true, false),
                (MessageRole::User, true, false),
            ] {
                let expected = old.message("run", role, parts.clone(), prompt, finish);
                let actual = new
                    .message(storage_role(role), parts.clone(), prompt, finish)
                    .map(|m| RawMessage {
                        run: "run".into(),
                        index: m.index,
                        role,
                        parts: m.parts,
                        input: None,
                        submission_id: None,
                        tool: None,
                        presentation: None,
                        context_len: None,
                        compaction: None,
                        reminder: None,
                        discord_report: None,
                        agent_input: None,
                    });
                assert_eq!(
                    serde_json::to_value(actual).unwrap(),
                    serde_json::to_value(expected).unwrap(),
                    "parts={count}, role={role:?}, finish={finish}"
                );
                assert!(serde_json::to_vec(&new).unwrap().len() < 512);
            }
        }
        new.next = u64::MAX;
        assert!(serde_json::to_vec(&new).unwrap().len() < 512);
    }
}

#[test]
fn initial_input_identity_uses_acceptance_sequence_not_delivery_or_clock_order() {
    use storage::HostInputStatus::*;
    for status in [Accepted, Withdrawn, Unknown, Delivered] {
        for first_at in [9, 10, 11] {
            let dir = tempfile::tempdir().unwrap();
            let config = storage::StorageConfig {
                db_path: dir.path().join("host.db"),
                ..Default::default()
            };
            let store = storage::Storage::open(config.clone()).unwrap();
            receipt(&store, "run", "first", "initial", first_at, status);
            // Earlier clock, but later acceptance sequence: never initial.
            receipt(&store, "run", "followup", "later", 8, Delivered);
            let prompt = || LifecycleEvent::TaskPromptPublished {
                run_id: "run".into(),
                agent_name: "worker".into(),
                role: "worker".into(),
                parent_run_id: None,
                prompt: "task".into(),
                user_text: None,
                skills: vec![],
            };
            append(&store, 10, prompt());
            append(&store, 12, prompt());
            append(
                &store,
                13,
                MessageEvent::MessageCompleted {
                    run_id: "run".into(),
                    text: "answer".into(),
                },
            );
            let db = storage::Database::open(&config).unwrap();
            // H before f: only receipts, even when their clock is in the future.
            let before = committed_messages(&db, &["run".into()], 0).unwrap();
            assert_eq!(before.len(), 1 + usize::from(status == Delivered));
            let raw = committed_messages(&db, &["run".into()], i64::MAX).unwrap();
            let mut expected = vec!["later"];
            if status == Delivered && first_at <= 10 {
                expected.push("initial");
            } else {
                expected.push("task");
                if status == Delivered {
                    expected.push("initial");
                }
            }
            expected.push("answer");
            assert_eq!(
                raw.iter()
                    .map(|m| m.parts[0].0.as_str())
                    .collect::<Vec<_>>(),
                expected,
                "{status:?}, first_at={first_at}"
            );
            assert_eq!(
                raw.iter().map(|m| m.index).collect::<Vec<_>>(),
                (0..expected.len() as u64).collect::<Vec<_>>()
            );
        }
    }
}

fn seed_history(store: &storage::Storage, runs: &[String], rng: &mut Rng) {
    use storage::HostInputStatus::*;
    let large = "q".repeat(20 * 1024);
    let mut late = Vec::new();
    for i in 0..rng.below(9) {
        let run = rng.pick(runs);
        let id = format!("{:03}-{i}", rng.below(1000));
        let text = *rng.pick(&["task", "more", "task", large.as_str()]);
        let at = 990 + rng.below(140) as i64;
        let status = *rng.pick(&[
            Delivered, Delivered, Delivered, Accepted, Unknown, Withdrawn,
        ]);
        if status == Accepted && rng.below(2) == 0 {
            late.push(storage::HostInputTransition {
                prompt_id: id.clone(),
                status: Delivered,
                reason: None,
            });
        }
        receipt(store, run, &id, text, at, status);
    }
    let mut clock = 1_000;
    for n in 0..40 {
        clock += rng.below(4) as i64;
        let run = rng.pick(runs).clone();
        match rng.below(8) {
            0 | 1 => {
                let text = rng.pick(&["x", "y", "", "task"]).to_string();
                append(
                    store,
                    clock,
                    MessageEvent::MessageCompleted { run_id: run, text },
                );
            }
            2 => {
                let text = rng.pick(&["x", "y", ""]).to_string();
                append(
                    store,
                    clock,
                    MessageEvent::FinalResultPublished { run_id: run, text },
                );
            }
            3 => {
                let total = 1 + rng.below(3) as usize;
                let mut index = 0;
                while index < total {
                    append(
                        store,
                        clock,
                        MessageEvent::MessagePart {
                            run_id: run.clone(),
                            response_id: format!("r{n}"),
                            text: rng.pick(&["p", "", "q"]).to_string(),
                            index,
                            total,
                        },
                    );
                    clock += rng.below(2) as i64;
                    index = if rng.below(5) == 0 { 0 } else { index + 1 };
                }
            }
            4 => {
                let prompt = rng.pick(&["task", "other"]).to_string();
                let user_text = (rng.below(2) == 0).then(|| prompt.clone());
                append(
                    store,
                    clock,
                    LifecycleEvent::TaskPromptPublished {
                        run_id: run,
                        agent_name: "Worker".into(),
                        role: "Worker".into(),
                        parent_run_id: None,
                        prompt,
                        user_text,
                        skills: vec![],
                    },
                );
            }
            5 => {
                if rng.below(3) != 0 {
                    append(
                        store,
                        clock,
                        event_bus::ToolEvent::ToolStarted {
                            tool_name: "t".into(),
                            call_id: format!("c{n}"),
                            input: Some(serde_json::json!({"command": format!("run {n}")})),
                            run_id: Some(run.clone()),
                            parent_call_id: None,
                        },
                    );
                }
                append(
                    store,
                    clock,
                    event_bus::ToolEvent::ToolCompleted {
                        tool_name: "t".into(),
                        call_id: format!("c{n}"),
                        is_error: false,
                        output: (rng.below(3) != 0).then(|| "out".into()),
                        detail: None,
                        run_id: Some(run),
                        parent_call_id: None,
                    },
                );
            }
            6 => append(
                store,
                clock,
                MessageEvent::MessageDelta {
                    delta: "d".into(),
                    run_id: Some(run),
                },
            ),
            _ => append(
                store,
                clock,
                MessageEvent::MessageCompleted {
                    run_id: run,
                    text: large.clone(),
                },
            ),
        }
    }
    store.handle().transition_host_inputs(&late).unwrap();
}

#[test]
fn per_run_fold_matches_legacy_global_fold_under_monotonic_clocks() {
    let runs: Vec<String> = ["run-a", "run-b", "run-c"].map(String::from).into();
    let (mut merged, mut deferred_inputs, mut trailing) = (0, 0, 0);
    for seed in 0..48 {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("host.db"),
            ..Default::default()
        };
        let store = storage::Storage::open(config.clone()).unwrap();
        seed_history(&store, &runs, &mut Rng(seed));
        let db = storage::Database::open(&config).unwrap();
        let through = db.last_event_id().unwrap();
        let legacy = legacy_committed_messages(&db, &runs, through).unwrap();
        let mut history = committed_messages(&db, &runs, through).unwrap();
        let scanner = CommitScanner {
            cut: Some(0),
            ..Default::default()
        };
        let step = scanner.advance(&db, &runs).unwrap();
        assert!(!step.rewritten, "seed {seed}");
        let mut window = Vec::new();
        for (order, message) in step.fresh {
            trailing += usize::from(order.0 == i64::MAX);
            merged += usize::from(order.0 != i64::MAX && !order.1);
            window.push(message);
        }
        // This differential test protects the pre-duration ordering / folding contract.
        // Deterministic clock tests independently cover E3 timing in all three routes.
        for row in history.iter_mut().chain(window.iter_mut()) {
            if let Some(tool) = row.tool.as_mut() {
                tool.duration_ms = None;
            }
        }
        deferred_inputs += legacy.iter().filter(|m| m.input.is_some()).count();
        assert_eq!(per_run(&history), per_run(&legacy), "seed {seed}");
        assert_eq!(per_run(&window), per_run(&legacy), "seed {seed}");
    }
    assert!(merged > 0 && deferred_inputs > 0 && trailing > 0);
}

// Display order around running tool calls (#2089). Every clock is explicit: each step of a
// script is ten nanoseconds after the one before.
#[derive(Clone, Copy)]
enum Op {
    Start(&'static str),
    Done(&'static str),
    /// Accepted between the rows around it, already delivered.
    Input(&'static str),
    /// Accepted at the clock of the next row.
    InputAtNext(&'static str),
    Reminder(&'static str),
    /// The display copy of an input the runtime added to the run's context.
    Presented(&'static str),
    Say(&'static str),
    Reason(&'static str),
    Compacted,
    /// A request failure and a change to a phase that is not terminal.
    Interruption,
}

struct Transcript {
    dir: tempfile::TempDir,
    store: storage::Storage,
    db: storage::Database,
}

impl Transcript {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("host.db"),
            ..Default::default()
        };
        let store = storage::Storage::open(config.clone()).unwrap();
        let db = storage::Database::open(&config).unwrap();
        Self { dir, store, db }
    }
    fn play(&self, run: &str, at: i64, op: Op) {
        use event_bus::{AgentRunPhase, CompactionEvent, ProviderEvent, ToolEvent};
        let input = |id: &str, at| {
            let prompt = format!("{run}-{id}");
            let status = storage::HostInputStatus::Delivered;
            receipt(&self.store, run, &prompt, id, at, status);
        };
        match op {
            Op::Start(call) => append(
                &self.store,
                at,
                ToolEvent::ToolStarted {
                    tool_name: "shell".into(),
                    call_id: call.into(),
                    input: None,
                    run_id: Some(run.into()),
                    parent_call_id: None,
                },
            ),
            Op::Done(call) => append(
                &self.store,
                at,
                ToolEvent::ToolCompleted {
                    tool_name: "shell".into(),
                    call_id: call.into(),
                    is_error: false,
                    output: Some("out".into()),
                    detail: None,
                    run_id: Some(run.into()),
                    parent_call_id: None,
                },
            ),
            Op::Input(id) => input(id, at),
            Op::InputAtNext(id) => input(id, at + 10),
            Op::Reminder(id) => self.remind(run, id, at),
            Op::Presented(text) => append(
                &self.store,
                at,
                MessageEvent::InputPresented {
                    run_id: run.into(),
                    source: event_bus::PresentedInput {
                        kind: event_bus::PresentedInputKind::Send,
                        topic: None,
                        summary: None,
                        sender_run_id: None,
                        sender_thread_id: None,
                        lane_id: None,
                        item_id: None,
                        truncated_from_bytes: None,
                    },
                    text: text.into(),
                },
            ),
            Op::Say(text) => append(
                &self.store,
                at,
                MessageEvent::MessageCompleted {
                    run_id: run.into(),
                    text: text.into(),
                },
            ),
            Op::Reason(text) => append(
                &self.store,
                at,
                MessageEvent::ReasoningCompleted {
                    run_id: run.into(),
                    text: text.into(),
                },
            ),
            Op::Compacted => append(
                &self.store,
                at,
                CompactionEvent::Compacted {
                    operation_id: "operation".into(),
                    run_id: run.into(),
                    reason: event_bus::CompactionReason::Agent,
                    threshold: 0.4,
                    context_window_tokens: 200_000,
                    window_source: Default::default(),
                    estimated_tokens_before: 100,
                    estimated_tokens_after: 10,
                    compacted_range_start: 1,
                    compacted_range_end: 4,
                    checkpoint_id: "checkpoint".into(),
                    summary: "summary".into(),
                },
            ),
            Op::Interruption => {
                append(
                    &self.store,
                    at,
                    ProviderEvent::RequestFailed {
                        cursor_transport: None,
                        request_id: "request".into(),
                        provider: "anthropic".into(),
                        profile: None,
                        protocol: "p".into(),
                        model: "m".into(),
                        streaming: true,
                        duration_ms: 1,
                        failure: event_bus::ProviderFailureKind::Timeout,
                        run_id: Some(run.into()),
                        purpose: None,
                        detail: None,
                    },
                );
                append(
                    &self.store,
                    at,
                    LifecycleEvent::AgentRunStateChanged {
                        run_id: run.into(),
                        from: AgentRunPhase::Running,
                        to: AgentRunPhase::Waiting,
                        reason: None,
                        waiting: None,
                    },
                );
            }
        }
    }
    fn remind(&self, run: &str, id: &str, at: i64) {
        let sql = rusqlite::Connection::open(self.dir.path().join("host.db")).unwrap();
        let id = format!("{run}-{id}");
        sql.execute(
            "INSERT INTO reminders (id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creation_key,time_spec,state,delivered_at_ns,receiver_run_id,wake_kind)
             VALUES (?1,'project','thread',0,0,'reminder','human',?1,'test','delivered',?2,?3,'running')",
            rusqlite::params![id, at, run],
        )
        .unwrap();
        let provenance = serde_json::json!({"kind":"reminder",
            "notification_id":format!("reminder:{id}"),"destination_thread_id":"thread"});
        sql.execute(
            "INSERT INTO host_input_receipts (prompt_id,run_id,root_run_id,text,status,accepted_at_ns,status_at_ns,provenance_json)
             VALUES (?1,?2,?2,'','delivered',?3,?3,?4)",
            rusqlite::params![
                format!("harness-notice:reminder:{id}"),
                run,
                at,
                provenance.to_string()
            ],
        )
        .unwrap();
    }
    fn script(&self, run: &str, ops: &[Op]) {
        for (at, op) in (10..).step_by(10).zip(ops) {
            self.play(run, at, *op);
        }
    }
    fn committed(&self, run: &str, through: i64) -> Vec<RawMessage> {
        committed_messages(&self.db, &[run.to_owned()], through).unwrap()
    }
}

/// Rows by what they are, after checking that they are numbered in order.
fn shown(rows: &[RawMessage]) -> Vec<String> {
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            assert_eq!(row.index, index as u64);
            match row.role {
                MessageRole::Tool => row.tool.as_ref().unwrap().call_id.clone(),
                MessageRole::Compaction => "compacted".into(),
                MessageRole::Error => "error".into(),
                MessageRole::Reminder => "reminder".into(),
                _ => row.parts[0].0.clone(),
            }
        })
        .collect()
}

// T1 to T5, the final order of T6 and T7, and P1-unit: what a scanner publishes is what
// a read of the same rows folds.
#[test]
fn inputs_follow_the_calls_running_when_they_were_accepted() {
    use Op::*;
    let cases: &[(&str, &[Op], &[&str])] = &[
        (
            "single",
            &[Start("A"), Input("in"), Done("A")],
            &["A", "in"],
        ),
        (
            "successive",
            &[
                Start("A"),
                Input("one"),
                Done("A"),
                Input("two"),
                Say("answer"),
                Start("B"),
                Done("B"),
            ],
            &["A", "one", "two", "answer", "B"],
        ),
        (
            "parallel",
            &[Start("A"), Start("C"), Input("in"), Done("A"), Done("C")],
            &["A", "C", "in"],
        ),
        (
            "later-sibling",
            &[Start("A"), Input("in"), Start("C"), Done("A"), Done("C")],
            &["A", "in", "C"],
        ),
        (
            "later-unfinished",
            &[Start("A"), Input("in"), Start("B"), Done("A")],
            &["A", "in"],
        ),
        (
            "later-finished",
            &[Start("A"), Input("in"), Start("B"), Done("A"), Done("B")],
            &["A", "in", "B"],
        ),
        (
            "waiting-behind",
            &[
                Start("A"),
                Input("one"),
                Start("B"),
                Input("two"),
                Done("A"),
            ],
            &["A", "one", "two"],
        ),
        (
            "waiting-behind-finished",
            &[
                Start("A"),
                Input("one"),
                Start("B"),
                Input("two"),
                Done("A"),
                Done("B"),
            ],
            &["A", "one", "B", "two"],
        ),
        (
            "between",
            &[Start("A"), Done("A"), Input("in"), Start("B"), Done("B")],
            &["A", "in", "B"],
        ),
        (
            "compact",
            &[Start("compact"), Input("in"), Compacted, Done("compact")],
            &["compacted", "compact", "in"],
        ),
        ("missing-start", &[Input("in"), Done("A")], &["in", "A"]),
        (
            "same-clock",
            &[Start("A"), InputAtNext("in"), Done("A")],
            &["A", "in"],
        ),
        (
            "compact-interrupted",
            &[
                Start("compact"),
                Input("in"),
                Interruption,
                Compacted,
                Done("compact"),
            ],
            &["error", "compacted", "compact", "in"],
        ),
        // The response ends the call that never completed; `B` still holds the input.
        (
            "orphan-then-call",
            &[
                Start("orphan"),
                Say("tools"),
                Start("orphan-again"),
                Start("B"),
                Input("in"),
                Done("B"),
                Reason("thought"),
            ],
            &["tools", "B", "in", "thought"],
        ),
        (
            "orphan-same-response",
            &[
                Start("orphan"),
                Start("B"),
                Input("in"),
                Done("B"),
                Reason("thought"),
            ],
            &["B", "in", "thought"],
        ),
        (
            "orphan-only",
            &[Say("a"), Start("X"), Input("in")],
            &["a", "in"],
        ),
        (
            "reminder",
            &[
                Start("A"),
                Reminder("due"),
                Input("in"),
                Done("A"),
                Say("x"),
            ],
            &["A", "reminder", "in", "x"],
        ),
        // A shown input is not the model's output: the accepted input still waits for `A`.
        (
            "presented-while-running",
            &[Start("A"), Input("in"), Presented("shown"), Done("A")],
            &["shown", "A", "in"],
        ),
    ];
    let t = Transcript::new();
    for (run, ops, _) in cases {
        t.script(run, ops);
    }
    let through = t.db.last_event_id().unwrap();
    let runs: Vec<String> = cases.iter().map(|(run, ..)| (*run).to_owned()).collect();
    for (run, _, expected) in cases {
        assert_eq!(shown(&t.committed(run, through)), *expected, "{run}");
    }
    let mut scanner = CommitScanner {
        cut: Some(0),
        ..Default::default()
    };
    let step = scanner.advance(&t.db, &runs).unwrap();
    assert!(!step.rewritten && step.invalidated.is_empty());
    let published: Vec<_> = step.fresh.iter().map(|(_, m)| m.clone()).collect();
    scanner.commit(step);
    let committed = committed_messages(&t.db, &runs, through).unwrap();
    assert_eq!(per_run(&published), per_run(&committed));
    // The index places the shown input and the accepted one as the folds above do.
    t.store
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "presented".into(),
            root_run_id: Some("presented-while-running".into()),
            ..Default::default()
        }])
        .unwrap();
    let HistoryRead::Indexed { page, .. } = read_history(
        &t.db,
        &Pager::default(),
        &ReadCommittedHistory {
            direction: Default::default(),
            thread: ThreadId::new("presented").unwrap(),
            run: None,
            page: Default::default(),
        },
        "scope",
    )
    .unwrap() else {
        panic!("the appended rows are indexed");
    };
    let indexed: Vec<RawMessage> = page.items.into_iter().map(RawMessage::from).collect();
    assert_eq!(shown(&indexed), ["shown", "A", "in"]);
}

/// What a client of one run's scanner shows.
struct Client {
    scanner: CommitScanner,
    rows: Vec<String>,
}

/// What a pass told the client.
#[derive(Debug, PartialEq)]
struct Pass {
    fresh: Vec<String>,
    invalidated: usize,
    rewritten: bool,
}

fn quiet_pass(fresh: &[&str]) -> Pass {
    Pass {
        fresh: fresh.iter().map(|s| (*s).to_owned()).collect(),
        invalidated: 0,
        rewritten: false,
    }
}

impl Client {
    fn new() -> Self {
        Self {
            scanner: CommitScanner {
                cut: Some(0),
                ..Default::default()
            },
            rows: Vec::new(),
        }
    }
    /// One committed pass through `through`. After it the client shows what a read of
    /// those rows returns, having read again if it was told to.
    fn pass_through(&mut self, t: &Transcript, through: i64) -> Pass {
        let runs = ["run".to_owned()];
        let step = self.scanner.advance_through(&t.db, &runs, through).unwrap();
        let pass = Pass {
            fresh: step
                .fresh
                .iter()
                .map(|(_, m)| match &m.tool {
                    Some(tool) => tool.call_id.clone(),
                    None => m.parts[0].0.clone(),
                })
                .collect(),
            invalidated: step.invalidated.len(),
            rewritten: step.rewritten,
        };
        self.scanner.commit(step);
        let committed = shown(&t.committed("run", through));
        if pass.invalidated > 0 || pass.rewritten {
            self.rows = committed.clone();
        } else {
            self.rows.extend(pass.fresh.iter().cloned());
        }
        assert_eq!(self.rows, committed);
        let Slot::Hot { published, .. } = &self.scanner.slots["run"] else {
            panic!("a folded run is hot")
        };
        assert_eq!(published.0, self.rows.len() as u64);
        pass
    }
    fn pass(&mut self, t: &Transcript) -> Pass {
        self.pass_through(t, t.db.last_event_id().unwrap())
    }
    fn provisional(&self) -> bool {
        matches!(&self.scanner.slots["run"], Slot::Hot { fold, .. } if fold.provisional)
    }
}

// T6
#[test]
fn a_call_started_after_the_input_does_not_hold_it() {
    use Op::*;
    let t = Transcript::new();
    let mut client = Client::new();
    for (at, op) in [(10, Start("A")), (15, Input("in")), (16, Start("B"))] {
        t.play("run", at, op);
    }
    assert_eq!(client.pass(&t), quiet_pass(&["in"]));
    assert!(client.provisional());
    t.play("run", 20, Done("A"));
    let moved = client.pass(&t);
    assert_eq!((moved.invalidated, moved.rewritten), (1, false));
    assert_eq!(client.rows, ["A", "in"]);
    assert_eq!(client.pass(&t), quiet_pass(&[]));
    t.play("run", 25, Done("B"));
    assert_eq!(client.pass(&t), quiet_pass(&["B"]));
    assert_eq!(client.rows, ["A", "in", "B"]);
    // All the rows at once give the same order.
    let mut late = Client::new();
    assert_eq!(late.pass(&t), quiet_pass(&["A", "in", "B"]));
}

// T7
#[test]
fn a_waiting_input_stays_behind_the_one_before_it() {
    use Op::*;
    let t = Transcript::new();
    let mut client = Client::new();
    for (at, op) in [
        (10, Start("A")),
        (15, Input("one")),
        (16, Start("B")),
        (17, Input("two")),
        (20, Done("A")),
    ] {
        t.play("run", at, op);
    }
    assert_eq!(client.pass(&t), quiet_pass(&["A", "one", "two"]));
    assert!(client.provisional());
    t.play("run", 25, Done("B"));
    let moved = client.pass(&t);
    assert_eq!((moved.invalidated, moved.rewritten), (1, false));
    assert_eq!(client.rows, ["A", "one", "B", "two"]);
    assert_eq!(client.pass(&t), quiet_pass(&[]));
}

// R1: rows saved between the high water of a pass and its read of the receipts.
#[test]
fn rows_missed_by_a_pass_that_saw_their_delivery_resync_once() {
    use Op::*;
    let t = Transcript::new();
    let mut client = Client::new();
    t.play("run", 5, Say("answer"));
    assert_eq!(client.pass(&t), quiet_pass(&["answer"]));
    let through = t.db.last_event_id().unwrap();
    t.play("run", 10, Start("A"));
    t.play("run", 20, Done("A"));
    t.play("run", 15, Input("in"));
    assert_eq!(client.pass_through(&t, through), quiet_pass(&["in"]));
    assert_eq!(client.rows, ["answer", "in"]);
    let pass = client.pass(&t);
    assert!(pass.rewritten);
    assert_eq!(client.rows, ["answer", "A", "in"]);
    assert_eq!(client.pass(&t), quiet_pass(&[]));
}

// H1: the spans of waiting inputs are built from the log once, however many wait.
#[test]
fn placing_waiting_inputs_at_a_response_reads_the_log_once() {
    for inputs in [1_usize, 20] {
        let t = Transcript::new();
        let calls: Vec<String> = (0..20).map(|i| format!("call-{i}")).collect();
        let mut at = 10;
        let mut step = |op| {
            t.play("run", at, op);
            at += 10;
        };
        let leak = |s: &str| -> &'static str { s.to_owned().leak() };
        step(Op::Start("orphan"));
        for (i, call) in calls.iter().enumerate() {
            step(Op::Start(leak(call)));
            if i < inputs {
                step(Op::Input(leak(call)));
            }
            step(Op::Done(leak(call)));
        }
        step(Op::Say("answer"));
        let delivered = t.db.delivered_host_input_history("run").unwrap();
        assert_eq!(delivered.len(), inputs);
        let through = t.db.last_event_id().unwrap();
        let (fold, rest) = fold_run(&t.db, "run", through, delivered, |_, _, _| {})
            .unwrap()
            .unwrap();
        assert!(rest.is_empty() && !fold.provisional);
        assert_eq!(fold.span_steps, 1 + 2 * calls.len() as u64);
    }
}
