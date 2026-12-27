//! Stream protocol version 1 between the core and the executor: UTF-8 JSON Lines, one frame
//! per line. It is versioned on its own, apart from the workbench protocol.
//!
//! A received line is at most [`MAX_FRAME`] bytes, and a line that is not terminated is
//! never acted on. A sent frame is measured after serialisation. An unknown `t`, a wrong
//! type or an over-long line is a violation: the core treats the connection as dead, and the
//! executor answers [`ExecFrame::Fatal`] and takes no further call.

use std::io::{self, BufRead, Write};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

pub const PROTOCOL: &str = "evorch-tool-exec";
pub const VERSION: u32 = 1;
/// Longest frame, its newline included.
pub const MAX_FRAME: usize = 32 * 1024 * 1024;
/// Longest serialised `.result` record.
pub const MAX_RESULT_RECORD: usize = 31 * 1024 * 1024;
pub const MAX_CONTENT: usize = 64 * 1024;
pub const MAX_WHOLE_TEXT: usize = 1024 * 1024;
pub const MAX_IMAGES: usize = 4;
/// Longest `run_id`, `call_id` and `parent_call_id`.
pub const MAX_ID_TEXT: usize = 256;
pub const MAX_LIST_CALL_IDS: usize = 64;
pub const MAX_LIST_ENTRIES: usize = 256;
pub const MAX_LIST_BYTES: usize = 1024 * 1024;
/// Longest `detail` of a refusal.
pub const MAX_REFUSAL_DETAIL: usize = 1024;

/// Whether `id` is a lowercase UUIDv4. Every id that becomes part of a record path is
/// checked with this before it is used.
#[must_use]
pub fn is_call_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            14 => byte == b'4',
            19 => matches!(byte, b'8' | b'9' | b'a' | b'b'),
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        })
}

/// What the core sends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum CoreFrame {
    Hello {
        protocol: String,
        min: u32,
        max: u32,
    },
    Call {
        id: String,
        tool: String,
        args: Value,
        run_id: String,
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_call_id: Option<String>,
    },
    Query {
        req: u64,
        id: String,
    },
    /// Stops the call only if this executor is running it.
    Cancel {
        req: u64,
        id: String,
    },
    List {
        req: u64,
        run_id: String,
        call_ids: Vec<String>,
    },
}

impl CoreFrame {
    #[must_use]
    pub fn hello() -> Self {
        Self::Hello {
            protocol: PROTOCOL.to_owned(),
            min: VERSION,
            max: VERSION,
        }
    }
}

/// What the executor sends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ExecFrame {
    Welcome(Box<Welcome>),
    Refused {
        reason: RefusedReason,
        supported: [u32; 2],
        detail: String,
    },
    /// Exactly one per accepted call frame on its connection.
    Result {
        id: String,
        outcome: Outcome,
    },
    State {
        req: u64,
        id: String,
        state: State,
    },
    CancelAck {
        req: u64,
        id: String,
        found: bool,
    },
    Listed(Box<Listed>),
    Fatal {
        reason: FatalReason,
    },
    /// Sent by the launcher script, before any executor runs.
    LaunchFailed {
        code: u8,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    pub v: u32,
    pub instance: String,
    pub root: String,
    pub checkout: String,
    pub bid: String,
    pub ledger: LedgerInfo,
    pub gate: GateSummary,
    pub activation: Activation,
    pub guard: GuardInfo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerInfo {
    /// Diagnostic only; `None` when it cannot be read.
    pub id: Option<String>,
    pub damaged: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateStatus {
    Ok,
    Unreadable,
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateSummary {
    pub status: GateStatus,
    pub holder: Option<String>,
    pub holder_state: Option<StateSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Activation {
    Ok,
    Absent,
    Nonzero { code: u8 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardInfo {
    pub manifest: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusedReason {
    Version,
    GuardUnavailable,
    Layout,
    LedgerIo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FatalReason {
    Protocol,
    Panic,
    Io,
}

/// The one answer to a call frame.
///
/// `Rejected`, `Busy`, `Blocked` and `Superseded` are live refusals: this call did not run.
/// Nothing else is evidence of that.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Outcome {
    /// The tool returned. With `stopped == false` the result is usable but the call is not
    /// settled.
    Completed {
        result: WireResult,
        stopped: bool,
    },
    Cancelled {
        stopped: bool,
        cause: CancelCause,
    },
    Rejected {
        reason: RejectReason,
    },
    Busy,
    Blocked {
        holder: Option<String>,
        holder_state: Option<StateSummary>,
        reason: BlockedReason,
    },
    Superseded,
    /// A start record of this id exists; the call is not run again.
    Duplicate {
        state: StateSummary,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelCause {
    Requested,
    ExecLimit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    InvalidId,
    /// An id of the request is over its bound.
    InvalidRequest,
    /// The tool is not available in an environment.
    Tool,
    /// The operation of an available tool is not, such as a background shell job.
    Operation,
    /// The ledger could not record the call.
    LedgerIo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedReason {
    Held,
    GateUnreadable,
    GateMissing,
}

/// What the ledger says about a call. Only the first four are final.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum State {
    Finished {
        result: WireResult,
    },
    FinishedUnreadable,
    Interrupted,
    NotExecuted,
    Running,
    Stopping {
        result: Option<WireResult>,
    },
    ResultUnsettled {
        result: Option<WireResult>,
    },
    StopUnconfirmed,
    Unknown {
        reason: UnknownReason,
    },
    /// An observation only, never evidence that the call did not run.
    NoRecord,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownReason {
    InvalidId,
    Io,
    Oversize,
    Contradiction,
    /// The ledger directory could not be synced, so a `.stop` cannot be taken as final.
    Unsynced,
    StopUnreadable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateKind {
    Finished,
    FinishedUnreadable,
    Interrupted,
    NotExecuted,
    Running,
    Stopping,
    ResultUnsettled,
    StopUnconfirmed,
    Unknown,
    NoRecord,
}

impl StateKind {
    /// Whether a durable `.stop` backs this state.
    #[must_use]
    pub fn is_final(self) -> bool {
        matches!(
            self,
            Self::Finished | Self::FinishedUnreadable | Self::Interrupted | Self::NotExecuted
        )
    }
}

/// A state without its result, for answers that hold several.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateSummary {
    pub state: StateKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
}

impl State {
    #[must_use]
    pub fn summary(&self) -> StateSummary {
        let (state, is_error) = match self {
            Self::Finished { result } => (StateKind::Finished, Some(result.is_error)),
            Self::FinishedUnreadable => (StateKind::FinishedUnreadable, None),
            Self::Interrupted => (StateKind::Interrupted, None),
            Self::NotExecuted => (StateKind::NotExecuted, None),
            Self::Running => (StateKind::Running, None),
            Self::Stopping { .. } => (StateKind::Stopping, None),
            Self::ResultUnsettled { .. } => (StateKind::ResultUnsettled, None),
            Self::StopUnconfirmed => (StateKind::StopUnconfirmed, None),
            Self::Unknown { .. } => (StateKind::Unknown, None),
            Self::NoRecord => (StateKind::NoRecord, None),
        };
        StateSummary { state, is_error }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireImage {
    pub media_type: String,
    pub data_b64: String,
}

/// A tool result as it crosses the stream. Its content is untrusted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireResult {
    pub content: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<WireImage>,
    /// Only the continuation fields of `read`, the exit fields of `shell` and the path of
    /// an output artifact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
    /// Only for a call with a `parent_call_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whole_text: Option<String>,
}

impl WireResult {
    #[must_use]
    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            images: Vec::new(),
            detail: None,
            whole_text: None,
        }
    }
}

/// One entry of [`Listed`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListEntry {
    pub id: String,
    pub tool: String,
    pub call_id: String,
    pub parent_call_id: Option<String>,
    pub state: StateSummary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListedLedger {
    pub present: bool,
    pub id_ok: bool,
}

/// The answer to a list request. Entries carry state summaries, never results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listed {
    pub req: u64,
    pub entries: Vec<ListEntry>,
    /// Nothing was unreadable, orphaned, over a bound or left out.
    pub complete: bool,
    pub ledger: ListedLedger,
    pub gate: GateSummary,
    pub unreadable: u64,
    pub orphans: u64,
    pub oversize: u64,
    pub scan_errors: u64,
    pub truncated: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("the frame is longer than the limit")]
    TooLong,
    #[error("the stream ended inside a frame")]
    Unterminated,
    #[error("the frame is not a known frame")]
    Invalid(#[source] serde_json::Error),
    #[error("the stream failed")]
    Io(#[from] io::Error),
}

/// Refuses to grow beyond `limit` bytes.
struct Bounded {
    bytes: Vec<u8>,
    limit: usize,
    over: bool,
}

impl Write for Bounded {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > self.limit - self.bytes.len() {
            self.over = true;
            return Err(io::Error::other("frame limit"));
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Serialises `value` if that takes at most `limit` bytes.
///
/// # Errors
/// [`FrameError::TooLong`] above the limit.
pub fn to_bounded_json<T: Serialize>(value: &T, limit: usize) -> Result<Vec<u8>, FrameError> {
    let mut out = Bounded {
        bytes: Vec::new(),
        limit,
        over: false,
    };
    match serde_json::to_writer(&mut out, value) {
        Ok(()) => Ok(out.bytes),
        Err(_) if out.over => Err(FrameError::TooLong),
        Err(error) => Err(FrameError::Invalid(error)),
    }
}

/// One frame as a line, newline included.
///
/// # Errors
/// [`FrameError::TooLong`] when the line would be longer than [`MAX_FRAME`].
pub fn encode<T: Serialize>(frame: &T) -> Result<Vec<u8>, FrameError> {
    let mut line = to_bounded_json(frame, MAX_FRAME - 1)?;
    line.push(b'\n');
    Ok(line)
}

/// Parses one line without its newline.
///
/// # Errors
/// [`FrameError::Invalid`] for anything but a known frame of type `T`.
pub fn decode<T: for<'de> Deserialize<'de>>(line: &[u8]) -> Result<T, FrameError> {
    serde_json::from_slice(line).map_err(FrameError::Invalid)
}

/// Adds the next piece of a line, never allocating beyond `limit`. Returns how much of
/// `chunk` was taken and whether the newline was reached.
fn take_line(line: &mut Vec<u8>, chunk: &[u8], limit: usize) -> Result<(usize, bool), FrameError> {
    let newline = chunk.iter().position(|byte| *byte == b'\n');
    let part = &chunk[..newline.unwrap_or(chunk.len())];
    // The newline counts towards the limit.
    if part.len() >= limit - line.len() {
        return Err(FrameError::TooLong);
    }
    let needed = line.len() + part.len();
    if needed > line.capacity() {
        let capacity = needed.max(line.capacity().saturating_mul(2)).min(limit);
        line.reserve_exact(capacity - line.len());
    }
    line.extend_from_slice(part);
    Ok((
        part.len() + usize::from(newline.is_some()),
        newline.is_some(),
    ))
}

/// Reads one line of at most `limit` bytes. `None` at the end of the stream.
///
/// # Errors
/// The line is too long, the stream ends inside it, or reading fails.
pub fn read_line(reader: &mut impl BufRead, limit: usize) -> Result<Option<Vec<u8>>, FrameError> {
    let mut line = Vec::new();
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Err(FrameError::Unterminated)
            };
        }
        let (taken, done) = take_line(&mut line, chunk, limit)?;
        reader.consume(taken);
        if done {
            return Ok(Some(line));
        }
    }
}

/// Reads frames from an asynchronous stream; [`FrameReader::line`] is cancel-safe.
#[derive(Debug)]
pub struct FrameReader<R> {
    reader: R,
    line: Vec<u8>,
}

impl<R: AsyncBufRead + Unpin> FrameReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            line: Vec::new(),
        }
    }

    /// The next line without its newline; `None` at the end of the stream.
    ///
    /// # Errors
    /// The line is too long, the stream ends inside it, or reading fails.
    pub async fn line(&mut self) -> Result<Option<Vec<u8>>, FrameError> {
        loop {
            let chunk = self.reader.fill_buf().await?;
            if chunk.is_empty() {
                return if self.line.is_empty() {
                    Ok(None)
                } else {
                    Err(FrameError::Unterminated)
                };
            }
            let (taken, done) = take_line(&mut self.line, chunk, MAX_FRAME)?;
            self.reader.consume(taken);
            if done {
                return Ok(Some(std::mem::take(&mut self.line)));
            }
        }
    }
}
