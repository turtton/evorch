//! Versioned frames between the core and the SDK bridge (ADR 0048, decision 1).
//!
//! A frame is a 4-byte big-endian length and one UTF-8 JSON object. The bridge's
//! stdout carries frames and nothing else; a byte stream that is not a frame is a
//! protocol error, never diagnostic text to interpret. Mirrors
//! `sidecars/claude-agent-sdk/frames.mjs`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};

/// Raised whenever a frame changes: 2 = chunked tool results, `queue_input`, `input_consumed`,
/// `max_output_tokens` and `effort` in `start`; 3 = `session_id` and `resume` in `start`;
/// 4 = user input as an ordered block stream (`input_begin`, `input_chunk`, `input_end`) in
/// place of the text-only `turn` and `queue_input` frames; 5 = `input_observed`, what the CLI
/// replayed of a turn input that has an image; 6 = `system_snapshot` in `start`;
/// 7 = `input_observed` answers a queued input that has an image too, so a bridge of protocol 5 (it answers `input_consumed` alone) is refused. 9 = the billing, retry and model signals the host
/// stops on: overage fields in `rate_limit`, `api_retry`, and `model_usage` in `turn_result`.
/// 10 = `auxiliary` in `start` (a disposable session that answers one request, with no host tool)
/// and `structured_output` in `turn_result`. 13 = the sign-in mode: `login` in place of `start`,
/// `login_code` from the host, `login_url` and `login_done` from the bridge. 14 = `sdk_sha256` in
/// `hello`, `foreign_rejected` from the bridge and `release_batch` from the host (a tool batch
/// outside the host catalog that the CLI itself rejected, held until the host releases it). 15 = on
/// macOS the first host frame is `boundary` (the relay's loopback port, the canary port, the Unix
/// probe and the `security` stand-in) and `start` and `login` carry no `relay_socket` (ADR 0053 D3);
/// the bridge checks the boundary before it imports the SDK and sends `hello`. A bundle
/// built for another version is refused before anything is sent (no compatibility layer; ADR 0048, pre-v1).
pub const PROTOCOL_VERSION: u32 = 15;
/// Keep in sync with `MAX_FRAME_BYTES` in `frames.mjs`.
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Keep in sync with `MAX_CHUNK_BYTES` in `result-stream.mjs`: the data of one chunk.
pub const MAX_CHUNK_BYTES: usize = 1024 * 1024;
/// The JSON-escaped size one chunk may reach. Control characters escape to six bytes, so
/// a chunk within [`MAX_CHUNK_BYTES`] could still outgrow a frame; the chunker cuts on
/// whichever limit comes first. Well below [`MAX_FRAME_BYTES`], which leaves the envelope.
const MAX_CHUNK_ESCAPED_BYTES: usize = 3 * 1024 * 1024;
/// Keep in sync with `MAX_RESULT_BYTES` in `result-stream.mjs`: the text and image
/// data of one block stream (a tool result or a user input). The host's own tools stay
/// far below it (an image is at most 5,242,880 bytes as base64); a stream above it is
/// refused, never trimmed.
pub const MAX_RESULT_BYTES: usize = 32 * 1024 * 1024;
/// Keep in sync with `MAX_RESULT_BLOCKS` in `result-stream.mjs`.
pub const MAX_RESULT_BLOCKS: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("a block stream of {bytes} bytes in {blocks} blocks exceeds the bridge limits")]
    StreamTooLarge { bytes: usize, blocks: usize },
    #[error("invalid block stream: {0}")]
    InvalidStream(String),
    #[error("bridge frame length {0} is outside 1..={MAX_FRAME_BYTES}")]
    BadLength(u32),
    #[error("bridge pipe ended inside a frame")]
    Truncated,
    #[error("bridge frame is not a known frame")]
    Malformed(#[source] serde_json::Error),
    #[error("bridge pipe failed: {0}")]
    Io(#[from] std::io::Error),
}

/// One content block: text or a base64 image. A tool result carries these in the MCP
/// shape the bridge hands back to the SDK; a user input carries them, in order, into the
/// SDK's user message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolContent {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

/// The declared shape of one block of a block stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlockHead {
    #[serde(rename = "type")]
    pub kind: &'static str,
    #[serde(rename = "mimeType", skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// Bytes of the block's text or base64 data.
    pub length: usize,
}

/// What one block of a user input comes to: its kind, MIME type, the bytes of its data (an
/// image's are the decoded bytes, not the base64 text) and, for an image, their SHA-256. The
/// same shape describes a block as the host sent it, as the bridge handed it to the SDK and as
/// the CLI replayed it, so the three can be compared without carrying the images back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockSummary {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    pub bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// A host tool as the SDK sees it: `mcp__evorch__<name>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CliLaunch {
    pub path: String,
    pub library_path: String,
}

/// How the Claude Code child authenticates. A closed set of two: a launch is exactly one.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthStart {
    /// The dummy credential of the offline loopback mock (it travels in the child's environment).
    OfflineDummy,
    /// A dedicated profile's credential store at `dir` in the sandbox. No token is carried by
    /// this frame; the child reads the store itself.
    Profile {
        dir: String,
        /// The device and inode (decimal) of the credential store the host checked: the bridge
        /// refuses to start the CLI when what is mounted at `dir` is another object.
        dev: String,
        ino: String,
    },
}

/// What the service said about the credential the CLI will send, as the CLI recorded it from
/// its own `GET /api/oauth/profile` of this launch. The bridge reports it only when that
/// record was written after the bridge started.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AccountProof {
    pub account_uuid: String,
    pub organization_uuid: String,
    /// `None` when the service did not say.
    #[serde(default)]
    pub has_extra_usage_enabled: Option<bool>,
    #[serde(default)]
    pub billing_type: Option<String>,
    pub fetched_at_ms: u64,
}

/// What the CLI reports about the signed-in account: its own strings, bounded by the bridge.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct AccountReport {
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub organization: Option<String>,
    #[serde(default, rename = "subscriptionType")]
    pub subscription_type: Option<String>,
    #[serde(default, rename = "tokenSource")]
    pub token_source: Option<String>,
    #[serde(default, rename = "apiKeySource")]
    pub api_key_source: Option<String>,
    #[serde(default, rename = "apiProvider")]
    pub api_provider: Option<String>,
}

/// The sign-in mode's `login` frame: what a `start` carries of the launch, without a model, a
/// prompt, a catalog or a session. `auth` is the staging store the CLI writes its credential into.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LoginFrame {
    pub protocol: u32,
    pub cli: CliLaunch,
    pub auth: AuthStart,
    pub cwd: String,
    pub config_dir: String,
    pub home: String,
    pub tmp_dir: String,
    /// The relay socket inside the namespace (Linux); absent on macOS, whose relay is the
    /// loopback port of the `boundary` frame.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_socket: Option<String>,
}

/// The first host frame on macOS (ADR 0053 D3): what the bridge's self-check needs of this launch,
/// sent before `hello`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BoundaryFrame {
    pub protocol: u32,
    /// The host's relay listener on `127.0.0.1`, the one loopback port the profile allows.
    pub proxy_port: u16,
    /// A port on which the host listens on `127.0.0.1` for this check alone: a connection to it
    /// must be refused by the profile.
    pub canary_port: u16,
    /// A Unix socket outside the boundary on which the host listens: refused by the profile too.
    pub unix_probe: String,
    /// The bundle's `security` stand-in; its directory is the CLI's whole `PATH`.
    pub standin: String,
}

/// The pasted authorization code on its way to the CLI. It is a credential for one exchange: it is
/// never shown by `Debug`, so no log, error or test failure of a frame can carry it.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct LoginCodeText(String);

impl LoginCodeText {
    pub fn new(code: String) -> Self {
        Self(code)
    }
}

impl std::fmt::Debug for LoginCodeText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LoginCodeText(<redacted>)")
    }
}

/// How the sign-in CLI ended. The bridge reads the CLI's output to choose; none of it is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginOutcome {
    SignedIn,
    /// The service did not accept the code.
    Rejected,
    Network,
    CliFailed,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StartFrame {
    pub protocol: u32,
    pub model: String,
    pub system_prompt: String,
    pub catalog: Vec<CatalogTool>,
    pub mcp_timeout_ms: u64,
    /// The CLI's output cap for this session (`CLAUDE_CODE_MAX_OUTPUT_TOKENS`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    /// The SDK's `effort` option: low, medium, high, xhigh or max.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The SDK session this run owns: created under this ID, or resumed from the
    /// transcript copy that holds it.
    pub session_id: String,
    pub resume: bool,
    /// Whether a resumed session keeps the system prompt and tool catalog saved in its own
    /// transcript (`true`, the SDK's default). `false` hands the CLI this start's prompt and
    /// catalog instead (the SDK's `snapshot: false`), which is how a resume carries a changed
    /// tool catalog. Only a resume may say `false`: a new session has nothing saved.
    pub system_snapshot: bool,
    pub cli: CliLaunch,
    pub auth: AuthStart,
    pub cwd: String,
    pub config_dir: String,
    pub home: String,
    pub tmp_dir: String,
    /// As in [`LoginFrame::relay_socket`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_socket: Option<String>,
    /// Set for a disposable auxiliary session (title, routing, escalation review): it answers
    /// one request, serves no host tool and is never resumed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auxiliary: Option<AuxiliaryStart>,
}

/// What an auxiliary session is for. With an `output_schema` it is the structured-output
/// session of an escalation review (the CLI's own `StructuredOutput` tool, no retry); without
/// one it gives a single plain answer.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AuxiliaryStart {
    pub output_schema: Option<Value>,
    /// The web-search session (ADR 0048 §4): the CLI's own `WebSearch` is the one built-in tool it
    /// offers. Never with an `output_schema`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub search: bool,
    /// The SDK session this one is a fork of (`/btw`, ADR 0048 §1): it resumes that session's
    /// transcript copy under a session ID of its own, answers one question and offers the host's
    /// catalog without ever answering a call of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fork_of: Option<String>,
}

/// What an input stream is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    /// The user-side input that starts a turn.
    Turn,
    /// User-side input for the turn that is already running (it is waiting for tool
    /// results). The bridge queues it with the SDK's `next` priority, so the Claude Code
    /// process attaches it to its next inference, after the results.
    Queue,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostFrame {
    /// macOS only, and only as the first frame.
    Boundary(Box<BoundaryFrame>),
    Start(Box<StartFrame>),
    /// A user input is a bounded stream of ordered text and image blocks (`input_begin`,
    /// chunks, `input_end`), because one input can be larger than one frame. See
    /// [`input_frames`]. Nothing reaches the SDK before the end.
    InputBegin {
        input: InputKind,
        id: String,
        blocks: Vec<BlockHead>,
    },
    InputChunk {
        id: String,
        block: usize,
        /// Bytes of this block that precede `data`: a chunk that is missing, repeated or
        /// out of order does not start where the bridge expects it.
        offset: usize,
        data: String,
    },
    InputEnd {
        id: String,
    },
    /// A host tool result is a bounded stream (`tool_result_begin`, chunks, `tool_result_end`),
    /// because one result can be larger than one frame. See [`tool_result_frames`].
    ToolResultBegin {
        call_id: String,
        is_error: bool,
        blocks: Vec<BlockHead>,
    },
    ToolResultChunk {
        call_id: String,
        block: usize,
        /// Bytes of this block that precede `data`.
        offset: usize,
        data: String,
    },
    ToolResultEnd {
        call_id: String,
    },
    /// The sign-in mode (in place of `start`): the bridge runs the CLI's own login over the
    /// staging store and relays its URL and the pasted code.
    Login(Box<LoginFrame>),
    /// The code the person pasted (`<code>#<state>`), for the CLI's stdin. At most once, and only
    /// after `login_url`.
    LoginCode {
        code: LoginCodeText,
    },
    /// The host's release of the tool batch the CLI rejected (`foreign_rejected`): the one message
    /// the bridge answers with the CLI's next request. It names the held batch.
    ReleaseBatch {
        message_id: String,
    },
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Isolation {
    pub interfaces: Vec<String>,
    pub direct: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct McpServerStatus {
    pub name: String,
    pub status: String,
    #[serde(default)]
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BridgeFrame {
    Hello {
        protocol: u32,
        bridge: String,
        node: String,
        sdk: String,
        claude_code: String,
        /// SHA-256 of the `sdk.mjs` the bridge imported (the host judges the pin by it).
        #[serde(default)]
        sdk_sha256: String,
        isolation: Isolation,
    },
    Ready {
        ready_ms: u64,
        cli_pid: Option<u32>,
        /// The MCP tool timeout the SDK was configured with.
        mcp_timeout_ms: u64,
        mcp_servers: Vec<McpServerStatus>,
        /// The account the CLI is signed in as, from its local state.
        #[serde(default)]
        account: AccountReport,
        /// The model ids the CLI offers (bounded; ids only, never display text).
        #[serde(default)]
        models: Vec<String>,
        /// The effort data of each model row (bounded; ids and levels only), as the bridge copied
        /// it from the CLI's model list. Parsed by `efforts::EffortReport` so that a field of
        /// another shape costs the frame nothing.
        #[serde(default)]
        model_efforts: Option<Value>,
        /// The service's own answer for the credential, when the CLI obtained one.
        #[serde(default)]
        proof: Option<AccountProof>,
    },
    SessionInit {
        session_id: String,
        model: String,
        tools: Vec<String>,
        mcp_servers: Vec<Value>,
    },
    StreamEvent {
        turn_id: Option<String>,
        event: Value,
    },
    /// One finished inference step: the unit the host records as one assistant
    /// message (`Completed(ToolUse)` for a tool batch).
    Completed {
        turn_id: Option<String>,
        message_id: String,
        stop_reason: Option<String>,
        content: Vec<Value>,
        usage: Value,
    },
    /// The SDK took a queued [`InputKind::Queue`] input into an inference: the
    /// Claude Code process echoed it when it folded it into its next request.
    InputConsumed {
        input_id: String,
    },
    /// The CLI replayed a user input with an image (its message `uuid`): what the bridge handed to the SDK
    /// (`sent`) and what the CLI recorded of it (`replayed`), block by block. This is the only
    /// observation of a conversion the CLI makes; nothing is inferred from sizes.
    InputObserved {
        input_id: String,
        uuid: String,
        sent: Vec<BlockSummary>,
        replayed: Vec<BlockSummary>,
    },
    /// A tool batch whose calls are all outside the host catalog, which the CLI itself rejected
    /// (no MCP request, no tool run): the CLI's own rejection result of each call. The bridge holds
    /// the CLI until the host answers with [`HostFrame::ReleaseBatch`].
    ForeignRejected {
        turn_id: Option<String>,
        message_id: String,
        calls: Vec<RejectedCall>,
    },
    /// An MCP call the SDK is now blocked on until its tool result stream ends.
    ToolCall {
        turn_id: Option<String>,
        call_id: String,
        name: String,
        input: Value,
    },
    TurnResult {
        turn_id: Option<String>,
        subtype: String,
        is_error: bool,
        #[serde(default)]
        num_turns: Option<u64>,
        #[serde(default)]
        duration_ms: Option<u64>,
        #[serde(default)]
        usage: Value,
        /// The HTTP status the CLI saw when the turn failed (429, 401, ...).
        #[serde(default)]
        api_error_status: Option<u16>,
        /// The CLI's own short message for a failed turn.
        #[serde(default)]
        error_text: Option<String>,
        /// Every model the turn called, with its counts; `None` when the result carries none.
        #[serde(default)]
        model_usage: Option<Vec<ModelUsageSeen>>,
        /// What the CLI validated against the session's output schema (an auxiliary review).
        #[serde(default)]
        structured_output: Option<Value>,
    },
    /// The plan window the CLI reports (5h/7d). Observation only: it carries no
    /// request outcome.
    RateLimit {
        #[serde(default)]
        status: Option<String>,
        /// Unix seconds at which the window resets.
        #[serde(default)]
        resets_at: Option<f64>,
        #[serde(default)]
        rate_limit_type: Option<String>,
        #[serde(default)]
        utilization: Option<f64>,
        /// The overage (paid overflow) fields as the CLI reported them: `None` is "not
        /// reported", which is not "off".
        #[serde(default)]
        is_using_overage: Option<bool>,
        #[serde(default)]
        overage_in_use: Option<bool>,
        #[serde(default)]
        overage_enabled: Option<bool>,
        /// `allowed`, `allowed_warning`, `rejected`, or `other` for a word outside those.
        #[serde(default)]
        overage_status: Option<String>,
    },
    /// What the CLI's `WebSearch` found (a search session only): the query and the title and URL of
    /// each hit. Nothing else of the result is passed on.
    SearchResult {
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        hits: Vec<SearchHit>,
    },
    /// The CLI will send an API request again. Numbers only.
    ApiRetry {
        #[serde(default)]
        attempt: Option<u64>,
        #[serde(default)]
        max_retries: Option<u64>,
        #[serde(default)]
        error_status: Option<u64>,
    },
    /// The authorization URL of the sign-in, already checked by the bridge against the closed rule
    /// (the official page, the official client, the fixed redirect).
    LoginUrl {
        url: String,
    },
    /// The sign-in CLI ended: one closed code, never its text. The bridge exits after it.
    LoginDone {
        outcome: LoginOutcome,
    },
    Rejected {
        turn_id: Option<String>,
        reason: String,
    },
    /// The bridge killed the Claude Code child and is exiting.
    Fatal {
        code: String,
        message: String,
        #[serde(default)]
        detail: Option<Value>,
    },
    Bye,
}

/// One call of a rejected batch and the result the CLI gave it, as the bridge observed them.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RejectedCall {
    pub call_id: String,
    pub name: String,
    pub input: Value,
    /// The CLI's rejection text, verbatim.
    pub content: String,
    pub is_error: bool,
}

/// One hit of a web search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
}

/// One model of a turn's `modelUsage`. A count the SDK did not report is `None`, never 0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsageSeen {
    pub model: String,
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    pub cache_creation_input_tokens: Option<u64>,
}

fn data(part: &ToolContent) -> &str {
    match part {
        ToolContent::Text { text } => text,
        ToolContent::Image { data, .. } => data,
    }
}

/// The bytes `c` takes inside a JSON string, as `serde_json` writes it.
const fn escaped_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// Where the next chunk of `rest` ends: on a character boundary, within both
/// [`MAX_CHUNK_BYTES`] of data and [`MAX_CHUNK_ESCAPED_BYTES`] once escaped.
fn chunk_end(rest: &str) -> usize {
    let (mut raw, mut escaped) = (0, 0);
    for (at, c) in rest.char_indices() {
        let (r, e) = (c.len_utf8(), escaped_len(c));
        if raw + r > MAX_CHUNK_BYTES || escaped + e > MAX_CHUNK_ESCAPED_BYTES {
            return at;
        }
        raw += r;
        escaped += e;
    }
    rest.len()
}

/// One chunk of a block: where it starts in the block, and its data.
struct Piece {
    block: usize,
    offset: usize,
    data: String,
}

/// Whether `content` can be carried as one block stream: 1..=[`MAX_RESULT_BLOCKS`] blocks,
/// at most [`MAX_RESULT_BYTES`], every image with data and a MIME type. Nothing is copied, so
/// the host can refuse an input before anything is started or sent.
///
/// # Errors
/// [`ProtocolError::InvalidStream`] naming the first fault, or
/// [`ProtocolError::StreamTooLarge`].
pub fn check_content(content: &[ToolContent]) -> Result<(), ProtocolError> {
    let bytes: usize = content.iter().map(|part| data(part).len()).sum();
    if content.len() > MAX_RESULT_BLOCKS || bytes > MAX_RESULT_BYTES {
        return Err(ProtocolError::StreamTooLarge {
            bytes,
            blocks: content.len(),
        });
    }
    if content.is_empty() {
        return Err(ProtocolError::InvalidStream("it has no block".to_owned()));
    }
    for (block, part) in content.iter().enumerate() {
        if let ToolContent::Image { data, mime_type } = part
            && (data.is_empty() || mime_type.is_empty())
        {
            return Err(ProtocolError::InvalidStream(format!(
                "image block {block} needs data and a MIME type"
            )));
        }
    }
    Ok(())
}

/// [`check_content`], and every image decodes as the format its MIME type declares (see
/// [`check_image`]). This is the check of what the user sent. A tool's result is the host's own output and is carried as it
/// is, so it is not held to it.
///
/// # Errors
/// [`check_content`]'s, or [`ProtocolError::InvalidStream`] naming the first image that is not
/// a supported image.
pub fn check_user_input(content: &[ToolContent]) -> Result<(), ProtocolError> {
    check_content(content)?;
    for (block, part) in content.iter().enumerate() {
        if let ToolContent::Image { data, mime_type } = part {
            check_image(block, data, mime_type)?;
        }
    }
    Ok(())
}

/// The longest side of an image the host decodes to check it, as the host's own tools accept.
/// Keep in sync with `MAX_IMAGE_SIDE` in `tools::image`.
const MAX_CHECKED_IMAGE_SIDE: u32 = 8000;
/// The most memory a checking decode may take: an 8000 x 8000 image of 4 bytes a pixel.
const MAX_CHECKED_IMAGE_ALLOC: u64 = 256 * 1024 * 1024;

/// The format a MIME type the API takes names. The format is the declared one; it is never
/// guessed from the data.
fn image_format(mime_type: &str) -> Option<image::ImageFormat> {
    Some(match mime_type {
        "image/png" => image::ImageFormat::Png,
        "image/jpeg" => image::ImageFormat::Jpeg,
        "image/gif" => image::ImageFormat::Gif,
        "image/webp" => image::ImageFormat::WebP,
        _ => return None,
    })
}

/// An image block is something the API takes as one: the MIME type is exactly one of PNG,
/// JPEG, GIF or WebP, the data is base64, and the bytes decode as that format within
/// [`MAX_CHECKED_IMAGE_SIDE`] and [`MAX_CHECKED_IMAGE_ALLOC`]. An image that is over those
/// limits is not decoded: its header (the format's own parse, with the size) is checked
/// instead, so the limits the host accepts images under are unchanged. The bytes sent are never
/// changed. What the CLI or the API refuses after this check is out of its reach, and comes
/// after the tool results the CLI waits for were released; the check exists so that an image
/// the host can tell is broken never does.
fn check_image(block: usize, data: &str, mime_type: &str) -> Result<(), ProtocolError> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use image::{ImageError, ImageReader};
    use std::io::Cursor;
    let invalid = |why: String| {
        Err(ProtocolError::InvalidStream(format!(
            "image block {block} {why}"
        )))
    };
    let Some(format) = image_format(mime_type) else {
        return invalid(format!(
            "has MIME type {mime_type:?}, which is not one of image/png, image/jpeg, image/gif, image/webp"
        ));
    };
    let Ok(bytes) = STANDARD.decode(data) else {
        return invalid("is not valid base64 data".to_owned());
    };
    let mut reader = ImageReader::with_format(Cursor::new(&bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_CHECKED_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_CHECKED_IMAGE_SIDE);
    limits.max_alloc = Some(MAX_CHECKED_IMAGE_ALLOC);
    reader.limits(limits);
    match reader.decode() {
        Ok(_) => Ok(()),
        Err(ImageError::Limits(_)) => ImageReader::with_format(Cursor::new(&bytes), format)
            .into_dimensions()
            .map(drop)
            .or_else(|error| invalid(format!("is not a valid {mime_type} image: {error}"))),
        Err(error) => invalid(format!("is not a valid {mime_type} image: {error}")),
    }
}

/// The [`BlockSummary`] of each block of `content`, as the host hands it over. Mirrors
/// `summarize` in the bridge: the same numbers from the same bytes.
///
/// # Errors
/// An image whose data is not standard base64.
pub fn summarize(content: &[ToolContent]) -> Result<Vec<BlockSummary>, ProtocolError> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    content
        .iter()
        .enumerate()
        .map(|(block, part)| match part {
            ToolContent::Text { text } => Ok(BlockSummary {
                kind: "text".to_owned(),
                mime_type: None,
                bytes: text.len(),
                sha256: None,
            }),
            ToolContent::Image { data, mime_type } => {
                let bytes = STANDARD.decode(data).map_err(|_| {
                    ProtocolError::InvalidStream(format!(
                        "image block {block} is not valid base64 data"
                    ))
                })?;
                Ok(BlockSummary {
                    kind: "image".to_owned(),
                    mime_type: Some(mime_type.clone()),
                    bytes: bytes.len(),
                    sha256: Some(sha256_hex(&bytes)),
                })
            }
        })
        .collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The declared heads and the ordered chunks of `content`. Content, order, MIME types
/// are kept exactly; nothing is shortened.
fn split_blocks(content: &[ToolContent]) -> Result<(Vec<BlockHead>, Vec<Piece>), ProtocolError> {
    check_content(content)?;
    let mut heads = Vec::with_capacity(content.len());
    let mut chunks = Vec::new();
    for (block, part) in content.iter().enumerate() {
        heads.push(BlockHead {
            kind: match part {
                ToolContent::Text { .. } => "text",
                ToolContent::Image { .. } => "image",
            },
            mime_type: match part {
                ToolContent::Text { .. } => None,
                ToolContent::Image { mime_type, .. } => Some(mime_type.clone()),
            },
            length: data(part).len(),
        });
        let mut rest = data(part);
        let mut offset = 0;
        while !rest.is_empty() {
            let (head, tail) = rest.split_at(chunk_end(rest));
            chunks.push(Piece {
                block,
                offset,
                data: head.to_owned(),
            });
            offset += head.len();
            rest = tail;
        }
    }
    Ok((heads, chunks))
}

/// The frames that carry one host tool result: its declared blocks, then the data of
/// each block in chunks of at most [`MAX_CHUNK_BYTES`] (text is cut on character
/// boundaries), then the end. Content, order, MIME types and `is_error` are kept
/// exactly; nothing is shortened.
///
/// # Errors
/// The result is empty, above [`MAX_RESULT_BYTES`] or [`MAX_RESULT_BLOCKS`], or has an
/// image without data or MIME type.
pub fn tool_result_frames(
    call_id: &str,
    content: &[ToolContent],
    is_error: bool,
) -> Result<Vec<HostFrame>, ProtocolError> {
    let (blocks, chunks) = split_blocks(content)?;
    let mut frames = vec![HostFrame::ToolResultBegin {
        call_id: call_id.to_owned(),
        is_error,
        blocks,
    }];
    frames.extend(chunks.into_iter().map(|piece| HostFrame::ToolResultChunk {
        call_id: call_id.to_owned(),
        block: piece.block,
        offset: piece.offset,
        data: piece.data,
    }));
    frames.push(HostFrame::ToolResultEnd {
        call_id: call_id.to_owned(),
    });
    Ok(frames)
}

/// The frames that carry one user input: its declared blocks, then the data of each
/// block in chunks (text is cut on character boundaries), then the end. Order, content
/// and MIME types are kept exactly; nothing is shortened.
///
/// # Errors
/// The input is empty, above [`MAX_RESULT_BYTES`] or [`MAX_RESULT_BLOCKS`], has an image
/// without data or MIME type, or is a queued input with no text and no image.
pub fn input_frames(
    kind: InputKind,
    id: &str,
    content: &[ToolContent],
) -> Result<Vec<HostFrame>, ProtocolError> {
    if id.is_empty() {
        return Err(ProtocolError::InvalidStream("it has no id".to_owned()));
    }
    check_user_input(content)?;
    let (blocks, chunks) = split_blocks(content)?;
    let mut frames = vec![HostFrame::InputBegin {
        input: kind,
        id: id.to_owned(),
        blocks,
    }];
    frames.extend(chunks.into_iter().map(|piece| HostFrame::InputChunk {
        id: id.to_owned(),
        block: piece.block,
        offset: piece.offset,
        data: piece.data,
    }));
    frames.push(HostFrame::InputEnd { id: id.to_owned() });
    validate_stream(&frames)?;
    Ok(frames)
}

enum Part<'a> {
    Begin(&'a [BlockHead]),
    Chunk(usize, usize, &'a str),
    End,
}

/// The stream a block-stream frame belongs to: which kind, its id and its part.
fn stream_part(frame: &HostFrame) -> Option<(u8, &str, Part<'_>)> {
    Some(match frame {
        HostFrame::ToolResultBegin {
            call_id, blocks, ..
        } => (0, call_id, Part::Begin(blocks)),
        HostFrame::ToolResultChunk {
            call_id,
            block,
            offset,
            data,
        } => (0, call_id, Part::Chunk(*block, *offset, data)),
        HostFrame::ToolResultEnd { call_id } => (0, call_id, Part::End),
        HostFrame::InputBegin { id, blocks, .. } => (1, id, Part::Begin(blocks)),
        HostFrame::InputChunk {
            id,
            block,
            offset,
            data,
        } => (1, id, Part::Chunk(*block, *offset, data)),
        HostFrame::InputEnd { id } => (1, id, Part::End),
        _ => return None,
    })
}

/// Checks that `frames` are exactly one complete block stream, the way the bridge will
/// receive it: a begin that declares 1..=[`MAX_RESULT_BLOCKS`] blocks and at most
/// [`MAX_RESULT_BYTES`], the chunks of each block in order and meeting the declared
/// length exactly, then one end and nothing after it. A missing or repeated chunk, a
/// chunk of another block or stream, a stream that stops before its end and a begin
/// that is not first are refused here, so nothing of a broken stream is ever written.
///
/// # Errors
/// [`ProtocolError::InvalidStream`] naming the first fault, or
/// [`ProtocolError::StreamTooLarge`].
pub fn validate_stream(frames: &[HostFrame]) -> Result<(), ProtocolError> {
    let bad = |reason: String| Err(ProtocolError::InvalidStream(reason));
    let mut frames = frames.iter().map(|frame| (frame, stream_part(frame)));
    let Some((first, Some((kind, id, Part::Begin(heads))))) = frames.next() else {
        return bad("it does not start with a begin frame".to_owned());
    };
    if id.is_empty() {
        return bad("it has no id".to_owned());
    }
    let total: usize = heads.iter().map(|head| head.length).sum();
    if heads.len() > MAX_RESULT_BLOCKS || total > MAX_RESULT_BYTES {
        return Err(ProtocolError::StreamTooLarge {
            bytes: total,
            blocks: heads.len(),
        });
    }
    if heads.is_empty() {
        return bad("it declares no block".to_owned());
    }
    for (index, head) in heads.iter().enumerate() {
        match head.kind {
            "text" => {}
            "image"
                if head.length > 0 && head.mime_type.as_ref().is_some_and(|m| !m.is_empty()) => {}
            other => {
                return bad(format!(
                    "block {index} ({other}) is not a text or a valid image"
                ));
            }
        }
    }
    if let HostFrame::InputBegin {
        input: InputKind::Queue,
        ..
    } = first
        && heads
            .iter()
            .all(|head| head.kind == "text" && head.length == 0)
    {
        return bad("a queued input has no text and no image".to_owned());
    }
    let mut received = vec![0usize; heads.len()];
    let mut ended = false;
    for (_, part) in frames {
        if ended {
            return bad("a frame follows the end".to_owned());
        }
        let Some((frame_kind, frame_id, part)) = part else {
            return bad("a frame that is not part of the stream".to_owned());
        };
        if frame_kind != kind || frame_id != id {
            return bad(format!("a frame of stream {frame_id} inside stream {id}"));
        }
        match part {
            Part::Begin(_) => return bad("the begin frame is repeated".to_owned()),
            Part::Chunk(block, offset, data) => {
                let current = received
                    .iter()
                    .zip(heads)
                    .position(|(got, head)| *got < head.length);
                if current != Some(block) {
                    return bad(format!(
                        "a chunk for block {block}, expected {}",
                        current.map_or_else(|| "none".to_owned(), |c| c.to_string())
                    ));
                }
                if offset != received[block] {
                    return bad(format!(
                        "a chunk of block {block} starts at byte {offset}, expected {}",
                        received[block]
                    ));
                }
                if data.is_empty() || data.len() > MAX_CHUNK_BYTES {
                    return bad(format!(
                        "a chunk of {} bytes is outside 1..={MAX_CHUNK_BYTES}",
                        data.len()
                    ));
                }
                received[block] += data.len();
                if received[block] > heads[block].length {
                    return bad(format!(
                        "block {block} is longer than its declared {} bytes",
                        heads[block].length
                    ));
                }
            }
            Part::End => {
                if let Some(short) = received
                    .iter()
                    .zip(heads)
                    .position(|(got, head)| *got < head.length)
                {
                    return bad(format!("it ends before block {short} is complete"));
                }
                ended = true;
            }
        }
    }
    if ended {
        Ok(())
    } else {
        bad("it stops before its end frame".to_owned())
    }
}

/// Validates `frames` as one block stream and encodes all of them. Either every frame
/// fits and the whole stream is returned, or nothing is.
///
/// # Errors
/// The stream is not a complete, in-order block stream within the limits, or a frame
/// does not fit [`MAX_FRAME_BYTES`].
pub fn encode_stream(frames: &[HostFrame]) -> Result<Vec<u8>, ProtocolError> {
    validate_stream(frames)?;
    let mut bytes = Vec::new();
    for frame in frames {
        bytes.extend(encode(frame)?);
    }
    Ok(bytes)
}

pub fn encode(frame: &HostFrame) -> Result<Vec<u8>, ProtocolError> {
    let body = serde_json::to_vec(frame).map_err(ProtocolError::Malformed)?;
    if body.is_empty() || body.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::BadLength(
            body.len().try_into().unwrap_or(u32::MAX),
        ));
    }
    let mut bytes = Vec::with_capacity(4 + body.len());
    bytes.extend_from_slice(&(body.len() as u32).to_be_bytes());
    bytes.extend_from_slice(&body);
    Ok(bytes)
}

/// Reads whole frames. The length is validated before any allocation.
pub struct FrameReader<R> {
    input: R,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub const fn new(input: R) -> Self {
        Self { input }
    }

    /// `Ok(None)` is a clean end between frames.
    ///
    /// # Errors
    /// An invalid length, truncation, a frame that is not a known frame, or an I/O error.
    pub async fn read(&mut self) -> Result<Option<BridgeFrame>, ProtocolError> {
        let mut head = [0u8; 4];
        let mut filled = 0;
        while filled < head.len() {
            let read = self.input.read(&mut head[filled..]).await?;
            if read == 0 {
                return if filled == 0 {
                    Ok(None)
                } else {
                    Err(ProtocolError::Truncated)
                };
            }
            filled += read;
        }
        let length = u32::from_be_bytes(head);
        if length == 0 || length as usize > MAX_FRAME_BYTES {
            return Err(ProtocolError::BadLength(length));
        }
        let mut body = vec![0u8; length as usize];
        self.input.read_exact(&mut body).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::UnexpectedEof {
                ProtocolError::Truncated
            } else {
                ProtocolError::Io(error)
            }
        })?;
        serde_json::from_slice(&body)
            .map(Some)
            .map_err(ProtocolError::Malformed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_ends_of_the_pipe_speak_the_same_protocol_version() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../sidecars/claude-agent-sdk/frames.mjs");
        let text = std::fs::read_to_string(&path).unwrap();
        let declared = text
            .lines()
            .find_map(|line| line.strip_prefix("export const PROTOCOL_VERSION = "))
            .and_then(|rest| rest.trim_end_matches(';').parse::<u32>().ok())
            .expect("frames.mjs declares PROTOCOL_VERSION");
        assert_eq!(declared, PROTOCOL_VERSION);
    }

    fn raw(json: &str) -> Vec<u8> {
        let mut bytes = (json.len() as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(json.as_bytes());
        bytes
    }

    // Given: the sign-in frames of both directions
    // When: the host frames are encoded and the bridge frames are read
    // Then: the wire shapes are the ones the bridge expects and answers, the four endings are
    //       the closed set, and the pasted code is on the wire but never in a `Debug` rendering
    #[tokio::test]
    async fn the_sign_in_frames_have_the_wire_shapes_of_the_bridge() {
        let login = HostFrame::Login(Box::new(LoginFrame {
            protocol: PROTOCOL_VERSION,
            cli: CliLaunch {
                path: "/cli".into(),
                library_path: "/lib".into(),
            },
            auth: AuthStart::Profile {
                dir: "/session/auth".into(),
                dev: "1".into(),
                ino: "2".into(),
            },
            cwd: "/work".into(),
            config_dir: "/session/config".into(),
            home: "/home/sdk".into(),
            tmp_dir: "/tmp".into(),
            relay_socket: Some("/run/evorch/egress.sock".into()),
        }));
        let json: Value = serde_json::to_value(&login).unwrap();
        assert_eq!(json["type"], "login");
        assert_eq!(json["auth"]["kind"], "profile");
        assert!(json.get("model").is_none() && json.get("catalog").is_none());

        let code = HostFrame::LoginCode {
            code: LoginCodeText::new("sentinel-code#state".into()),
        };
        assert_eq!(
            serde_json::to_value(&code).unwrap(),
            serde_json::json!({"type": "login_code", "code": "sentinel-code#state"})
        );
        assert!(!format!("{code:?}").contains("sentinel"), "{code:?}");

        let frames = read_all(
            [
                raw(r#"{"type":"login_url","url":"https://claude.com/cai/oauth/authorize?state=s"}"#),
                raw(r#"{"type":"login_done","outcome":"signed_in"}"#),
                raw(r#"{"type":"login_done","outcome":"rejected"}"#),
                raw(r#"{"type":"login_done","outcome":"network"}"#),
                raw(r#"{"type":"login_done","outcome":"cli_failed"}"#),
            ]
            .concat(),
        )
        .await
        .unwrap();
        assert!(matches!(&frames[0], BridgeFrame::LoginUrl { url } if url.contains("state=s")));
        let outcomes: Vec<LoginOutcome> = frames[1..]
            .iter()
            .map(|frame| match frame {
                BridgeFrame::LoginDone { outcome } => *outcome,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            outcomes,
            [
                LoginOutcome::SignedIn,
                LoginOutcome::Rejected,
                LoginOutcome::Network,
                LoginOutcome::CliFailed
            ]
        );
        assert!(
            read_all(raw(
                r#"{"type":"login_done","outcome":"free text from the CLI"}"#
            ))
            .await
            .is_err(),
            "an ending outside the closed set is not a frame"
        );
    }

    async fn read_all(bytes: Vec<u8>) -> Result<Vec<BridgeFrame>, ProtocolError> {
        let mut reader = FrameReader::new(std::io::Cursor::new(bytes));
        let mut frames = Vec::new();
        while let Some(frame) = reader.read().await? {
            frames.push(frame);
        }
        Ok(frames)
    }

    #[tokio::test]
    async fn bridge_frames_decode_in_sequence() {
        let mut bytes = raw(
            r#"{"type":"ready","ready_ms":5,"cli_pid":3,"mcp_timeout_ms":100000000,"mcp_servers":[{"name":"evorch","status":"connected","tools":["a"]}]}"#,
        );
        bytes.extend(raw(r#"{"type":"tool_call","turn_id":"t","call_id":"toolu_1","name":"mcp__evorch__a","input":{"x":1}}"#));
        bytes.extend(raw(r#"{"type":"bye"}"#));
        let frames = read_all(bytes).await.unwrap();
        assert!(matches!(&frames[0], BridgeFrame::Ready { ready_ms: 5, .. }));
        assert!(
            matches!(&frames[1], BridgeFrame::ToolCall { call_id, .. } if call_id == "toolu_1")
        );
        assert_eq!(frames[2], BridgeFrame::Bye);
    }

    #[tokio::test]
    async fn text_on_the_pipe_is_a_length_error_not_a_frame() {
        let error = read_all(b"Warning: noisy stdout\n".to_vec())
            .await
            .unwrap_err();
        assert!(matches!(error, ProtocolError::BadLength(_)), "{error}");
        assert!(matches!(
            read_all(vec![0, 0, 0, 0]).await.unwrap_err(),
            ProtocolError::BadLength(0)
        ));
        let oversized = ((MAX_FRAME_BYTES + 1) as u32).to_be_bytes().to_vec();
        assert!(matches!(
            read_all(oversized).await.unwrap_err(),
            ProtocolError::BadLength(_)
        ));
    }

    #[tokio::test]
    async fn truncation_and_unknown_frames_are_errors() {
        let mut truncated = raw(r#"{"type":"bye"}"#);
        truncated.pop();
        assert!(matches!(
            read_all(truncated).await.unwrap_err(),
            ProtocolError::Truncated
        ));
        assert!(matches!(
            read_all(vec![0, 0]).await.unwrap_err(),
            ProtocolError::Truncated
        ));
        assert!(matches!(
            read_all(raw(r#"{"type":"something_new"}"#))
                .await
                .unwrap_err(),
            ProtocolError::Malformed(_)
        ));
        assert!(matches!(
            read_all(raw("[1]")).await.unwrap_err(),
            ProtocolError::Malformed(_)
        ));
    }

    #[test]
    fn host_frames_encode_with_the_node_side_shape() {
        let frames =
            tool_result_frames("toolu_1", &[ToolContent::Text { text: "no".into() }], true)
                .unwrap();
        assert_eq!(frames.len(), 3);
        let value: Value = serde_json::from_slice(&encode(&frames[0]).unwrap()[4..]).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"type":"tool_result_begin","call_id":"toolu_1","is_error":true,"blocks":[{"type":"text","length":2}]})
        );
        let value: Value = serde_json::from_slice(&encode(&frames[1]).unwrap()[4..]).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"type":"tool_result_chunk","call_id":"toolu_1","block":0,"offset":0,"data":"no"})
        );
        let bytes = encode(&frames[2]).unwrap();
        let length = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
        assert_eq!(length, bytes.len() - 4);
        let value: Value = serde_json::from_slice(&bytes[4..]).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"type":"tool_result_end","call_id":"toolu_1"})
        );
        let shutdown: Value =
            serde_json::from_slice(&encode(&HostFrame::Shutdown).unwrap()[4..]).unwrap();
        assert_eq!(shutdown, serde_json::json!({"type":"shutdown"}));
    }

    /// The largest image the host's tools accept, as base64, is above one frame.
    #[test]
    fn a_result_above_one_frame_travels_in_bounded_chunks_and_keeps_its_content() {
        let picture = "A".repeat(5_242_880);
        let text = "é".repeat(1_500_000);
        let content = vec![
            ToolContent::Text { text: text.clone() },
            ToolContent::Image {
                data: picture.clone(),
                mime_type: "image/png".into(),
            },
        ];
        let frames = tool_result_frames("toolu_9", &content, false).unwrap();
        let mut texts = String::new();
        let mut images = String::new();
        for frame in &frames {
            let bytes = encode(frame).expect("every frame fits MAX_FRAME_BYTES");
            assert!(bytes.len() - 4 <= MAX_FRAME_BYTES);
            if let HostFrame::ToolResultChunk { block, data, .. } = frame {
                assert!(data.len() <= MAX_CHUNK_BYTES);
                if *block == 0 {
                    texts.push_str(data)
                } else {
                    images.push_str(data)
                }
            }
        }
        assert_eq!(
            texts, text,
            "text is cut on character boundaries and kept whole"
        );
        assert_eq!(images, picture);
        let HostFrame::ToolResultBegin {
            call_id, blocks, ..
        } = &frames[0]
        else {
            panic!("begins first")
        };
        assert_eq!(call_id, "toolu_9");
        assert_eq!(blocks[1].mime_type.as_deref(), Some("image/png"));
        assert_eq!(blocks[1].length, 5_242_880);
        assert!(matches!(
            frames.last(),
            Some(HostFrame::ToolResultEnd { .. })
        ));
    }

    #[test]
    fn a_result_beyond_the_bridge_limits_is_refused_not_trimmed() {
        let big = ToolContent::Text {
            text: "x".repeat(MAX_RESULT_BYTES + 1),
        };
        assert!(matches!(
            tool_result_frames("c", &[big], false),
            Err(ProtocolError::StreamTooLarge { .. })
        ));
        assert!(tool_result_frames("c", &[], false).is_err());
    }

    // ---- user input as a block stream -------------------------------------------------

    fn json(frame: &HostFrame) -> Value {
        serde_json::from_slice(&encode(frame).unwrap()[4..]).unwrap()
    }

    /// Concatenates the chunks of every block of an input stream, checking that each
    /// frame fits [`MAX_FRAME_BYTES`] and each chunk [`MAX_CHUNK_BYTES`].
    /// A real PNG of exactly `len` bytes: the 1x1 image with an ancillary chunk of padding
    /// before its end, which a decoder skips. For inputs that must be as large as a real photo.
    fn padded_png(len: usize) -> Vec<u8> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let mut png = STANDARD.decode(PNG).unwrap();
        let end = png.split_off(png.len() - 12);
        let kind = *b"ruSt";
        let body = vec![0xA5u8; len - png.len() - end.len() - 12];
        let mut crc = 0xFFFF_FFFFu32;
        for byte in kind.iter().chain(&body) {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        png.extend_from_slice(&(body.len() as u32).to_be_bytes());
        png.extend_from_slice(&kind);
        png.extend_from_slice(&body);
        png.extend_from_slice(&(!crc).to_be_bytes());
        png.extend_from_slice(&end);
        assert_eq!(png.len(), len);
        png
    }

    fn reassemble(frames: &[HostFrame], blocks: usize) -> Vec<String> {
        let mut out = vec![String::new(); blocks];
        for frame in frames {
            let bytes = encode(frame).expect("every frame fits MAX_FRAME_BYTES");
            assert!(bytes.len() - 4 <= MAX_FRAME_BYTES);
            if let HostFrame::InputChunk { block, data, .. } = frame {
                assert!(data.len() <= MAX_CHUNK_BYTES);
                out[*block].push_str(data);
            }
        }
        out
    }

    #[test]
    fn an_input_is_declared_then_streamed_in_the_node_side_shape() {
        let content = [
            ToolContent::Text {
                text: "見て".into(),
            },
            ToolContent::Image {
                data: PNG.into(),
                mime_type: "image/png".into(),
            },
        ];
        let frames = input_frames(InputKind::Queue, "q1", &content).unwrap();
        assert_eq!(frames.len(), 4);
        assert_eq!(
            json(&frames[0]),
            serde_json::json!({"type":"input_begin","input":"queue","id":"q1","blocks":[
                {"type":"text","length":6},
                {"type":"image","mimeType":"image/png","length":PNG.len()},
            ]})
        );
        assert_eq!(
            json(&frames[1]),
            serde_json::json!({"type":"input_chunk","id":"q1","block":0,"offset":0,"data":"見て"})
        );
        assert_eq!(
            json(&frames[2]),
            serde_json::json!({"type":"input_chunk","id":"q1","block":1,"offset":0,"data":PNG})
        );
        assert_eq!(
            json(&frames[3]),
            serde_json::json!({"type":"input_end","id":"q1"})
        );
        let turn = input_frames(InputKind::Turn, "t1", &content[..1]).unwrap();
        assert_eq!(json(&turn[0])["input"], "turn");
    }

    /// An input of 5,242,880 base64 bytes and 5 MB of text is above one frame (4 MiB).
    #[test]
    fn an_image_and_text_above_one_frame_cross_it_in_order_and_unchanged() {
        let picture = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            padded_png(3_932_160),
        );
        let text = format!("é{}", "😀日本語".repeat(500_000));
        assert!(text.len() > MAX_FRAME_BYTES && picture.len() > MAX_FRAME_BYTES);
        let content = [
            ToolContent::Text {
                text: "先頭".into(),
            },
            ToolContent::Image {
                data: picture.clone(),
                mime_type: "image/png".into(),
            },
            ToolContent::Text { text: text.clone() },
        ];
        let frames = input_frames(InputKind::Turn, "t9", &content).unwrap();
        let [first, image, long] = &reassemble(&frames, 3)[..] else {
            panic!("three blocks")
        };
        assert_eq!(first, "先頭");
        assert_eq!(image, &picture);
        assert_eq!(
            long, &text,
            "UTF-8 is cut on character boundaries and kept whole"
        );
        let HostFrame::InputBegin { blocks, .. } = &frames[0] else {
            panic!("begins first")
        };
        assert_eq!(blocks[1].mime_type.as_deref(), Some("image/png"));
        assert_eq!(blocks[2].length, text.len());
        let order: Vec<usize> = frames
            .iter()
            .filter_map(|frame| match frame {
                HostFrame::InputChunk { block, .. } => Some(*block),
                _ => None,
            })
            .collect();
        assert!(order.is_sorted(), "blocks are streamed in their order");
        assert!(matches!(frames.last(), Some(HostFrame::InputEnd { .. })));
        encode_stream(&frames).expect("a whole stream encodes");
    }

    /// A character that straddles the chunk limit moves whole into the next chunk.
    #[test]
    fn a_character_on_the_chunk_boundary_is_never_split() {
        let text = format!("a{}", "😀".repeat(MAX_CHUNK_BYTES / 4 + 8));
        let frames = input_frames(
            InputKind::Turn,
            "t1",
            &[ToolContent::Text { text: text.clone() }],
        )
        .unwrap();
        let chunks: Vec<&String> = frames
            .iter()
            .filter_map(|frame| match frame {
                HostFrame::InputChunk { data, .. } => Some(data),
                _ => None,
            })
            .collect();
        assert!(chunks.len() >= 2);
        assert_eq!(
            chunks[0].len(),
            MAX_CHUNK_BYTES - 3,
            "the straddling emoji moved on"
        );
        assert_eq!(chunks.iter().map(|c| c.as_str()).collect::<String>(), text);
    }

    /// Control characters escape to six bytes each: the chunk limit must hold for the
    /// encoded frame, not only for the data.
    #[test]
    fn escaped_text_still_fits_every_frame() {
        let text = "\u{1}\u{2}\"é".repeat(600_000);
        let frames = input_frames(
            InputKind::Queue,
            "q1",
            &[ToolContent::Text { text: text.clone() }],
        )
        .unwrap();
        assert_eq!(reassemble(&frames, 1)[0], text);
        encode_stream(&frames).expect("no frame outgrows MAX_FRAME_BYTES");
    }

    fn valid_stream() -> Vec<HostFrame> {
        let content = [
            ToolContent::Text {
                text: "a".repeat(MAX_CHUNK_BYTES + 10),
            },
            ToolContent::Image {
                data: base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    padded_png(MAX_CHUNK_BYTES * 3 / 2),
                ),
                mime_type: "image/png".into(),
            },
        ];
        let frames = input_frames(InputKind::Turn, "t1", &content).unwrap();
        assert_eq!(frames.len(), 1 + 2 + 2 + 1);
        frames
    }

    fn assert_refused_before_any_byte(frames: &[HostFrame], why: &str) {
        let error = encode_stream(frames).expect_err(why);
        assert!(
            matches!(error, ProtocolError::InvalidStream(_)),
            "{why}: {error}"
        );
    }

    #[test]
    fn a_broken_stream_is_refused_before_a_byte_is_encoded_for_sending() {
        let frames = valid_stream();
        encode_stream(&frames).expect("the control stream is fine");

        let mut missing = frames.clone();
        missing.remove(2);
        assert_refused_before_any_byte(&missing, "a chunk is missing");

        let mut duplicated = frames.clone();
        duplicated.insert(3, frames[2].clone());
        assert_refused_before_any_byte(&duplicated, "a chunk is repeated");

        let mut reordered = frames.clone();
        reordered.swap(1, 2);
        assert_refused_before_any_byte(&reordered, "chunks of a block are swapped");
        let mut across = frames.clone();
        across.swap(2, 3);
        assert_refused_before_any_byte(&across, "blocks are interleaved out of order");

        let mut gap = frames.clone();
        gap.remove(3);
        assert_refused_before_any_byte(&gap, "the first chunk of a block is missing");
        let mut again = frames.clone();
        again.insert(4, frames[3].clone());
        assert_refused_before_any_byte(&again, "a chunk is repeated inside a block");
        let mut turned = frames.clone();
        turned.swap(3, 4);
        assert_refused_before_any_byte(&turned, "two chunks of one block are swapped");

        let mut no_end = frames.clone();
        no_end.pop();
        assert_refused_before_any_byte(&no_end, "the stream stops before its end (EOF)");
        let mut cut_short = frames.clone();
        cut_short.truncate(3);
        assert_refused_before_any_byte(&cut_short, "the stream stops inside a block (EOF)");
        assert_refused_before_any_byte(&frames[..1], "only a begin");
        assert_refused_before_any_byte(&[], "nothing at all");

        let mut early_end = frames.clone();
        early_end.remove(5);
        early_end.insert(3, HostFrame::InputEnd { id: "t1".into() });
        assert_refused_before_any_byte(&early_end, "an end before the data is whole");

        let mut after_end = frames.clone();
        after_end.push(frames[1].clone());
        assert_refused_before_any_byte(&after_end, "a chunk after the end");

        let mut begin_twice = frames.clone();
        begin_twice.insert(1, frames[0].clone());
        assert_refused_before_any_byte(&begin_twice, "a second begin");

        let mut headless = frames.clone();
        headless.remove(0);
        assert_refused_before_any_byte(&headless, "no begin");

        let mut stranger = frames.clone();
        stranger[2] = HostFrame::InputChunk {
            id: "other".into(),
            block: 0,
            offset: 0,
            data: "a".repeat(MAX_CHUNK_BYTES),
        };
        assert_refused_before_any_byte(&stranger, "a chunk of another stream");

        let mut other_kind = frames.clone();
        other_kind[2] = HostFrame::ToolResultChunk {
            call_id: "t1".into(),
            block: 0,
            offset: 0,
            data: "a".repeat(MAX_CHUNK_BYTES),
        };
        assert_refused_before_any_byte(&other_kind, "a tool-result chunk in an input stream");

        let mut long = frames.clone();
        long[1] = HostFrame::InputChunk {
            id: "t1".into(),
            block: 0,
            offset: 0,
            data: "a".repeat(MAX_CHUNK_BYTES),
        };
        long[2] = HostFrame::InputChunk {
            id: "t1".into(),
            block: 0,
            offset: MAX_CHUNK_BYTES,
            data: "a".repeat(11),
        };
        assert_refused_before_any_byte(&long, "a block longer than it declared");

        let mut empty = frames;
        empty[1] = HostFrame::InputChunk {
            id: "t1".into(),
            block: 0,
            offset: 0,
            data: String::new(),
        };
        assert_refused_before_any_byte(&empty, "a chunk without data");
    }

    #[test]
    fn an_input_over_the_limits_or_without_content_is_refused_not_trimmed() {
        let text = |n: usize| ToolContent::Text {
            text: "x".repeat(n),
        };
        assert!(matches!(
            input_frames(InputKind::Turn, "t", &[text(MAX_RESULT_BYTES + 1)]),
            Err(ProtocolError::StreamTooLarge { .. })
        ));
        let many: Vec<ToolContent> = (0..=MAX_RESULT_BLOCKS).map(|_| text(1)).collect();
        assert!(matches!(
            input_frames(InputKind::Turn, "t", &many),
            Err(ProtocolError::StreamTooLarge { .. })
        ));
        let at_the_limit = [text(MAX_RESULT_BYTES)];
        assert!(input_frames(InputKind::Turn, "t", &at_the_limit).is_ok());
        for refused in [
            input_frames(InputKind::Turn, "t", &[]),
            input_frames(InputKind::Turn, "", &[text(1)]),
            input_frames(InputKind::Queue, "q", &[text(0)]),
            input_frames(
                InputKind::Turn,
                "t",
                &[ToolContent::Image {
                    data: String::new(),
                    mime_type: "image/png".into(),
                }],
            ),
            input_frames(
                InputKind::Turn,
                "t",
                &[ToolContent::Image {
                    data: "QQ==".into(),
                    mime_type: String::new(),
                }],
            ),
        ] {
            assert!(
                matches!(refused, Err(ProtocolError::InvalidStream(_))),
                "{refused:?}"
            );
        }
        assert!(
            input_frames(InputKind::Turn, "t", &[text(0)]).is_ok(),
            "an empty turn text is still a turn"
        );
    }

    #[test]
    fn a_tool_result_stream_is_checked_the_same_way() {
        let content = [ToolContent::Text {
            text: "z".repeat(MAX_CHUNK_BYTES + 1),
        }];
        let frames = tool_result_frames("c", &content, false).unwrap();
        encode_stream(&frames).expect("whole");
        let mut missing = frames.clone();
        missing.remove(1);
        assert_refused_before_any_byte(&missing, "a result chunk is missing");
        let mut no_end = frames;
        no_end.pop();
        assert_refused_before_any_byte(&no_end, "a result stream stops early");
    }

    /// A 1x1 PNG.
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

    #[test]
    fn a_summary_counts_the_decoded_bytes_of_an_image_and_hashes_them() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use sha2::{Digest, Sha256};
        let bytes = STANDARD.decode(PNG).unwrap();
        let summary = summarize(&[
            ToolContent::Text {
                text: "héllo".into(),
            },
            ToolContent::Image {
                data: PNG.into(),
                mime_type: "image/png".into(),
            },
        ])
        .unwrap();
        assert_eq!(summary[0].kind, "text");
        assert_eq!(
            summary[0].bytes,
            "héllo".len(),
            "UTF-8 bytes, not characters"
        );
        assert_eq!(summary[0].sha256, None);
        assert_eq!(summary[1].mime_type.as_deref(), Some("image/png"));
        assert_eq!(summary[1].bytes, bytes.len());
        assert_ne!(summary[1].bytes, PNG.len(), "not the base64 text");
        assert_eq!(
            summary[1].sha256.as_deref(),
            Some(format!("{:x}", Sha256::digest(&bytes)).as_str())
        );
        let invalid = summarize(&[ToolContent::Image {
            data: "not base64!".into(),
            mime_type: "image/png".into(),
        }]);
        assert!(matches!(invalid, Err(ProtocolError::InvalidStream(_))));
    }

    #[test]
    fn content_is_checked_without_building_its_frames() {
        assert!(
            check_content(&[ToolContent::Text {
                text: String::new()
            }])
            .is_ok()
        );
        assert!(matches!(
            check_content(&[]),
            Err(ProtocolError::InvalidStream(_))
        ));
        let many = vec![ToolContent::Text { text: "a".into() }; MAX_RESULT_BLOCKS + 1];
        assert!(matches!(
            check_content(&many),
            Err(ProtocolError::StreamTooLarge { .. })
        ));
        assert!(matches!(
            check_content(&[ToolContent::Image {
                data: String::new(),
                mime_type: "image/png".into(),
            }]),
            Err(ProtocolError::InvalidStream(_))
        ));
    }

    /// A real image of `format`, as the encoder of the `image` crate writes it.
    fn real_image(format: image::ImageFormat, width: u32, height: u32) -> Vec<u8> {
        let pixels = image::RgbImage::from_fn(width, height, |x, y| {
            image::Rgb([(x * 37 % 256) as u8, (y * 91 % 256) as u8, 128])
        });
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(pixels)
            .write_to(&mut out, format)
            .unwrap();
        out.into_inner()
    }

    /// What the check of 2a84b51c did: a supported MIME type and the first bytes of that type.
    fn signature_says(bytes: &[u8], mime: &str) -> bool {
        match mime {
            "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            "image/jpeg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
            "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
            "image/webp" => bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
            _ => false,
        }
    }

    #[test]
    fn what_the_user_sent_must_decode_as_the_declared_image_format_and_a_tool_result_is_carried_as_is()
     {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use image::ImageFormat::{Gif, Jpeg, Png, WebP};
        let image = |data: &str, mime: &str| ToolContent::Image {
            data: data.into(),
            mime_type: mime.into(),
        };
        let encoded = |bytes: &[u8]| STANDARD.encode(bytes);
        let formats = [
            (Png, "image/png"),
            (Jpeg, "image/jpeg"),
            (Gif, "image/gif"),
            (WebP, "image/webp"),
        ];
        for (format, mime) in formats {
            let data = encoded(&real_image(format, 17, 9));
            assert!(check_user_input(&[image(&data, mime)]).is_ok(), "{mime}");
            assert!(
                input_frames(InputKind::Turn, "t", &[image(&data, mime)]).is_ok(),
                "{mime}"
            );
        }
        assert!(check_user_input(&[image(PNG, "image/png")]).is_ok());

        // What the signature check let through and decoding refuses: the signature alone, and
        // a header that is right over a body that is cut off.
        let png = real_image(Png, 16, 16);
        let jpeg = real_image(Jpeg, 16, 16);
        let gif = real_image(Gif, 16, 16);
        let webp = real_image(WebP, 16, 16);
        let broken: [(&str, Vec<u8>, &str); 8] = [
            ("signature only", b"\x89PNG\r\n\x1a\n".to_vec(), "image/png"),
            ("header, cut body", png[..40].to_vec(), "image/png"),
            (
                "signature only",
                b"\xFF\xD8\xFF\xE0\x00\x10JFIF\x00".to_vec(),
                "image/jpeg",
            ),
            ("header, cut body", jpeg[..24].to_vec(), "image/jpeg"),
            (
                "signature only",
                b"GIF89a\x01\x00\x01\x00".to_vec(),
                "image/gif",
            ),
            ("header, cut body", gif[..14].to_vec(), "image/gif"),
            (
                "signature only",
                b"RIFF\x00\x00\x00\x00WEBPVP8 ".to_vec(),
                "image/webp",
            ),
            ("header, cut body", webp[..20].to_vec(), "image/webp"),
        ];
        for (what, bytes, mime) in broken {
            assert!(
                signature_says(&bytes, mime),
                "{what} {mime}: the old check passes it"
            );
            let data = encoded(&bytes);
            let refused = check_user_input(&[image(&data, mime)]);
            let Err(ProtocolError::InvalidStream(reason)) = &refused else {
                panic!("{what} {mime}: {refused:?}");
            };
            assert!(
                reason.contains(&format!("is not a valid {mime} image")),
                "{what} {mime}: {reason}"
            );
            assert!(
                input_frames(InputKind::Queue, "q", &[image(&data, mime)]).is_err(),
                "no frame of it is built: {what} {mime}"
            );
        }

        // What is not the declared format, whatever the data is.
        let text = encoded(b"this is not an image at all");
        let cases = [
            (text.as_str(), "image/png", "is not a valid image/png image"),
            (PNG, "image/jpeg", "is not a valid image/jpeg image"),
            (PNG, "image/webp", "is not a valid image/webp image"),
            ("AA", "image/png", "not valid base64"),
            ("AAAA", "image/png", "is not a valid image/png image"),
            (PNG, " ", "which is not one of"),
            (PNG, "  \n", "which is not one of"),
            (PNG, "image/png ", "which is not one of"),
            (PNG, "image/PNG", "which is not one of"),
            (PNG, "image/bmp", "which is not one of"),
            (PNG, "text/plain", "which is not one of"),
            ("not base64!", "image/png", "not valid base64"),
        ];
        for (data, mime, why) in cases {
            let refused = check_user_input(&[image(data, mime)]);
            let Err(ProtocolError::InvalidStream(reason)) = &refused else {
                panic!("{mime:?} {data:.12}: {refused:?}");
            };
            assert!(reason.contains(why), "{mime:?}: {reason}");
        }

        // An image over the side the host decodes is checked by its header alone: its limits
        // are as they were, and what it carries after the header is not looked at.
        let wide = real_image(Png, MAX_CHECKED_IMAGE_SIDE + 1, 1);
        assert!(check_user_input(&[image(&encoded(&wide), "image/png")]).is_ok());
        assert!(
            check_user_input(&[image(&encoded(&wide[..wide.len() - 20]), "image/png")]).is_ok()
        );
        assert!(
            check_user_input(&[image(&encoded(b"\x89PNG\r\n\x1a\n"), "image/png")]).is_err(),
            "no header, nothing to pass"
        );

        // The host's own tool output is not judged here: it is carried as it was produced.
        assert!(check_content(&[image(&text, "image/bmp")]).is_ok());
        assert!(tool_result_frames("c", &[image(&text, "image/bmp")], false).is_ok());
    }

    #[tokio::test]
    async fn the_replay_of_an_input_decodes_with_both_summaries() {
        let frames = read_all(raw(
            r#"{"type":"input_observed","input_id":"t1","uuid":"u-1","sent":[{"type":"text","bytes":3},{"type":"image","mimeType":"image/png","bytes":70,"sha256":"aa"}],"replayed":[{"type":"text","bytes":3},{"type":"image","mimeType":"image/jpeg","bytes":9,"sha256":"bb"}]}"#,
        ))
        .await
        .unwrap();
        let BridgeFrame::InputObserved {
            input_id,
            uuid,
            sent,
            replayed,
        } = &frames[0]
        else {
            panic!("expected input_observed: {frames:?}")
        };
        assert_eq!((input_id.as_str(), uuid.as_str()), ("t1", "u-1"));
        assert_eq!(sent[1].mime_type.as_deref(), Some("image/png"));
        assert_eq!(replayed[1].mime_type.as_deref(), Some("image/jpeg"));
        assert_eq!(replayed[1].bytes, 9);
        assert_eq!(replayed[0].mime_type, None);
    }
}
