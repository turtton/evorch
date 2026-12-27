use super::{Pager, error, protected_text, storage_error, text};
use event_bus::{EventKind, MessageEvent};
use presentation::Resolve;
use runtime::AgentRuntime;
use std::{collections::VecDeque, sync::Mutex};
use workbench_protocol::{
    errors::{ErrorCode, WorkbenchError},
    ids::*,
    lane_attention::LaneId,
    limits::{MAX_NAME_BYTES, MAX_TITLE_BYTES},
    queries::{ReadBody, ReadCommittedHistory},
    views::*,
    wire::*,
};

#[derive(Clone)]
enum Source {
    Stored(storage::BodyRef),
    HostInput {
        id: String,
        run: String,
        bytes: u64,
    },
    Inline(String),
    /// The parts, and whether the joined body is masked (history) or shown as the
    /// agent wrote it (live tool activity).
    Parts(Vec<Source>, bool),
}
#[derive(Clone)]
struct Entry {
    id: BodyId,
    thread: ThreadId,
    run: RunId,
    source: Source,
}
#[derive(Default)]
struct Retained {
    entries: VecDeque<Entry>,
    bytes: usize,
    #[cfg(any(test, feature = "test-support"))]
    history_route: Option<super::HistoryRoute>,
}
#[derive(Default)]
pub(crate) struct Bodies(Mutex<Retained>);
impl Bodies {
    #[cfg(any(test, feature = "test-support"))]
    pub fn retained(&self) -> usize {
        self.0.lock().unwrap().entries.len()
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn history_route(&self) -> Option<super::HistoryRoute> {
        self.0.lock().unwrap().history_route.clone()
    }
    fn register(
        &self,
        thread: &ThreadId,
        run: &RunId,
        source: Source,
        bytes: u64,
    ) -> MessageContent {
        let id = BodyId::new(uuid::Uuid::new_v4().to_string()).unwrap();
        let mut retained = self.0.lock().unwrap();
        retained.bytes += source.retained_bytes();
        retained.entries.push_back(Entry {
            id: id.clone(),
            thread: thread.clone(),
            run: run.clone(),
            source,
        });
        // Inline bodies retained for live events are bounded independently of blobs.
        while retained.entries.len() > 4096 || retained.bytes > 8 * 1024 * 1024 {
            let Some(evicted) = retained.entries.pop_front() else {
                break;
            };
            retained.bytes -= evicted.source.retained_bytes();
        }
        MessageContent::Body(BodyRef {
            body_id: id,
            total_bytes: ByteOffset(bytes),
        })
    }
    /// `value` cut for a view. Committed history is masked: its text is rendered as
    /// Markdown whose link targets leave the display, and is read back after a
    /// credential became known. Live tool activity (`protect` false) is shown as
    /// the agent wrote it (ADR 0045 §5).
    fn shown(value: &str, max: usize, protect: bool) -> String {
        if protect {
            protected_text(value, max)
        } else {
            text(value, max)
        }
    }
    pub fn content(
        &self,
        thread: &ThreadId,
        run: &RunId,
        value: &str,
        tokenized: bool,
        protect: bool,
    ) -> MessageContent {
        if tokenized && let Some(reference) = storage::BodyRef::from_token(value) {
            return self.register(thread, run, Source::Stored(reference), reference.byte_len);
        }
        let value = Self::shown(value, usize::MAX, protect);
        if value.len() <= 16 * 1024 {
            MessageContent::Inline { text: value }
        } else {
            let bytes = value.len() as u64;
            self.register(thread, run, Source::Inline(value), bytes)
        }
    }
    fn parts_content(
        &self,
        thread: &ThreadId,
        run: &RunId,
        parts: &[(String, bool)],
        protect: bool,
    ) -> MessageContent {
        match parts {
            [] => MessageContent::Inline {
                text: String::new(),
            },
            [(value, tokenized)] => self.content(thread, run, value, *tokenized, protect),
            _ => {
                let parts: Vec<_> = parts
                    .iter()
                    .map(|(value, tokenized)| {
                        if *tokenized && let Some(reference) = storage::BodyRef::from_token(value) {
                            return Source::Stored(reference);
                        }
                        Source::Inline(Self::shown(value, usize::MAX, protect))
                    })
                    .collect();
                let bytes = parts.iter().map(Source::body_bytes).sum();
                self.register(thread, run, Source::Parts(parts, protect), bytes)
            }
        }
    }
    pub(crate) fn tool(
        &self,
        thread: &ThreadId,
        run: &RunId,
        tool: storage::history::ToolRow,
        protect: bool,
    ) -> Result<ToolCallView, WorkbenchError> {
        // An id joins a call to its parent and to other records, so it is never shortened.
        let id = |value: &str| {
            if value.is_empty() || value.len() > MAX_NAME_BYTES {
                return Err(error(
                    ErrorCode::LimitExceeded,
                    "a tool call id is empty or longer than the protocol allows",
                ));
            }
            Ok(value.to_owned())
        };
        let name = |value: &str| Self::shown(value, MAX_NAME_BYTES, protect);
        Ok(ToolCallView {
            tool_name: Some(name(&tool.tool_name))
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "unknown".to_owned()),
            call_id: id(&tool.call_id)?,
            parent_call_id: tool.parent_call_id.as_deref().map(id).transpose()?,
            input_summary: tool
                .input
                .as_ref()
                .and_then(|input| input.summary.as_deref())
                .map(|summary| Self::shown(summary, MAX_TITLE_BYTES, protect))
                .filter(|summary| !summary.is_empty()),
            input: tool
                .input
                .as_ref()
                .map(|input| self.parts_content(thread, run, &input.parts, protect)),
            duration_ms: tool.duration_ms,
            status: if tool.is_error {
                ToolCallStatus::Failed
            } else {
                ToolCallStatus::Succeeded
            },
            detail: tool
                .detail
                .as_ref()
                .map(|detail| self.parts_content(thread, run, detail, protect)),
        })
    }
    /// `None` for a message of a run the protocol cannot name; an error for a tool call
    /// whose ids it cannot carry.
    fn message(
        &self,
        thread: &ThreadId,
        raw: RawMessage,
        resolve: &mut Resolve<'_>,
    ) -> Result<Option<CommittedMessage>, WorkbenchError> {
        let Ok(run) = RunId::new(raw.run) else {
            return Ok(None);
        };
        let presentation = match (raw.role, &raw.presentation) {
            (MessageRole::Artifacts, Some(row)) => {
                Some(Box::new(presentation::view(row, resolve)?))
            }
            (MessageRole::Artifacts, None) => {
                return Err(error(
                    ErrorCode::StorageUnavailable,
                    "an artifacts row has no presentation",
                ));
            }
            _ => None,
        };
        let reminder = raw
            .reminder
            .as_ref()
            .map(super::reminders::delivery)
            .transpose()?
            .map(Box::new);
        let content = if let Some(received) = raw.reminder {
            if received.thread_id != thread.as_str() {
                return Ok(None);
            }
            MessageContent::Inline {
                text: super::reminders::body(&received.body),
            }
        } else if let Some(report) = &raw.discord_report {
            let Some(text) = discord_report_text(thread, report) else {
                return Ok(None);
            };
            MessageContent::Inline { text }
        } else if let Some(input) = raw.input {
            self.register(
                thread,
                &run,
                Source::HostInput {
                    id: input.id,
                    run: run.as_str().to_owned(),
                    bytes: input.bytes,
                },
                input.bytes,
            )
        } else {
            self.parts_content(thread, &run, &raw.parts, true)
        };
        let tool = raw
            .tool
            .map(|tool| self.tool(thread, &run, tool, true))
            .transpose()?;
        Ok(Some(CommittedMessage {
            thread: thread.clone(),
            run,
            index: Sequence(raw.index),
            role: raw.role,
            content,
            // A stored id the protocol cannot name leaves the row shown without one.
            submission_id: raw.submission_id.and_then(|id| SubmissionId::new(id).ok()),
            context_len: raw.context_len.map(MessageCount),
            compaction: raw.compaction.map(compaction_view),
            reminder,
            tool,
            presentation,
            agent_input: raw
                .agent_input
                .map(|input| Box::new(agent_input_view(input))),
        }))
    }
    pub fn changes(
        &self,
        db: &storage::Database,
        scanner: &mut CommitScanner,
        runs: &[String],
        mut visit: impl FnMut(CommittedMessage),
    ) -> Result<Changes, storage::StorageError> {
        let mut step = scanner.advance(db, runs)?;
        let mut unrepresentable = false;
        let mut invalidated = Vec::<ThreadId>::new();
        for run in std::mem::take(&mut step.invalidated) {
            let thread = match db.thread_of_run(&run)? {
                Some(thread) if db.thread(&thread.thread_id)?.is_some() => {
                    ThreadId::new(thread.thread_id).ok()
                }
                _ => None,
            };
            match thread {
                Some(thread) if invalidated.contains(&thread) => {}
                Some(thread) => invalidated.push(thread),
                // Without its thread the change cannot be addressed: everyone resynchronizes.
                None => unrepresentable = true,
            }
        }
        if !step.rewritten {
            for (_, message) in std::mem::take(&mut step.fresh) {
                if let Some(thread) = db.thread_of_run(&message.run)?
                    && db.thread(&thread.thread_id)?.is_some()
                    && let Ok(thread) = ThreadId::new(thread.thread_id)
                {
                    match self.message(&thread, message, &mut |refs| db.resolve_bodies(refs)) {
                        Ok(Some(message)) => visit(message),
                        Ok(None) => {}
                        // The stream cannot carry the row, so clients read the history again
                        // and get the error there instead of a silent gap.
                        Err(_) => unrepresentable = true,
                    }
                }
            }
        }
        Ok(Changes {
            resync: scanner.commit(step) || unrepresentable,
            invalidated,
        })
    }
    pub fn read(&self, runtime: &AgentRuntime, q: &ReadBody) -> Result<BodyChunk, WorkbenchError> {
        if !(4..=64 * 1024).contains(&q.max_bytes) {
            return Err(error(
                ErrorCode::InvalidRequest,
                "body chunk must be 4..=65536 bytes",
            ));
        }
        let entry = self
            .0
            .lock()
            .unwrap()
            .entries
            .iter()
            .find(|e| e.id == q.body_id)
            .cloned()
            .ok_or_else(|| error(ErrorCode::NotFound, "unknown or expired body"))?;
        let body = runtime
            .with_storage_reader(|db| {
                if db.thread(entry.thread.as_str())?.is_none()
                    || !db
                        .tombstoned_runs(&[entry.run.as_str().to_owned()])?
                        .is_empty()
                {
                    return Ok(None);
                }
                entry.source.resolve(db)
            })
            .map_err(storage_error)?
            .flatten()
            .ok_or_else(|| error(ErrorCode::NotFound, "body is no longer available"))?;
        Ok(BodyChunk::slice(
            q.body_id.clone(),
            &body,
            q.offset,
            q.max_bytes,
        )?)
    }
    pub fn history(
        &self,
        runtime: &AgentRuntime,
        pager: &Pager,
        q: &ReadCommittedHistory,
    ) -> Result<Page<CommittedMessage>, WorkbenchError> {
        let key = format!(
            "history:{:?}:{}:{:?}",
            q.direction,
            q.thread.as_str(),
            q.run
        );
        let read = runtime
            .with_storage_reader(|db| Ok(read_history(db, pager, q, &key)))
            .map_err(storage_error)?
            .ok_or_else(|| error(ErrorCode::NotFound, "history is unavailable"))??;
        let (page, reason) = match read {
            HistoryRead::Indexed {
                page,
                high_water,
                freeze,
            } => {
                let next_cursor = page
                    .next
                    .map(|boundary| pager.history_next(&key, high_water, boundary, freeze));
                (
                    Page {
                        items: page.items.into_iter().map(RawMessage::from).collect(),
                        next_cursor,
                        snapshot_revision: Revision(high_water as u64),
                    },
                    None,
                )
            }
            HistoryRead::Legacy {
                runs,
                high_water,
                key,
                reason,
            } => {
                let raw = runtime
                    .with_storage_reader(|db| committed_messages(db, &runs, high_water))
                    .map_err(storage_error)?
                    .ok_or_else(|| error(ErrorCode::NotFound, "history is unavailable"))?;
                let key = format!("{key}#{}", super::revision(&raw).get());
                let page = match q.direction {
                    workbench_protocol::queries::HistoryDirection::Forward => pager.page_sized(
                        &key,
                        &raw,
                        &q.page,
                        Revision(high_water as u64),
                        RawMessage::budget_len,
                    )?,
                    workbench_protocol::queries::HistoryDirection::Backward => pager
                        .page_backward_sized(
                            &key,
                            &raw,
                            &q.page,
                            Revision(high_water as u64),
                            RawMessage::budget_len,
                        )?,
                };
                (page, Some(reason))
            }
        };
        // The read snapshot is closed before selected bodies enter the capability cache and
        // before an artifacts row reads its own few bodies.
        let mut resolve = |refs: &[storage::BodyRef]| {
            runtime
                .with_storage_reader(|db| db.resolve_bodies(refs))?
                .ok_or_else(|| storage::StorageError::Io("history is unavailable".into()))
        };
        let result = Page {
            items: page
                .items
                .into_iter()
                .filter_map(|raw| self.message(&q.thread, raw, &mut resolve).transpose())
                .collect::<Result<_, _>>()?,
            next_cursor: page.next_cursor,
            snapshot_revision: page.snapshot_revision,
        };
        #[cfg(any(test, feature = "test-support"))]
        {
            self.0.lock().unwrap().history_route = Some(match reason {
                None => super::HistoryRoute::Indexed,
                Some(reason) => super::HistoryRoute::Legacy(reason),
            });
        }
        #[cfg(not(any(test, feature = "test-support")))]
        let _ = reason;
        Ok(result)
    }
}
enum HistoryRead {
    Indexed {
        page: storage::history::read::HistoryPage,
        high_water: i64,
        freeze: [u8; 32],
    },
    Legacy {
        runs: Vec<String>,
        high_water: i64,
        key: String,
        reason: &'static str,
    },
}

fn read_history(
    db: &storage::Database,
    pager: &Pager,
    q: &ReadCommittedHistory,
    key: &str,
) -> Result<HistoryRead, WorkbenchError> {
    use super::HistoryCursor;
    use storage::history::read::{Availability, Direction};
    let snapshot = db
        .history_snapshot(q.thread.as_str(), q.run.as_ref().map(|r| r.as_str()))
        .map_err(storage_error)?
        .ok_or_else(|| error(ErrorCode::NotFound, "unknown thread or run"))?;
    let cursor = pager.history_cursor(key, &q.page)?;
    let legacy_key = format!("{key}:{}", super::revision(&snapshot.runs).get());
    let high_water = match &cursor {
        Some(HistoryCursor::Legacy(revision)) => {
            pager.cursor_revision(&legacy_key, &q.page)?;
            revision.get() as i64
        }
        Some(HistoryCursor::Indexed { high_water, .. }) => *high_water,
        None => snapshot.latest,
    };
    q.page.validate()?;
    if matches!(cursor, Some(HistoryCursor::Legacy(_))) {
        return Ok(HistoryRead::Legacy {
            runs: snapshot.runs.clone(),
            high_water,
            key: legacy_key,
            reason: "legacy_cursor",
        });
    }
    let direction = match q.direction {
        workbench_protocol::queries::HistoryDirection::Forward => Direction::Forward,
        workbench_protocol::queries::HistoryDirection::Backward => Direction::Backward,
    };
    let prepared = snapshot
        .prepare(high_water, direction)
        .map_err(storage_error)?;
    let prepared = match prepared {
        Availability::Indexed(prepared) => prepared,
        Availability::Legacy(reason) => {
            if cursor.is_some() {
                return Err(error(
                    ErrorCode::Conflict,
                    "history index is no longer available",
                ));
            }
            return Ok(HistoryRead::Legacy {
                runs: snapshot.runs.clone(),
                high_water,
                key: legacy_key,
                reason,
            });
        }
    };
    let boundary = match &cursor {
        Some(HistoryCursor::Indexed {
            boundary, freeze, ..
        }) => {
            if *freeze != prepared.freeze {
                return Err(error(ErrorCode::Conflict, "history snapshot changed"));
            }
            Some(boundary)
        }
        _ => None,
    };
    let page = prepared
        .page(
            direction,
            boundary,
            q.page.limit as usize,
            super::PAGE_BYTES,
        )
        .map_err(storage_error)?;
    if page.oversized {
        return Err(error(
            ErrorCode::InvalidRequest,
            "one view exceeds page byte limit",
        ));
    }
    Ok(HistoryRead::Indexed {
        page,
        high_water,
        freeze: prepared.freeze,
    })
}

#[cfg(test)]
fn committed_row(
    kind: &EventKind,
    tokenized: bool,
    start: Option<storage::history::ToolInput>,
) -> Option<storage::history::Committed<'_>> {
    storage::history::rows::committed(kind, tokenized, start)
}

fn message_role(role: storage::history::Role) -> MessageRole {
    use storage::history::Role;
    match role {
        Role::User => MessageRole::User,
        Role::Assistant => MessageRole::Assistant,
        Role::Tool => MessageRole::Tool,
        Role::Reasoning => MessageRole::Reasoning,
        Role::Notice => MessageRole::Notice,
        Role::Error => MessageRole::Error,
        Role::Artifacts => MessageRole::Artifacts,
        Role::TurnBoundary => MessageRole::TurnBoundary,
        Role::Compaction => MessageRole::Compaction,
        Role::Reminder => MessageRole::Reminder,
        Role::AgentInput => MessageRole::AgentInput,
    }
}

fn storage_role(role: MessageRole) -> storage::history::Role {
    use storage::history::Role;
    match role {
        MessageRole::User => Role::User,
        MessageRole::Assistant => Role::Assistant,
        MessageRole::Tool => Role::Tool,
        MessageRole::Reasoning => Role::Reasoning,
        MessageRole::Notice => Role::Notice,
        MessageRole::Error => Role::Error,
        MessageRole::Artifacts => Role::Artifacts,
        MessageRole::TurnBoundary => Role::TurnBoundary,
        MessageRole::Compaction => Role::Compaction,
        MessageRole::Reminder => Role::Reminder,
        MessageRole::AgentInput => Role::AgentInput,
    }
}

impl Source {
    fn retained_bytes(&self) -> usize {
        match self {
            Self::Stored(_) | Self::HostInput { .. } => 0,
            Self::Inline(s) => s.len(),
            Self::Parts(parts, _) => parts.iter().map(Self::retained_bytes).sum(),
        }
    }
    fn body_bytes(&self) -> u64 {
        match self {
            Self::Stored(r) => r.byte_len,
            Self::HostInput { bytes, .. } => *bytes,
            Self::Inline(s) => s.len() as u64,
            Self::Parts(parts, _) => parts.iter().map(Self::body_bytes).sum(),
        }
    }
    fn resolve(&self, db: &storage::Database) -> Result<Option<String>, storage::StorageError> {
        match self {
            Self::Inline(s) => Ok(Some(s.clone())),
            Self::HostInput { id, run, .. } => Ok(db
                .host_input_receipts(std::slice::from_ref(id))?
                .into_iter()
                .find(|r| r.run_id == *run && r.status == storage::HostInputStatus::Delivered)
                .map(|r| protected_text(&r.text, usize::MAX))),
            Self::Stored(r) => Ok(db
                .resolve_bodies(&[*r])?
                .pop()
                .and_then(Result::ok)
                .map(|s| protected_text(&s, usize::MAX))),
            Self::Parts(parts, protect) => {
                let mut body = String::new();
                for part in parts {
                    match part.resolve(db)? {
                        Some(text) => body.push_str(&text),
                        None => return Ok(None),
                    }
                }
                Ok(Some(Bodies::shown(&body, usize::MAX, *protect)))
            }
        }
    }
}
#[derive(Clone, serde::Serialize)]
struct RawMessage {
    run: String,
    index: u64,
    role: MessageRole,
    parts: Vec<(String, bool)>,
    input: Option<InputBody>,
    #[serde(skip_serializing_if = "Option::is_none")]
    submission_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool: Option<storage::history::ToolRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    presentation: Option<storage::history::PresentationRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_len: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compaction: Option<storage::history::CompactionRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reminder: Option<storage::reminders::Reminder>,
    #[serde(skip_serializing_if = "Option::is_none")]
    discord_report: Option<storage::host_input::DiscordReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_input: Option<event_bus::PresentedInput>,
}
impl RawMessage {
    /// What the row may weigh once it is a view: a presentation expands past the tokens it
    /// is stored with, so its public bound is charged on top. Indexed history charges the
    /// same.
    fn budget_len(&self) -> usize {
        serde_json::to_vec(self)
            .expect("serializable message")
            .len()
            + self
                .presentation
                .as_ref()
                .map_or(0, storage::history::rows::presentation_public_bound)
    }
}
#[derive(Clone, serde::Serialize)]
struct InputBody {
    id: String,
    bytes: u64,
}
impl From<storage::history::read::Descriptor> for RawMessage {
    fn from(value: storage::history::read::Descriptor) -> Self {
        Self {
            run: value.run,
            index: value.index,
            role: message_role(value.role),
            parts: value.parts,
            input: value.input.map(|i| InputBody {
                id: i.id,
                bytes: i.bytes,
            }),
            submission_id: value.submission_id,
            tool: value.tool,
            presentation: value.presentation,
            context_len: value.context_len,
            compaction: value.compaction,
            reminder: value.reminder,
            discord_report: value.discord_report,
            agent_input: value.agent_input,
        }
    }
}
type PendingParts = storage::history::PendingParts;
type Digest = [u8; 32];

/// Where a message sits among the messages of every run: the committed row that emitted
/// it, or the one its input was merged ahead of (`i64::MAX` for trailing inputs).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Order(i64, bool, i64, String);

use storage::history::rows::wall_clock_ns;
use storage::history::spans;

fn extend(chain: &Digest, raw: &RawMessage) -> Digest {
    use sha2::{Digest as _, Sha256};
    let mut hash = Sha256::new();
    hash.update(chain);
    hash.update(serde_json::to_vec(raw).expect("serializable message"));
    hash.finalize().into()
}

fn by_acceptance(
    mut inputs: Vec<storage::host_input::DeliveredHostInput>,
) -> std::collections::VecDeque<storage::host_input::DeliveredHostInput> {
    inputs.sort_by(|a, b| (a.accepted_at_ns, &a.prompt_id).cmp(&(b.accepted_at_ns, &b.prompt_id)));
    inputs.into()
}

/// The transcript of one run, folded from its committed rows in id order and its
/// delivered inputs. No other run can change it.
#[derive(Clone)]
struct RunFold {
    run: String,
    reducer: storage::history::Reducer,
    parts: std::collections::BTreeMap<String, PendingParts>,
    merge_max: i64,
    last_id: i64,
    consumed: std::collections::BTreeMap<String, (i64, bool)>,
    /// Tool calls started and not yet completed, with the id of the event that started them;
    /// the input is read from that event when the completion is projected.
    starts: std::collections::BTreeMap<String, (i64, i64)>,
    /// The starts of the calls still running. A response of the model ends them all.
    running: std::collections::BTreeSet<i64>,
    /// Starts and completions since nothing was running.
    log: Vec<(i64, spans::Step)>,
    /// An input was placed before a call it waits for had completed.
    provisional: bool,
    /// Inputs that wait for running calls, how many of them have a place, the rows after
    /// the first of them, and the index of the first. All empty between folds.
    held: Vec<Held>,
    placed: usize,
    buffer: Vec<(Order, RawMessage)>,
    first_held_index: u64,
    #[cfg(test)]
    span_steps: u64,
    chain: Digest,
}

/// An input accepted while tool calls of its run were running: it follows the last of
/// them to complete.
#[derive(Clone)]
struct Held {
    input: Input,
    /// The first row stamped at or after its acceptance.
    row: i64,
    /// The id it goes ahead of.
    before: i64,
}

/// A row the fold can take: an event, or a tool start that only its payload hides, which
/// still tells where inputs are merged.
fn foldable(row: &storage::DeferredRow) -> bool {
    use storage::StoredEventFailureReason::{Payload, Variant};
    match row {
        storage::DeferredRow::Event(_) => true,
        storage::DeferredRow::Failed(failure) => {
            failure.kind.as_deref() == Some("Tool")
                && failure.subkind.as_deref() == Some("ToolStarted")
                && failure.wall_clock.is_some()
                && matches!(failure.reason, Payload(_) | Variant(_))
        }
    }
}

fn row_id(row: &storage::DeferredRow) -> i64 {
    match row {
        storage::DeferredRow::Event(row) => row.id,
        storage::DeferredRow::Failed(failure) => failure.id,
    }
}
impl RunFold {
    fn new(run: &str) -> Self {
        Self {
            run: run.to_owned(),
            reducer: Default::default(),
            parts: Default::default(),
            merge_max: i64::MIN,
            last_id: 0,
            consumed: Default::default(),
            starts: Default::default(),
            running: Default::default(),
            log: Default::default(),
            provisional: false,
            held: Default::default(),
            placed: 0,
            buffer: Default::default(),
            first_held_index: 0,
            #[cfg(test)]
            span_steps: 0,
            chain: [0; 32],
        }
    }
    /// Folds a [`foldable`] row.
    fn take(
        &mut self,
        db: &storage::Database,
        row: &storage::DeferredRow,
        inputs: &mut std::collections::VecDeque<storage::host_input::DeliveredHostInput>,
        emit: &mut impl FnMut(Order, RawMessage, &Digest),
    ) -> Result<(), storage::StorageError> {
        match row {
            storage::DeferredRow::Event(row) => self.row(db, row, inputs, emit),
            storage::DeferredRow::Failed(failure) => {
                if let Some(clock) = failure.wall_clock {
                    let at = wall_clock_ns(clock);
                    self.merge(failure.id, at, inputs, emit);
                    self.passed(failure.id, at);
                }
                Ok(())
            }
        }
    }
    /// An input goes ahead of this run's first committed row stamped at or after its
    /// acceptance, ties broken by prompt id. One accepted while tool calls were running
    /// follows the last of them to complete instead.
    fn row(
        &mut self,
        db: &storage::Database,
        row: &storage::DeferredStoredEvent,
        inputs: &mut std::collections::VecDeque<storage::host_input::DeliveredHostInput>,
        emit: &mut impl FnMut(Order, RawMessage, &Digest),
    ) -> Result<(), storage::StorageError> {
        let at = wall_clock_ns(row.event.meta.wall_clock);
        self.merge(row.id, at, inputs, emit);
        // The model answers only after its calls: what still runs here never completes. An
        // input shown in the transcript is no answer of the model.
        let response = matches!(
            &row.event.kind,
            EventKind::Message(message)
                if !matches!(message, MessageEvent::InputPresented { .. })
        );
        if response && !self.held.is_empty() {
            self.place_at_response(emit);
        }
        if let Some(message) = self.observe(
            db,
            row.id,
            at,
            &row.event.kind,
            row.format == storage::StoredFormat::Tokenized,
        )? {
            let order = Order(row.id, true, 0, String::new());
            if self.held.is_empty() {
                self.push(order, message, emit);
            } else {
                self.buffer.push((order, message));
            }
        }
        self.place_completed(row.id, emit);
        if response {
            self.running.clear();
            self.log.clear();
        }
        self.passed(row.id, at);
        Ok(())
    }
    fn passed(&mut self, id: i64, at: i64) {
        self.merge_max = self.merge_max.max(at);
        self.last_id = id;
    }
    /// Takes the inputs due at row `id`.
    fn merge(
        &mut self,
        id: i64,
        at: i64,
        inputs: &mut std::collections::VecDeque<storage::host_input::DeliveredHostInput>,
        emit: &mut impl FnMut(Order, RawMessage, &Digest),
    ) {
        while inputs.front().is_some_and(|r| r.accepted_at_ns <= at) {
            let input = inputs.pop_front().unwrap();
            self.consumed.insert(
                input.prompt_id.clone(),
                (input.accepted_at_ns, input.first_in_run),
            );
            if self.running.is_empty() {
                let order = Order(id, false, input.accepted_at_ns, input.prompt_id.clone());
                if let Some(message) = self.input(input) {
                    self.push(order, message, emit);
                }
            } else {
                if self.held.is_empty() {
                    self.first_held_index = self.reducer.next;
                }
                self.held.push(Held {
                    input,
                    row: id,
                    before: id,
                });
            }
        }
    }
    /// Places the inputs whose running calls have all completed by row `id`: those are the
    /// inputs that no call still running had started before.
    fn place_completed(&mut self, id: i64, emit: &mut impl FnMut(Order, RawMessage, &Digest)) {
        let oldest = self.running.first().copied().unwrap_or(i64::MAX);
        while let Some(held) = self.held.get_mut(self.placed)
            && held.row <= oldest
        {
            // No row can follow the last id.
            if id < i64::MAX {
                held.before = id + 1;
            }
            self.placed += 1;
        }
        if !self.held.is_empty() && self.placed == self.held.len() {
            self.flush(emit);
        }
        if self.running.is_empty() {
            self.log.clear();
        }
    }
    /// Places every waiting input, the calls still running having ended without completing.
    fn place_at_response(&mut self, emit: &mut impl FnMut(Order, RawMessage, &Digest)) {
        let mut visited = 0;
        let spans = spans::Spans::build(&self.log, &self.running, &mut visited);
        #[cfg(test)]
        {
            self.span_steps += visited;
        }
        for held in &mut self.held[self.placed..] {
            if let spans::Place::After(id) = spans.place(held.row)
                && id < i64::MAX
            {
                held.before = id + 1;
            }
        }
        self.flush(emit);
    }
    /// Ends a fold: an input still waiting stays where it was accepted until more rows are
    /// folded.
    fn settle(&mut self, emit: &mut impl FnMut(Order, RawMessage, &Digest)) {
        if !self.held.is_empty() {
            self.provisional = true;
            self.flush(emit);
        }
    }
    /// A published input may still move: a call it may wait for is running.
    fn at_risk(&self, trailing: bool) -> bool {
        !self.running.is_empty() && (self.provisional || trailing)
    }
    /// Emits the waiting inputs among the buffered rows and numbers both again.
    fn flush(&mut self, emit: &mut impl FnMut(Order, RawMessage, &Digest)) {
        let held = std::mem::take(&mut self.held);
        let mut rows = std::mem::take(&mut self.buffer).into_iter().peekable();
        self.placed = 0;
        self.reducer.next = self.first_held_index;
        // Inputs keep their acceptance order: none goes ahead of the one before it.
        let mut before = i64::MIN;
        for held in held {
            before = before.max(held.before);
            let order = Order(
                before,
                false,
                held.input.accepted_at_ns,
                held.input.prompt_id.clone(),
            );
            while let Some((row, message)) = rows.next_if(|(row, _)| *row < order) {
                self.renumber(row, message, emit);
            }
            if let Some(message) = self.input(held.input) {
                self.push(order, message, emit);
            }
        }
        for (row, message) in rows {
            self.renumber(row, message, emit);
        }
    }
    fn renumber(
        &mut self,
        order: Order,
        mut message: RawMessage,
        emit: &mut impl FnMut(Order, RawMessage, &Digest),
    ) {
        message.index = self.reducer.next;
        self.reducer.next += 1;
        self.push(order, message, emit);
    }
    /// A receipt is authoritative even if its notification has not been stored.
    fn trailing(
        &mut self,
        inputs: std::collections::VecDeque<storage::host_input::DeliveredHostInput>,
        emit: &mut impl FnMut(Order, RawMessage, &Digest),
    ) {
        for input in inputs {
            let order = Order(
                i64::MAX,
                false,
                input.accepted_at_ns,
                input.prompt_id.clone(),
            );
            if let Some(message) = self.input(input) {
                self.push(order, message, emit);
            }
        }
    }
    fn push(
        &mut self,
        order: Order,
        message: RawMessage,
        emit: &mut impl FnMut(Order, RawMessage, &Digest),
    ) {
        self.chain = extend(&self.chain, &message);
        emit(order, message, &self.chain);
    }
    fn raw(&self, message: storage::history::Message) -> RawMessage {
        RawMessage {
            run: self.run.clone(),
            index: message.index,
            role: message_role(message.role),
            parts: message.parts,
            input: None,
            submission_id: None,
            tool: message.tool,
            presentation: message.presentation,
            context_len: message.context_len,
            compaction: message.compaction,
            reminder: None,
            discord_report: None,
            agent_input: message.agent_input,
        }
    }
    fn observe(
        &mut self,
        db: &storage::Database,
        id: i64,
        at: i64,
        kind: &EventKind,
        tokenized: bool,
    ) -> Result<Option<RawMessage>, storage::StorageError> {
        let response = match kind {
            EventKind::Message(MessageEvent::MessagePart { response_id, .. }) => {
                Some(response_id.clone())
            }
            _ => None,
        };
        let mut pending = response.as_ref().and_then(|id| self.parts.remove(id));
        let mut start = None;
        let mut duration = None;
        if let Some((_, call_id, _)) = storage::history::rows::tool_start(kind, tokenized) {
            self.starts.insert(call_id.to_owned(), (id, at));
            self.running.insert(id);
            self.log.push((id, spans::Step::Start(id)));
        } else if let EventKind::Tool(event_bus::ToolEvent::ToolCompleted {
            call_id,
            run_id: Some(_),
            ..
        }) = kind
        {
            // A start that is gone or unreadable leaves the input unknown.
            if let Some((started, began)) = self.starts.remove(call_id) {
                if self.running.remove(&started) {
                    self.log.push((id, spans::Step::Done(started)));
                }
                duration = storage::history::rows::duration_ms(began, at);
                start = db.tool_start_input(started).ok().flatten();
            }
        }
        let resolved = storage::history::rows::parentless_prompt_run(kind)
            .map(|run| db.initial_prompt_source(run))
            .transpose()?
            .flatten();
        let mut message = self
            .reducer
            .observe(kind, tokenized, &mut pending, start, resolved);
        if let Some(tool) = message.as_mut().and_then(|m| m.tool.as_mut()) {
            tool.duration_ms = duration;
        }
        if let Some((id, pending)) = response.zip(pending) {
            self.parts.insert(id, pending);
        }
        Ok(message.map(|message| self.raw(message)))
    }
    fn input(&mut self, input: storage::host_input::DeliveredHostInput) -> Option<RawMessage> {
        if let Some(reminder) = input.reminder {
            let index = self.reducer.next;
            self.reducer.next += 1;
            return Some(RawMessage {
                run: self.run.clone(),
                index,
                role: MessageRole::Reminder,
                parts: vec![],
                input: None,
                submission_id: None,
                tool: None,
                presentation: None,
                context_len: None,
                compaction: None,
                reminder: Some(reminder),
                discord_report: None,
                agent_input: None,
            });
        }
        if let Some(report) = input.discord_report {
            let index = self.reducer.next;
            self.reducer.next += 1;
            return Some(RawMessage {
                run: self.run.clone(),
                index,
                role: MessageRole::Notice,
                parts: vec![],
                input: None,
                submission_id: None,
                tool: None,
                presentation: None,
                context_len: None,
                compaction: None,
                reminder: None,
                discord_report: Some(report),
                agent_input: None,
            });
        }
        if input.first_in_run {
            self.reducer.initial_receipt = true;
        }
        if let Some(value) = input.text {
            let id = input.prompt_id.clone();
            return self
                .message(MessageRole::User, vec![(value, false)], false, false)
                .map(|mut raw| {
                    raw.submission_id = Some(id);
                    raw
                });
        }
        let raw = RawMessage {
            run: self.run.clone(),
            index: self.reducer.next,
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
        self.reducer.next += 1;
        Some(raw)
    }
    fn message(
        &mut self,
        role: MessageRole,
        parts: Vec<(String, bool)>,
        prompt: bool,
        finish: bool,
    ) -> Option<RawMessage> {
        let role = storage_role(role);
        self.reducer
            .message(role, parts, prompt, finish)
            .map(|message| self.raw(message))
    }
}

/// The sentence of the intake's history for a word a lead recorded: the conversation that wrote it and
/// what it said. `None` when the receipt is not for the conversation read, which shows nothing.
///
/// The conversation is named by its title as stored (one clean line, masked, no longer than a title),
/// and the sentence is the one the owner's screen recognises
/// (`workbench_protocol::namespaces::settings::parse_discord_report_notice`). It is the intake's own
/// record, drawn as a row there; the screen never takes a message of the owner for it.
fn discord_report_text(
    thread: &ThreadId,
    report: &storage::host_input::DiscordReport,
) -> Option<String> {
    use storage::host_input::DiscordReport;
    match report {
        DiscordReport::Outcome(report) => outcome_text(thread, report),
        // What the lead was told, word for word: the runtime builds it from the same ledger row, so
        // the owner's screen recognises one shape (the golden file of the runtime).
        DiscordReport::Candidate(shown) => (shown.lead_thread == thread.as_str())
            .then(|| runtime::discord_candidates::candidate_body(&shown.announcement).ok())
            .flatten(),
    }
}

fn outcome_text(
    thread: &ThreadId,
    report: &storage::host_input::DiscordOutcomeReport,
) -> Option<String> {
    use storage::discord_candidate::DiscordCandidateOutcome as Word;
    use workbench_protocol::namespaces::settings::{DiscordPostOutcome, discord_report_notice};
    if report.intake_thread != thread.as_str() {
        return None;
    }
    let reported = match report.outcome {
        Word::Accepted => DiscordPostOutcome::InProgress,
        Word::Declined => DiscordPostOutcome::Declined,
        Word::Completed => DiscordPostOutcome::Done,
    };
    let title: String = protected_text(report.lead_title.as_deref().unwrap_or(""), MAX_TITLE_BYTES)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let title = title.trim();
    discord_report_notice(if title.is_empty() { "Untitled" } else { title }, reported)
}

fn unreadable() -> storage::StorageError {
    storage::StorageError::Io("unreadable committed history".into())
}

/// Folds `run` through `through` and returns the inputs no committed row has taken yet, or
/// `None` when a committed row of the run cannot be read. That concerns this run alone,
/// unlike an error, which is a failure of the storage itself.
fn fold_run(
    db: &storage::Database,
    run: &str,
    through: i64,
    inputs: Vec<storage::host_input::DeliveredHostInput>,
    mut emit: impl FnMut(Order, RawMessage, &Digest),
) -> Result<
    Option<(
        RunFold,
        std::collections::VecDeque<storage::host_input::DeliveredHostInput>,
    )>,
    storage::StorageError,
> {
    let mut fold = RunFold::new(run);
    let mut inputs = by_acceptance(inputs);
    let mut failed = false;
    let mut folding = Ok(());
    db.for_each_committed_event_of_run(run, through, |row| {
        let of_run = match &row {
            storage::DeferredRow::Event(_) => true,
            storage::DeferredRow::Failed(failed) => failed.run_id.as_deref() == Some(run),
        };
        if of_run && foldable(&row) {
            if folding.is_ok() {
                folding = fold.take(db, &row, &mut inputs, &mut emit);
            }
        } else {
            failed = true;
        }
    })?;
    folding?;
    Ok((!failed).then(|| {
        fold.settle(&mut emit);
        (fold, inputs)
    }))
}

const ANCHORS: usize = 8;
const INLINE_INPUT_BYTES: u64 = 16 * 1024;

type Header = storage::host_input::DeliveredHostInputHeader;
type Input = storage::host_input::DeliveredHostInput;
/// A message count and the prefix digest after that many messages.
type Shown = (u64, Digest);

// Keep the scanner's run state inline instead of adding an allocation on resync.
#[allow(clippy::large_enum_variant)]
enum Slot {
    Cold(Vec<Header>),
    Hot {
        fold: RunFold,
        published: Shown,
    },
    /// A committed row of the run cannot be read. The run publishes nothing and is not read
    /// again until the scanner is cut again or re-created, or the run is listed anew.
    Unreadable,
}

#[allow(clippy::large_enum_variant)]
enum Next {
    Hot(Option<RunFold>, Shown),
    Cold(Option<Vec<Header>>),
    Unreadable,
}

/// Only fold state, counts and a chained prefix digest are retained, not the historical bodies.
#[derive(Default)]
pub(crate) struct CommitScanner {
    cut: Option<i64>,
    // While a committed row is stored unchanged every later row has a larger id.
    anchors: VecDeque<(i64, storage::EventStamp)>,
    slots: std::collections::BTreeMap<String, Slot>,
}

/// What one pass of the scanner found besides the rows it handed to `visit`.
#[derive(Default)]
pub(crate) struct Changes {
    /// The published history changed in a way no single thread can repair.
    pub resync: bool,
    /// Threads whose published rows were renumbered by a late delivery; the rows `visit`
    /// received for them are only the ones committed after what was published. Also the
    /// threads of runs that just became unreadable, for which `visit` received no row.
    pub invalidated: Vec<ThreadId>,
}

struct Step {
    cut: i64,
    rewritten: bool,
    /// Runs renumbered only by a delivery that is older than rows already published, and runs
    /// that just became unreadable.
    invalidated: std::collections::BTreeSet<String>,
    anchors: VecDeque<(i64, storage::EventStamp)>,
    slots: std::collections::BTreeMap<String, Next>,
    fresh: Vec<(Order, RawMessage)>,
}

#[derive(Default)]
struct Collector {
    published: std::collections::BTreeMap<String, Shown>,
    prefixes: std::collections::BTreeMap<String, Digest>,
    fresh: Vec<(Order, RawMessage)>,
    /// Runs folded again for a changed delivery, with the id of the last committed row they had
    /// folded before. If such a run turns out renumbered, its new rows are the ones committed
    /// after that row; an index cannot tell them from the rows the delivery pushed down.
    late: std::collections::BTreeMap<String, i64>,
    late_fresh: Vec<(Order, RawMessage)>,
}
impl Collector {
    fn resume(&mut self, run: &str, published: Shown, start: Shown) {
        self.published.insert(run.to_owned(), published);
        if published.0 == start.0 {
            self.prefixes.insert(run.to_owned(), start.1);
        }
    }
    fn emit(&mut self, order: Order, message: RawMessage, chain: &Digest) {
        let count = self.published.get(&message.run).map_or(0, |(n, _)| *n);
        if message.index + 1 == count {
            self.prefixes.insert(message.run.clone(), *chain);
        }
        if let Some(boundary) = self.late.get(&message.run)
            && order.1
            && order.0 > *boundary
        {
            self.late_fresh.push((order.clone(), message.clone()));
        }
        if message.index >= count {
            self.fresh.push((order, message));
        }
    }
}

fn with_texts<'a>(
    db: &storage::Database,
    headers: std::collections::BTreeMap<&'a str, Vec<Header>>,
) -> Result<std::collections::BTreeMap<&'a str, VecDeque<Input>>, storage::StorageError> {
    let wanted: Vec<String> = headers
        .values()
        .flatten()
        .filter(|h| !h.is_reminder && !h.is_discord_report && h.text_bytes <= INLINE_INPUT_BYTES)
        .map(|h| h.prompt_id.clone())
        .collect();
    let mut texts: std::collections::HashMap<_, _> = if wanted.is_empty() {
        Default::default()
    } else {
        db.delivered_host_input_texts(&wanted)?
            .into_iter()
            .collect()
    };
    headers
        .into_iter()
        .map(|(run, inputs)| {
            let mut page = VecDeque::new();
            for h in inputs {
                let reminder = if h.is_reminder {
                    let Some(row) = db.reminder_delivery(&h.prompt_id)? else {
                        continue;
                    };
                    Some(row)
                } else {
                    None
                };
                let discord_report = if h.is_discord_report {
                    let Some(row) = db.discord_report_delivery(&h.prompt_id)? else {
                        continue;
                    };
                    Some(row)
                } else {
                    None
                };
                page.push_back(Input {
                    text: if !h.is_reminder
                        && !h.is_discord_report
                        && h.text_bytes <= INLINE_INPUT_BYTES
                    {
                        texts.remove(&h.prompt_id).flatten()
                    } else {
                        None
                    },
                    prompt_id: h.prompt_id,
                    run_id: h.run_id,
                    text_bytes: h.text_bytes,
                    accepted_at_ns: h.accepted_at_ns,
                    first_in_run: h.first_in_run,
                    reminder,
                    discord_report,
                });
            }
            Ok((run, page))
        })
        .collect()
}

fn tentative(
    fold: &RunFold,
    rest: VecDeque<Input>,
    emit: &mut impl FnMut(Order, RawMessage, &Digest),
) -> Shown {
    if rest.is_empty() {
        return (fold.reducer.next, fold.chain);
    }
    let mut tail = fold.clone();
    tail.trailing(rest, emit);
    (tail.reducer.next, tail.chain)
}

/// Emits nothing: clients read what precedes the cut through ReadCommittedHistory.
fn hydrate(
    db: &storage::Database,
    run: &str,
    cut: i64,
    baseline: VecDeque<Input>,
) -> Result<Option<(RunFold, VecDeque<Input>, Shown)>, storage::StorageError> {
    Ok(
        fold_run(db, run, cut, baseline.into(), |_, _, _| {})?.map(|(fold, rest)| {
            let published = tentative(&fold, rest.clone(), &mut |_, _, _| {});
            (fold, rest, published)
        }),
    )
}

impl CommitScanner {
    pub(crate) fn initialized(&self) -> bool {
        self.cut.is_some()
    }

    fn live_anchors(
        &self,
        db: &storage::Database,
    ) -> Result<VecDeque<(i64, storage::EventStamp)>, storage::StorageError> {
        if self.anchors.is_empty() {
            return Ok(VecDeque::new());
        }
        let ids: Vec<i64> = self.anchors.iter().map(|(id, _)| *id).collect();
        let stored: std::collections::HashMap<_, _> = db.event_stamps(&ids)?.into_iter().collect();
        Ok(self
            .anchors
            .iter()
            .filter(|(id, stamp)| stored.get(id) == Some(stamp))
            .cloned()
            .collect())
    }

    fn hot(&self, run: &str) -> &RunFold {
        match &self.slots[run] {
            Slot::Hot { fold, .. } => fold,
            Slot::Cold(_) | Slot::Unreadable => {
                unreachable!("a Cold run is hydrated before it is folded")
            }
        }
    }

    fn baseline(&self, run: &str) -> &[Header] {
        match &self.slots[run] {
            Slot::Cold(baseline) => baseline,
            Slot::Hot { .. } | Slot::Unreadable => unreachable!("only a Cold run has a baseline"),
        }
    }

    fn advance(
        &self,
        db: &storage::Database,
        runs: &[String],
    ) -> Result<Step, storage::StorageError> {
        self.advance_through(db, runs, db.last_event_id()?)
    }

    /// Folds the rows up to `through`, with the receipts as they are now.
    fn advance_through(
        &self,
        db: &storage::Database,
        runs: &[String],
        through: i64,
    ) -> Result<Step, storage::StorageError> {
        use std::collections::{BTreeMap, BTreeSet, HashSet};
        let anchors = self.live_anchors(db)?;
        // With every anchor gone a row may have been written below the last window:
        // cut again and let clients resynchronize.
        let recut = self.cut.is_none() || (anchors.is_empty() && !self.anchors.is_empty());
        // Cut before reading receipts, so a delivery in between joins the baseline.
        let cut_row = if recut { db.max_committed_id()? } else { None };
        let mut headers = BTreeMap::<String, Vec<Header>>::new();
        for header in db.delivered_host_input_headers()? {
            // A recorded word is a row only while the ledger still stands behind it (its
            // conversation may be deleted by retention): one it no longer stands behind is no
            // delivery here, so a run that had folded it is folded again, as for any change to
            // a delivery already merged, and the numbers after it follow the history read.
            if header.is_discord_report && db.discord_report_delivery(&header.prompt_id)?.is_none()
            {
                continue;
            }
            headers
                .entry(header.run_id.clone())
                .or_default()
                .push(header);
        }
        for inputs in headers.values_mut() {
            inputs.sort_by(|a, b| {
                (a.accepted_at_ns, &a.prompt_id).cmp(&(b.accepted_at_ns, &b.prompt_id))
            });
        }
        if recut {
            return Ok(Step {
                cut: cut_row.as_ref().map_or(0, |(id, _)| *id),
                rewritten: self.cut.is_some(),
                invalidated: Default::default(),
                anchors: cut_row.into_iter().collect(),
                slots: runs
                    .iter()
                    .map(|run| {
                        let baseline = headers.remove(run).unwrap_or_default();
                        (run.clone(), Next::Cold(Some(baseline)))
                    })
                    .collect(),
                fresh: Vec::new(),
            });
        }
        let cut = self.cut.unwrap_or_default();
        let floor = anchors.back().map_or(0, |(id, _)| *id);

        let mut cold = BTreeSet::<&str>::new();
        let mut thawing = BTreeMap::<&str, Vec<Header>>::new();
        let mut listed = BTreeMap::<&str, Vec<Header>>::new();
        // Runs that are unreadable already, joined by those this step finds so.
        let mut unreadable: BTreeSet<&str> = runs
            .iter()
            .map(String::as_str)
            .filter(|run| matches!(self.slots.get(*run), Some(Slot::Unreadable)))
            .collect();
        for run in runs {
            if unreadable.contains(run.as_str()) {
                continue;
            }
            let inputs = headers.remove(run).unwrap_or_default();
            if let Some(Slot::Cold(baseline)) = self.slots.get(run) {
                if *baseline == inputs {
                    cold.insert(run);
                    continue;
                }
                thawing.insert(run, baseline.clone());
            }
            listed.insert(run, inputs);
        }
        let mut thawed = BTreeMap::<&str, (RunFold, Shown)>::new();
        for (run, baseline) in with_texts(db, thawing)? {
            match hydrate(db, run, cut, baseline)? {
                Some((fold, _, published)) => {
                    thawed.insert(run, (fold, published));
                }
                None => {
                    listed.remove(run);
                    unreadable.insert(run);
                }
            }
        }

        let mut collector = Collector::default();
        let mut rebuild = BTreeSet::<&str>::new();
        let mut pending = BTreeMap::<&str, Vec<Header>>::new();
        // Runs whose published inputs may move, with all their inputs: if rows arrive they
        // are folded again from the start instead of being appended to.
        let mut doubtful = BTreeMap::<&str, Vec<Header>>::new();
        for (run, mut inputs) in listed {
            let slot = match self.slots.get(run) {
                Some(Slot::Hot { fold, published }) => Some((fold, *published)),
                _ => thawed.get(run).map(|(fold, published)| (fold, *published)),
            };
            let shown = slot.map_or((0, [0; 32]), |(_, published)| published);
            let start = match slot {
                // A delivery at or before rows already folded, or a change to one already
                // merged, can only be placed by folding the run again.
                Some((fold, _))
                    if inputs
                        .iter()
                        .filter(|h| h.accepted_at_ns <= fold.merge_max)
                        .map(|h| (h.prompt_id.clone(), (h.accepted_at_ns, h.first_in_run)))
                        .collect::<BTreeMap<_, _>>()
                        == fold.consumed =>
                {
                    let trailing = inputs.iter().any(|h| h.accepted_at_ns > fold.merge_max);
                    if fold.at_risk(trailing) {
                        doubtful.insert(run, inputs.clone());
                    }
                    inputs.retain(|h| h.accepted_at_ns > fold.merge_max);
                    (fold.reducer.next, fold.chain)
                }
                _ => {
                    rebuild.insert(run);
                    if let Some((fold, _)) = slot {
                        collector.late.insert(run.to_owned(), fold.last_id);
                    }
                    (0, [0; 32])
                }
            };
            collector.resume(run, shown, start);
            pending.insert(run, inputs);
        }
        let mut pending = with_texts(db, pending)?;

        let ranged: HashSet<&str> = runs
            .iter()
            .map(String::as_str)
            .filter(|run| !unreadable.contains(run))
            .filter(|run| floor == 0 || !rebuild.contains(run))
            .collect();
        let mut staged = BTreeMap::<&str, RunFold>::new();
        for (run, (fold, _)) in thawed {
            if !rebuild.contains(run) {
                staged.insert(run, fold);
            }
        }
        for run in &ranged {
            if rebuild.contains(run) {
                staged.insert(run, RunFold::new(run));
            }
        }
        let mut woken = BTreeMap::<&str, Vec<storage::DeferredRow>>::new();
        let mut refold = BTreeSet::<&str>::new();
        let mut folding = Ok(());
        let newest = db.for_each_committed_event_after(&ranged, floor, through, |row| {
            let run = match &row {
                storage::DeferredRow::Event(row) => row
                    .run_id
                    .as_deref()
                    .or_else(|| row.event.kind.primary_run_id()),
                // Storage hands a failed row over only when its column names a ranged run.
                storage::DeferredRow::Failed(failed) => failed.run_id.as_deref(),
            };
            let Some(run) = run.and_then(|run| ranged.get(run).copied()) else {
                return;
            };
            if !foldable(&row) {
                unreadable.insert(run);
                return;
            }
            if cold.contains(run) {
                woken.entry(run).or_default().push(row);
                return;
            }
            let folded = staged
                .get(run)
                .map_or_else(|| self.hot(run).last_id, |fold| fold.last_id);
            if row_id(&row) <= folded {
                return;
            }
            if doubtful.contains_key(run) {
                refold.insert(run);
                return;
            }
            let fold = staged.entry(run).or_insert_with(|| self.hot(run).clone());
            if folding.is_ok() {
                folding = fold.take(db, &row, pending.get_mut(run).unwrap(), &mut |o, m, c| {
                    collector.emit(o, m, c)
                });
            }
        })?;
        folding?;
        woken.retain(|run, _| !unreadable.contains(run));
        doubtful.retain(|run, _| refold.contains(run) && !unreadable.contains(run));
        for (run, inputs) in with_texts(db, doubtful)? {
            let folded = staged
                .get(run)
                .map_or_else(|| self.hot(run).last_id, |fold| fold.last_id);
            let published = collector.published[run];
            collector.prefixes.remove(run);
            collector.resume(run, published, (0, [0; 32]));
            collector.late.insert(run.to_owned(), folded);
            let Some((fold, rest)) =
                fold_run(db, run, through, inputs.into(), |o, m, c: &Digest| {
                    collector.emit(o, m, c)
                })?
            else {
                unreadable.insert(run);
                continue;
            };
            staged.insert(run, fold);
            pending.insert(run, rest);
        }
        // Every window since the cut started at or above it, so a Cold run has no rows
        // between the cut and this window: fold it up to the cut, then on.
        let baselines = woken
            .keys()
            .map(|run| (*run, self.baseline(run).to_vec()))
            .collect();
        for (run, baseline) in with_texts(db, baselines)? {
            let Some((mut fold, mut rest, published)) = hydrate(db, run, cut, baseline.clone())?
            else {
                unreadable.insert(run);
                continue;
            };
            let rows = woken.remove(run).unwrap_or_default();
            if fold.at_risk(!rest.is_empty()) {
                collector.resume(run, published, (0, [0; 32]));
                collector.late.insert(run.to_owned(), fold.last_id);
                let Some(refolded) =
                    fold_run(db, run, through, baseline.into(), |o, m, c: &Digest| {
                        collector.emit(o, m, c)
                    })?
                else {
                    unreadable.insert(run);
                    continue;
                };
                (fold, rest) = refolded;
            } else {
                collector.resume(run, published, (fold.reducer.next, fold.chain));
                for row in rows {
                    if row_id(&row) > fold.last_id {
                        fold.take(db, &row, &mut rest, &mut |o, m, c| collector.emit(o, m, c))?;
                    }
                }
            }
            cold.remove(run);
            staged.insert(run, fold);
            pending.insert(run, rest);
        }
        for run in rebuild.iter().filter(|run| !ranged.contains(*run)) {
            let inputs = pending.remove(run).unwrap_or_default().into();
            let Some((fold, rest)) = fold_run(db, run, through, inputs, |o, m, c: &Digest| {
                collector.emit(o, m, c)
            })?
            else {
                unreadable.insert(run);
                continue;
            };
            staged.insert(run, fold);
            pending.insert(run, rest);
        }
        for fold in staged.values_mut() {
            fold.settle(&mut |o, m, c| collector.emit(o, m, c));
        }
        let mut slots = BTreeMap::new();
        let mut rewritten = false;
        let mut invalidated = std::collections::BTreeSet::new();
        for run in runs {
            if unreadable.contains(run.as_str()) {
                slots.insert(run.clone(), Next::Unreadable);
                continue;
            }
            if cold.contains(run.as_str()) {
                slots.insert(run.clone(), Next::Cold(None));
                continue;
            }
            let base = staged.get(run.as_str()).unwrap_or_else(|| self.hot(run));
            let rest = pending.remove(run.as_str()).unwrap_or_default();
            let shown = tentative(base, rest, &mut |o, m, c| collector.emit(o, m, c));
            // Delivered may arrive after messages following its acceptance time were
            // published. Never silently renumber their append-only indices.
            let (count, chain) = collector.published[run];
            // A run that was already folded and is folded again for a changed delivery,
            // and only gained rows, is renumbered in its thread alone.
            if shown.0 < count || collector.prefixes.get(run) != Some(&chain) {
                if shown.0 >= count && collector.late.contains_key(run) {
                    invalidated.insert(run.clone());
                } else {
                    rewritten = true;
                }
            }
            slots.insert(run.clone(), Next::Hot(staged.remove(run.as_str()), shown));
        }
        let mut fresh = collector.fresh;
        if !invalidated.is_empty() {
            fresh.retain(|(_, message)| !invalidated.contains(&message.run));
            fresh.extend(
                collector
                    .late_fresh
                    .into_iter()
                    .filter(|(_, message)| invalidated.contains(&message.run)),
            );
        }
        // An unreadable run publishes none of this step's rows, not even those read before the
        // bad one. Its thread is told once, when the run turns unreadable.
        fresh.retain(|(_, message)| !unreadable.contains(message.run.as_str()));
        invalidated.extend(
            unreadable
                .into_iter()
                .filter(|run| !matches!(self.slots.get(*run), Some(Slot::Unreadable)))
                .map(str::to_owned),
        );
        fresh.sort_by(|a, b| a.0.cmp(&b.0));
        let mut anchors = anchors;
        if let Some(newest) = newest {
            anchors.push_back(newest);
            while anchors.len() > ANCHORS {
                anchors.pop_front();
            }
        }
        Ok(Step {
            cut,
            rewritten,
            invalidated,
            anchors,
            slots,
            fresh,
        })
    }

    fn commit(&mut self, step: Step) -> bool {
        let Step {
            cut,
            rewritten,
            anchors,
            slots,
            ..
        } = step;
        let mut old = std::mem::take(&mut self.slots);
        self.slots = slots
            .into_iter()
            .map(|(run, next)| {
                let slot = match (next, old.remove(&run)) {
                    (Next::Hot(Some(fold), published), _)
                    | (Next::Hot(None, published), Some(Slot::Hot { fold, .. })) => {
                        Slot::Hot { fold, published }
                    }
                    (Next::Cold(Some(baseline)), _)
                    | (Next::Cold(None), Some(Slot::Cold(baseline))) => Slot::Cold(baseline),
                    (Next::Unreadable, old) => {
                        if !matches!(old, Some(Slot::Unreadable)) {
                            // No payload or decoder message: either may quote stored text.
                            tracing::warn!(
                                run_id = %run,
                                "committed history of a run cannot be read; its live rows stop"
                            );
                        }
                        Slot::Unreadable
                    }
                    _ => unreachable!("every listed run is staged or retained"),
                };
                (run, slot)
            })
            .collect();
        self.cut = Some(cut);
        self.anchors = anchors;
        rewritten
    }
}

fn committed_messages(
    db: &storage::Database,
    runs: &[String],
    high_water: i64,
) -> Result<Vec<RawMessage>, storage::StorageError> {
    let mut ordered = Vec::new();
    let mut emit = |order, message, _: &Digest| ordered.push((order, message));
    for run in runs {
        let inputs = db.delivered_host_input_history(run)?;
        let (mut fold, rest) =
            fold_run(db, run, high_water, inputs, &mut emit)?.ok_or_else(unreadable)?;
        fold.trailing(rest, &mut emit);
    }
    // Each run's messages are already in order: this is their k-way merge.
    ordered.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(ordered.into_iter().map(|(_, message)| message).collect())
}

#[cfg(test)]
mod agent_input_tests;
#[cfg(test)]
mod paging_tests;
mod presentation;
#[cfg(test)]
mod quarantine_tests;
#[cfg(test)]
mod tests;

/// The source of an agent input as a client may see it: an id the protocol cannot carry is
/// left out, and the writer's short texts are masked and cut like other history.
fn agent_input_view(input: event_bus::PresentedInput) -> AgentInputView {
    use event_bus::PresentedInputKind as Stored;
    let line = |value: Option<String>, max: usize| {
        value
            .map(|value| Bodies::shown(&value, max, true))
            .filter(|value| !value.is_empty())
    };
    AgentInputView {
        kind: match input.kind {
            Stored::TaskPrompt => AgentInputKind::TaskPrompt,
            Stored::LaneBrief => AgentInputKind::LaneBrief,
            Stored::Handoff => AgentInputKind::Handoff,
            Stored::Send => AgentInputKind::Send,
            Stored::Reply => AgentInputKind::Reply,
            Stored::Steering => AgentInputKind::Steering,
            Stored::CompletionNotice => AgentInputKind::CompletionNotice,
            Stored::QuestionNotice => AgentInputKind::QuestionNotice,
            Stored::ParentAnswer => AgentInputKind::ParentAnswer,
            Stored::LaneAnswer => AgentInputKind::LaneAnswer,
            Stored::LaneNotification => AgentInputKind::LaneNotification,
            Stored::WorkspaceUpdate => AgentInputKind::WorkspaceUpdate,
            Stored::HarnessNotice => AgentInputKind::HarnessNotice,
            Stored::Other => AgentInputKind::Other,
        },
        topic: line(input.topic, MAX_NAME_BYTES),
        summary: line(input.summary, MAX_TITLE_BYTES),
        sender_run: input.sender_run_id.and_then(|id| RunId::new(id).ok()),
        sender_thread: input.sender_thread_id.and_then(|id| ThreadId::new(id).ok()),
        lane: input.lane_id.and_then(|id| LaneId::new(id).ok()),
        item_id: input
            .item_id
            .filter(|id| !id.is_empty() && id.len() <= MAX_NAME_BYTES),
        truncated_from_bytes: input.truncated_from_bytes.map(ByteOffset),
    }
}

fn compaction_view(row: storage::history::CompactionRow) -> CompactionView {
    use storage::history::CompactionOrigin as Stored;
    // An id is cut for display only, and the cut is told: it must not be copied as the id.
    let checkpoint_id_truncated = row.checkpoint_id.len() > MAX_NAME_BYTES;
    let mut checkpoint_id = row.checkpoint_id;
    if checkpoint_id_truncated {
        checkpoint_id.truncate(checkpoint_id.floor_char_boundary(MAX_NAME_BYTES));
    }
    CompactionView {
        origin: match row.origin {
            Stored::Automatic => CompactionOrigin::Automatic,
            Stored::Manual => CompactionOrigin::Manual,
            Stored::Agent => CompactionOrigin::Agent,
            Stored::ModelSwitch => CompactionOrigin::ModelSwitch,
            Stored::Idle { delay_minutes } => CompactionOrigin::Idle { delay_minutes },
        },
        tokens_before: row.tokens_before,
        tokens_after: row.tokens_after,
        // An operation key is never cut: a cut one could name another operation.
        operation: Some(row.operation_id).filter(|id| !id.is_empty() && id.len() <= MAX_NAME_BYTES),
        context_window_tokens: row.context_window_tokens,
        threshold_percent: row.threshold_percent,
        range_start: row.range_start,
        range_end: row.range_end,
        checkpoint_id,
        checkpoint_id_truncated,
    }
}
