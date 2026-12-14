//! Record-only `CursorToolObservation` diagnostics for one Cursor `Run`.
//!
//! Nothing here changes what the provider returns or sends: every read is lenient
//! (an unreadable diagnostic-only field skips the observation, never the response),
//! nothing is executed or retried, and without an event bus no scan or hash is done.
//! Detail carries only a fixed kind, the locally requested model, a safe tool name,
//! and a byte length / SHA-256 prefix of the observed bytes. Arguments, text, paths,
//! commands, error strings and Cursor IDs are never recorded.
use super::wire;
use crate::{ChatRequest, ContentBlock};
use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event, EventBus, event::diagnostic_codes};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, sync::Arc};
use tokio::sync::oneshot;

/// `ToolCall` oneof tags of a notice (agent.proto `ToolCall`), kept to a small fixed set.
const NOTICE_TOOLS: &[(u32, &str)] = &[
    (1, "shell"),
    (3, "delete"),
    (4, "glob"),
    (5, "grep"),
    (8, "read"),
    (12, "edit"),
    (13, "ls"),
    (18, "web_search"),
    (19, "task"),
    (24, "fetch"),
];
/// `ToolCall.mcp_tool_call`, whose inner name is plain only when evorch advertised it.
const NOTICE_MCP: u32 = 15;
/// `ExecServerMessage` oneof tags (agent.proto), kept to a small fixed set.
const EXEC_TOOLS: &[(u32, &str)] = &[
    (2, "shell"),
    (3, "write"),
    (4, "delete"),
    (5, "grep"),
    (7, "read"),
    (8, "ls"),
    (14, "shell"),
    (20, "fetch"),
    (28, "subagent"),
];
/// `ExecServerMessage` fields that are not the oneof: id, exec_id, span_context.
const EXEC_ENVELOPE_FIELDS: &[u32] = &[1, 15, 19];
const MAX_LABEL: usize = 128;
const MAX_IDENT: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    McpNameMismatch,
    UnsupportedNativeExec,
    NotificationWithoutExec,
    SerializedCallInText,
}
impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::McpNameMismatch => "mcp_name_mismatch",
            Self::UnsupportedNativeExec => "unsupported_native_exec",
            Self::NotificationWithoutExec => "notification_without_exec",
            Self::SerializedCallInText => "serialized_call_in_text",
        }
    }
}

#[derive(Clone)]
struct Fingerprint {
    len: usize,
    sha256: String,
}
impl Fingerprint {
    fn of(bytes: &[u8]) -> Self {
        let digest = Sha256::digest(bytes);
        Self {
            len: bytes.len(),
            sha256: digest[..8].iter().map(|b| format!("{b:02x}")).collect(),
        }
    }
}

pub(super) struct Finding {
    kind: Kind,
    tool: String,
    fingerprint: Option<Fingerprint>,
}

struct Rejection {
    finding: Finding,
    receipt: Option<oneshot::Receiver<()>>,
}

/// A tool-call start/complete notice, grouped by envelope call ID or tool-call ID.
struct Notice {
    envelope: String,
    tool_call_id: String,
    tool: String,
    payload: Option<Fingerprint>,
}

struct Sink {
    bus: Arc<EventBus>,
    run_id: Option<String>,
    model: String,
    secrets: Vec<String>,
    advertised: Vec<String>,
}
impl Sink {
    /// A plain label only when it is short, single-line text that is not a known credential.
    fn label(&self, value: &str) -> String {
        let unsafe_text = value.is_empty()
            || value.len() > MAX_LABEL
            || value.chars().any(|c| c.is_control() || c.is_whitespace())
            || self
                .secrets
                .iter()
                .any(|secret| !secret.is_empty() && value.contains(secret));
        if unsafe_text {
            "redacted".into()
        } else {
            value.into()
        }
    }
    fn emit(&self, finding: Finding, model_calls: usize) {
        let mut detail = format!(
            "kind={} provider=cursor model={} tool={}",
            finding.kind.as_str(),
            self.label(&self.model),
            self.label(&finding.tool),
        );
        if let Some(fingerprint) = finding.fingerprint {
            detail.push_str(&format!(
                " len={} sha256={}",
                fingerprint.len, fingerprint.sha256
            ));
        }
        if model_calls > 0 {
            detail.push_str(&format!(" observed_model_calls_lower_bound={model_calls}"));
        }
        self.bus.emit(Event::new(DiagnosticEvent {
            source: "providers.cursor".into(),
            severity: DiagnosticSeverity::Warning,
            code: diagnostic_codes::CURSOR_TOOL_OBSERVATION.into(),
            detail,
            run_id: self.run_id.clone(),
            thread_id: None,
            call_id: None,
        }));
    }
}

/// Per-`Run` state; inert (`sink == None`) without an event bus.
#[derive(Default)]
pub(super) struct ToolObservation {
    sink: Option<Sink>,
    /// Distinct non-empty model-call IDs seen in interaction updates (never emitted).
    model_calls: HashSet<String>,
    notices: Vec<Notice>,
    /// Tool-call IDs of execution requests evorch received.
    exec_ids: HashSet<String>,
    /// Received execution requests whose tool-call ID could not be read.
    exec_unidentified: usize,
    /// Rejections in receive order. Native throws need a writer receipt to count.
    rejections: Vec<Rejection>,
}

impl ToolObservation {
    pub(super) fn new(
        bus: Option<Arc<EventBus>>,
        request: &ChatRequest,
        credentials: &super::super::CursorTokenBundle,
    ) -> Self {
        let Some(bus) = bus else {
            return Self::default();
        };
        Self {
            model_calls: HashSet::new(),
            notices: Vec::new(),
            exec_ids: HashSet::new(),
            exec_unidentified: 0,
            rejections: Vec::new(),
            sink: Some(Sink {
                bus,
                run_id: request
                    .observation
                    .as_ref()
                    .map(|observation| observation.run_id.clone()),
                model: request.model.clone(),
                secrets: [
                    Some(&credentials.access_token),
                    Some(&credentials.refresh_token),
                    credentials.api_key.as_ref(),
                ]
                .into_iter()
                .flatten()
                .cloned()
                .collect(),
                advertised: request.tools.iter().map(|tool| tool.name.clone()).collect(),
            }),
        }
    }

    /// Observe interaction update `number` (2 start, 3 complete, 7 partial, 15 delta).
    pub(super) fn interaction(&mut self, number: u32, data: &[u8]) {
        if self.sink.is_none() {
            return;
        }
        // `model_call_id` is field 4 of a partial update and field 3 of the others.
        let id_field = if number == 7 { 4 } else { 3 };
        if let Some(id) = text(Some(data), id_field).filter(|id| !id.is_empty()) {
            self.model_calls.insert(id);
        }
        if matches!(number, 2 | 3) {
            self.notice(data);
        }
    }

    fn notice(&mut self, data: &[u8]) {
        let Some(sink) = self.sink.as_ref() else {
            return;
        };
        let envelope = text(Some(data), 1).unwrap_or_default();
        let call = nested(Some(data), 2);
        let mcp = nested(nested(call, NOTICE_MCP), 1);
        let tool_call_id = text(mcp, 3)
            .filter(|id| !id.is_empty())
            .or_else(|| text(call, 57).filter(|id| !id.is_empty()))
            .unwrap_or_default();
        let tool = call
            .and_then(|call| wire::fields(call).ok())
            .and_then(|fields| {
                fields.into_iter().filter(|f| f.wire == 2).find_map(|f| {
                    if f.number == NOTICE_MCP {
                        let name = text(mcp, 5)
                            .filter(|name| !name.is_empty())
                            .or_else(|| text(mcp, 1))
                            .unwrap_or_default();
                        let known = sink.advertised.contains(&name);
                        return Some(if known {
                            sink.label(&name)
                        } else {
                            "mcp".into()
                        });
                    }
                    NOTICE_TOOLS
                        .iter()
                        .find(|(tag, _)| *tag == f.number)
                        .map(|(_, name)| (*name).to_owned())
                })
            })
            .unwrap_or_else(|| "unknown".into());
        let payload = call.filter(|call| !call.is_empty()).map(Fingerprint::of);
        let found = self.notices.iter_mut().find(|notice| {
            if envelope.is_empty() && tool_call_id.is_empty() {
                notice.envelope.is_empty() && notice.tool_call_id.is_empty()
            } else {
                (!envelope.is_empty() && notice.envelope == envelope)
                    || (!tool_call_id.is_empty() && notice.tool_call_id == tool_call_id)
            }
        });
        match found {
            Some(notice) => {
                if notice.envelope.is_empty() {
                    notice.envelope = envelope;
                }
                if notice.tool_call_id.is_empty() {
                    notice.tool_call_id = tool_call_id;
                }
                if notice.tool == "unknown" {
                    notice.tool = tool;
                }
                if notice.payload.is_none() {
                    notice.payload = payload;
                }
            }
            None => self.notices.push(Notice {
                envelope,
                tool_call_id,
                tool,
                payload,
            }),
        }
    }

    /// An MCP execution request (not a permission probe) was received.
    pub(super) fn mcp_request(&mut self, tool_call_id: &str) {
        if self.sink.is_some() {
            self.received(tool_call_id.to_owned());
        }
    }

    /// An MCP request named a tool evorch did not advertise (`name` is the effective name).
    /// It still counts as a received execution request unless it is a permission probe.
    pub(super) fn mcp_name_mismatch(&mut self, name: &str, args: &[u8]) {
        if self.sink.is_some() {
            if wire::integer(args, 7).ok().flatten() != Some(1) {
                self.received(text(Some(args), 3).unwrap_or_default());
            }
            self.rejections.push(Rejection {
                finding: Finding {
                    kind: Kind::McpNameMismatch,
                    tool: "unknown".into(),
                    fingerprint: Some(Fingerprint::of(name.as_bytes())),
                },
                receipt: None,
            });
        }
    }

    /// A native exec reached the unsupported branch: count it as received and prepare
    /// the finding, confirmed only if the throw is acknowledged.
    pub(super) fn native_received(&mut self, message: &[u8]) -> Option<Finding> {
        self.sink.as_ref()?;
        let oneof = wire::fields(message).ok().and_then(|fields| {
            fields
                .into_iter()
                .find(|f| f.wire == 2 && !EXEC_ENVELOPE_FIELDS.contains(&f.number))
        });
        let tool_call_id = oneof.as_ref().and_then(|field| match field.number {
            7 => text(Some(field.data), 2),
            2 | 14 => text(Some(field.data), 4),
            _ => None,
        });
        self.received(tool_call_id.unwrap_or_default());
        Some(Finding {
            kind: Kind::UnsupportedNativeExec,
            tool: oneof
                .as_ref()
                .and_then(|field| EXEC_TOOLS.iter().find(|(tag, _)| *tag == field.number))
                .map_or("unknown", |(_, name)| name)
                .into(),
            fingerprint: oneof.map(|field| Fingerprint::of(field.data)),
        })
    }

    pub(super) fn native_rejected(&mut self, finding: Finding, receipt: oneshot::Receiver<()>) {
        self.rejections.push(Rejection {
            finding,
            receipt: Some(receipt),
        });
    }

    fn take_confirmed_rejections(&mut self) -> impl Iterator<Item = Finding> + use<> {
        std::mem::take(&mut self.rejections).into_iter().filter_map(
            |Rejection {
                 finding,
                 mut receipt,
             }| {
                receipt
                    .as_mut()
                    .is_none_or(|ack| ack.try_recv().is_ok())
                    .then_some(finding)
            },
        )
    }

    fn received(&mut self, tool_call_id: String) {
        if tool_call_id.is_empty() {
            self.exec_unidentified += 1;
        } else {
            self.exec_ids.insert(tool_call_id);
        }
    }

    /// Normal termination: emit the confirmed rejections, then notices that were never
    /// followed by an execution request and a serialized call in the final text.
    pub(super) fn finish(&mut self, content: &[ContentBlock]) {
        if self.sink.is_none() {
            return;
        }
        let mut findings: Vec<_> = self.take_confirmed_rejections().collect();
        findings.extend(self.unexecuted_notices());
        let advertised = self.sink.as_ref().map_or(&[][..], |s| &s.advertised[..]);
        let serialized = content.iter().find_map(|block| match block {
            ContentBlock::Text { text } if contains_serialized_call(text, advertised) => {
                Some(Finding {
                    kind: Kind::SerializedCallInText,
                    tool: "unknown".into(),
                    fingerprint: Some(Fingerprint::of(text.as_bytes())),
                })
            }
            _ => None,
        });
        findings.extend(serialized);
        self.emit_all(findings);
    }

    /// Notices with no matching received execution request. Without a readable
    /// tool-call ID on both sides a match cannot be decided, so nothing is reported.
    fn unexecuted_notices(&self) -> Vec<Finding> {
        let noticed: HashSet<&str> = self
            .notices
            .iter()
            .filter(|notice| !notice.tool_call_id.is_empty())
            .map(|notice| notice.tool_call_id.as_str())
            .collect();
        let unmatched_execs = self.exec_unidentified
            + self
                .exec_ids
                .iter()
                .filter(|id| !noticed.contains(id.as_str()))
                .count();
        self.notices
            .iter()
            .filter(|notice| {
                if notice.tool_call_id.is_empty() {
                    unmatched_execs == 0
                } else {
                    !self.exec_ids.contains(&notice.tool_call_id) && self.exec_unidentified == 0
                }
            })
            .map(|notice| Finding {
                kind: Kind::NotificationWithoutExec,
                tool: notice.tool.clone(),
                fingerprint: notice.payload.clone(),
            })
            .collect()
    }

    fn emit_all(&self, findings: impl IntoIterator<Item = Finding>) {
        if let Some(sink) = self.sink.as_ref() {
            for finding in findings {
                sink.emit(finding, self.model_calls.len());
            }
        }
    }
}

impl Drop for ToolObservation {
    /// Failure or drop: only already confirmed rejections are reported, never an absence.
    fn drop(&mut self) {
        let findings = self.take_confirmed_rejections();
        self.emit_all(findings);
    }
}

fn nested(bytes: Option<&[u8]>, field: u32) -> Option<&[u8]> {
    bytes.and_then(|bytes| wire::nested(bytes, field).ok().flatten())
}
fn text(bytes: Option<&[u8]>, field: u32) -> Option<String> {
    nested(bytes, field)
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .map(str::to_owned)
}

/// True when the response text holds a `default_api` call written out as text
/// (`call:default_api:<tool>{` or `default_api.<tool>(`) in a text block. The caller
/// ends such a run as failed; it is
/// independent of the diagnostic sink. Nothing is parsed, executed or retried.
pub(super) fn serialized_default_api_call(content: &[ContentBlock]) -> bool {
    content.iter().any(|block| match block {
        ContentBlock::Text { text } => contains_serialized_call(text, &[]),
        _ => false,
    })
}

/// True when `text` holds a closed `call:<namespace>:<tool>{...}` or
/// `default_api.<tool>(...)` outside code fences, quote lines and inline code. The left
/// boundary is the text start or any byte other than an ASCII alphanumeric or `_` (and `.`
/// for the dotted form), so `。call:` and `}call:` count. Only `default_api` or an
/// advertised tool name qualifies for the colon form. "Closed" means a matching closing
/// bracket follows (possibly on a later line). The arguments are not interpreted; only
/// quotes are tracked so a bracket inside `"..."` or `'...'` does not count, and a call
/// is also closed when plain bracket counting alone closes it (values are often unquoted
/// free text). A description that quotes only the opening part (`"call:default_api:read{"`)
/// is not a call.
fn contains_serialized_call(text: &str, advertised: &[String]) -> bool {
    let mut fenced = false;
    let mut visible = Vec::with_capacity(text.len());
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || trimmed.starts_with('>') {
            continue;
        }
        visible.extend(without_inline_code(line));
        visible.push(b'\n');
    }
    text_has_call(&visible, advertised)
}

/// True when `open` (an opening bracket at `text[open]`) has its matching closer later,
/// counting every bracket or only those outside `"..."` / `'...'` (either closing is
/// enough). A `'` right after an ASCII alphanumeric is an apostrophe, not a quote; a `\`
/// inside a quote skips the next byte; a quote left open to the end never closes.
fn is_closed(text: &[u8], open: usize, closer: u8) -> bool {
    let opener = text[open];
    let (mut all, mut outside) = (0usize, 0usize);
    let mut quote: Option<u8> = None;
    let mut i = open;
    while i < text.len() {
        let byte = text[i];
        if byte == opener {
            all += 1;
        } else if byte == closer {
            all -= 1;
            if all == 0 {
                return true;
            }
        }
        match quote {
            Some(_) if byte == b'\\' => i += 1,
            Some(q) if byte == q => quote = None,
            Some(_) => {}
            None if byte == b'"' || (byte == b'\'' && !text[i - 1].is_ascii_alphanumeric()) => {
                quote = Some(byte);
            }
            None if byte == opener => outside += 1,
            None if byte == closer => {
                outside -= 1;
                if outside == 0 {
                    return true;
                }
            }
            None => {}
        }
        i += 1;
    }
    false
}

fn without_inline_code(line: &str) -> Vec<u8> {
    let bytes = line.as_bytes();
    let backticks = |from: usize| bytes[from..].iter().take_while(|b| **b == b'`').count();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'`' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        let run = backticks(i);
        let mut j = i + run;
        let mut closed = None;
        while j < bytes.len() {
            if bytes[j] == b'`' {
                let close = backticks(j);
                if close == run {
                    closed = Some(j + close);
                    break;
                }
                j += close;
            } else {
                j += 1;
            }
        }
        match closed {
            Some(end) => {
                out.push(b' ');
                i = end;
            }
            None => {
                out.extend_from_slice(&bytes[i..i + run]);
                i += run;
            }
        }
    }
    out
}

fn text_has_call(text: &[u8], advertised: &[String]) -> bool {
    const DOTTED: &[u8] = b"default_api.";
    let mut from = 0;
    while let Some(offset) = text[from..].windows(DOTTED.len()).position(|w| w == DOTTED) {
        let start = from + offset;
        from = start + 1;
        let left_ok = start == 0
            || !(text[start - 1].is_ascii_alphanumeric()
                || text[start - 1] == b'_'
                || text[start - 1] == b'.');
        let name = start + DOTTED.len();
        let tool = text[name..]
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
            .count();
        let open = name + tool;
        if left_ok
            && (1..=MAX_IDENT).contains(&tool)
            && text.get(open) == Some(&b'(')
            && is_closed(text, open, b')')
        {
            return true;
        }
    }
    from = 0;
    while let Some(offset) = text[from..].windows(5).position(|w| w == b"call:") {
        let start = from + offset;
        from = start + 1;
        let left_ok =
            start == 0 || !(text[start - 1].is_ascii_alphanumeric() || text[start - 1] == b'_');
        if left_ok
            && let Some(brace) = call_shape(&text[start + 5..], advertised)
            && is_closed(text, start + 5 + brace, b'}')
        {
            return true;
        }
    }
    false
}

/// Offset of the `{` in `rest` when it starts `<namespace>:<tool> {` for an accepted tool.
fn call_shape(rest: &[u8], advertised: &[String]) -> Option<usize> {
    let ident = |bytes: &[u8]| {
        bytes
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_' || **b == b'-')
            .count()
    };
    let namespace = ident(rest);
    if namespace == 0 || namespace > MAX_IDENT || rest.get(namespace) != Some(&b':') {
        return None;
    }
    let after = &rest[namespace + 1..];
    let tool = ident(after);
    if tool == 0 || tool > MAX_IDENT {
        return None;
    }
    let gap = after[tool..]
        .iter()
        .take_while(|b| **b == b' ' || **b == b'\t')
        .count();
    if after.get(tool + gap) != Some(&b'{') {
        return None;
    }
    let accepted = &rest[..namespace] == b"default_api"
        || advertised
            .iter()
            .any(|name| name.as_bytes() == &after[..tool]);
    accepted.then_some(namespace + 1 + tool + gap)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn advertised() -> Vec<String> {
        vec!["lookup".into()]
    }

    // Given: serialized-call shapes seen in real transcripts / When: scanned / Then: the left boundary
    // is any non-identifier byte (空白・句読点・閉じ括弧) and a start of text
    #[test]
    fn serialized_call_left_boundary_accepts_punctuation() {
        for text in [
            "call:default_api:read{limit:400}",
            "読みましょう。call:default_api:read{limit:400}",
            "properly.call:default_api:read{path:x}",
            "{}call:default_api:lookup{query:x}",
            "wait call:default_api:shell {action:poll}",
            "first\n\ncall:other_api:lookup{q:1}",
        ] {
            assert!(contains_serialized_call(text, &advertised()), "{text}");
        }
    }

    // Given: prose, examples and non-call shapes / When: scanned / Then: none is a call
    #[test]
    fn serialized_call_ignores_examples_prefixes_and_other_shapes() {
        for text in [
            "plain answer",
            "the call: prefix is documented here",
            "出力の形が `call:default_api:grep{...}` になっていて",
            "``call:default_api:grep{x}`` is inline",
            "```\ncall:default_api:grep{x}\n```",
            "~~~\ncall:default_api:grep{x}\n~~~",
            "> call:default_api:grep{x}",
            "recall:default_api:grep{x}",
            "call:default_api:grep",
            "call:default_api:grep(x)",
            "call:other_api:unadvertised{x}",
            "call::grep{x}",
            "call:default_api::{x}",
        ] {
            assert!(!contains_serialized_call(text, &advertised()), "{text}");
        }
    }

    // Given: a fence closed before the call / When: scanned / Then: text after the fence still counts
    #[test]
    fn serialized_call_after_a_closed_fence_counts() {
        assert!(contains_serialized_call(
            "```\nexample\n```\ncall:default_api:read{x}",
            &advertised()
        ));
    }

    // Given: descriptions that quote only the opening of a call / When: scanned / Then: not a
    // call; the same shapes closed, nested or spread over lines are
    #[test]
    fn serialized_call_must_be_closed() {
        for text in [
            "The trace ends at \"call:default_api:read{\" before any arguments are returned.",
            "It stops at default_api.read( without arguments.",
            "call:default_api:read{limit:{a:1}",
            "default_api.read(a, (b)",
            "call:default_api:read{\nnothing follows",
            "call:default_api:read(x) and default_api.read{x}",
            "The trace ends at 'call:default_api:read{' before any arguments are returned.",
            "It stops at default_api.read( and doesn't return (it's truncated).",
            "call:default_api:shell{command:\"rg -F 'fn main() {' crates\"",
            "It doesn't finish: \"default_api.read(\" (the model's output stops there).",
        ] {
            assert!(!contains_serialized_call(text, &advertised()), "{text}");
        }
        for text in [
            "call:default_api:read{limit:{a:1}}",
            "call:default_api:read{\n  path: \"a\"\n}",
            "default_api.read(a, (b))",
            "default_api.read(\n  path=\"a\"\n)",
            "first `x` call:default_api:read{p:1}",
            // Brackets inside quotes: the quote-aware count closes these, the plain one does not.
            "call:default_api:shell{command:\"rg -F 'fn main() {' crates\"}",
            "default_api.shell(command=\"rg -F 'fn main(' crates\")",
            "call:default_api:shell{command:rg -F 'fn main() {' crates}",
            "default_api.shell(command='rg -F \"fn main(\" crates')",
            "call:default_api:shell{command:\"echo \\\"{\\\"\"}",
            "call:default_api:shell{command:echo don't; rg -F 'fn main() {' crates}",
            // Unbalanced quotes: the plain count still closes these.
            "call:default_api:grep{path:crates,pattern:don't} -> oops, I'll call it properly.",
            "call:default_api:write{content:fn f(x: &'static str) {},path:a.rs}",
        ] {
            assert!(contains_serialized_call(text, &advertised()), "{text}");
        }
    }

    // Given: the dotted default_api form / When: scanned / Then: only a call-shaped use counts
    #[test]
    fn dotted_default_api_call_needs_a_call_shape() {
        for text in [
            "default_api.read(path=\"a\")",
            "結果です。default_api.shell(command=\"ls\")",
            "{}default_api.read(x)",
        ] {
            assert!(contains_serialized_call(text, &[]), "{text}");
        }
        for text in [
            "default_api.read",
            "default_api.read (x)",
            "default_api.(x)",
            "default_api",
            "x.default_api.read(x)",
            "my_default_api.read(x)",
            "`default_api.read(x)`",
        ] {
            assert!(!contains_serialized_call(text, &[]), "{text}");
        }
    }
}
