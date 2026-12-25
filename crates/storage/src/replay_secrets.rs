//! Shared native replay field policy. Callers must establish the typed location.
use std::collections::BTreeSet;
use std::fmt::Write as _;

use secret_guard::SecretRedactor;
use serde_json::Value;

use crate::{StorageError, error::ReplaySecretFinding};

/// Only direct string fields of these native payloads are opaque. In particular,
/// neither nested lookalikes nor malformed non-string fields are exempt.
pub(crate) fn opaque_fields(kind: &str, payload: &Value) -> Vec<&'static str> {
    let candidates: &[&str] = match (kind, payload.get("type").and_then(Value::as_str)) {
        ("responses_reasoning", _) => &["encrypted_content"],
        ("anthropic", Some("thinking")) => &["signature"],
        ("anthropic", Some("redacted_thinking")) => &["data"],
        ("anthropic", Some("compaction")) => &["signature", "encrypted_content"],
        _ => &[],
    };
    candidates
        .iter()
        .copied()
        .filter(|field| payload.get(field).is_some_and(Value::is_string))
        .collect()
}

/// Find credentials in a tool input, including object keys and non-object roots.
/// Unlike replay validation, no paths inside an input are opaque.
#[must_use]
pub fn scan_tool_input(value: &Value, redactor: &SecretRedactor) -> Vec<ReplaySecretFinding> {
    let mut findings = scan(value, "input", &BTreeSet::new(), redactor);
    for finding in &mut findings {
        // Joining an escaped key to its parent path can itself form a match.
        finding.path = secret_guard::redact_text_to_fixed_point(redactor, &finding.path).text;
    }
    findings
}

#[cfg(test)]
thread_local! {
    /// Full-intent scans run on this thread, for tests of how often a call scans.
    pub(crate) static INTENT_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn validate_intent(
    value: &Value,
    redactor: &SecretRedactor,
) -> Result<(), StorageError> {
    #[cfg(test)]
    INTENT_SCANS.with(|scans| scans.set(scans.get() + 1));
    let mut opaque = BTreeSet::new();
    if let Some(messages) = value
        .pointer("/provider_input/request/messages")
        .and_then(Value::as_array)
    {
        for (index, message) in messages.iter().enumerate() {
            message_opaque_paths(
                message,
                &format!("/provider_input/request/messages/{index}"),
                &mut opaque,
            );
        }
    }
    if let Some(compactions) = value.get("compactions").and_then(Value::as_array) {
        for (index, checkpoint) in compactions.iter().enumerate() {
            if let Some(summary) = checkpoint.get("summary") {
                message_opaque_paths(
                    summary,
                    &format!("/compactions/{index}/summary"),
                    &mut opaque,
                );
            }
        }
    }
    let findings = scan(value, "$", &opaque, redactor);
    if findings.is_empty() {
        Ok(())
    } else {
        Err(StorageError::ReplaySecretDetected { findings })
    }
}

fn message_opaque_paths(message: &Value, path: &str, opaque: &mut BTreeSet<String>) {
    let Some(blocks) = message.get("content").and_then(Value::as_array) else {
        return;
    };
    for (index, block) in blocks.iter().enumerate() {
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        let field = match kind {
            "responses_reasoning" => "item",
            "anthropic" => "block",
            _ => continue,
        };
        if let Some(payload) = block.get(field) {
            for protected in opaque_fields(kind, payload) {
                opaque.insert(format!("{path}/content/{index}/{field}/{protected}"));
            }
        }
    }
}

/// One step from the root to the node being scanned.
enum Segment<'v> {
    Index(usize),
    Key {
        key: &'v str,
        /// The key, redacted and JSON-escaped; computed only when a path is built.
        safe: Option<String>,
    },
}

/// Walks a value keeping only the segments to the current node. The human-readable
/// path is built when a finding is reported, and the JSON pointer, which only the
/// opaque-field exception needs, is kept incrementally in one buffer.
struct Scan<'v, 'r> {
    root: &'static str,
    opaque: &'r BTreeSet<String>,
    redactor: &'r SecretRedactor,
    segments: Vec<Segment<'v>>,
    /// Pointer of the current node, maintained only when `opaque` is non-empty.
    pointer: String,
    findings: Vec<ReplaySecretFinding>,
}

impl<'v> Scan<'v, '_> {
    fn scan(&mut self, value: &'v Value) {
        match value {
            Value::String(text) if !self.is_opaque() => self.scan_text(text, false),
            Value::Array(values) => {
                for (index, value) in values.iter().enumerate() {
                    let mark = self.pointer.len();
                    self.enter(Segment::Index(index));
                    self.scan(value);
                    self.leave(mark);
                }
            }
            Value::Object(values) => {
                for (key, value) in values {
                    let mark = self.pointer.len();
                    self.enter(Segment::Key { key, safe: None });
                    // Object keys can themselves contain credentials. Never copy one
                    // into diagnostics until it has been redacted and JSON-escaped.
                    self.scan_text(key, true);
                    self.scan(value);
                    self.leave(mark);
                }
            }
            _ => {}
        }
    }

    fn is_opaque(&self) -> bool {
        !self.opaque.is_empty() && self.opaque.contains(self.pointer.as_str())
    }

    fn enter(&mut self, segment: Segment<'v>) {
        if !self.opaque.is_empty() {
            self.pointer.push('/');
            match &segment {
                Segment::Index(index) => {
                    let _ = write!(self.pointer, "{index}");
                }
                Segment::Key { key, .. } => {
                    for ch in key.chars() {
                        match ch {
                            '~' => self.pointer.push_str("~0"),
                            '/' => self.pointer.push_str("~1"),
                            ch => self.pointer.push(ch),
                        }
                    }
                }
            }
        }
        self.segments.push(segment);
    }

    fn leave(&mut self, pointer_mark: usize) {
        self.segments.pop();
        self.pointer.truncate(pointer_mark);
    }

    fn path(&mut self, key_suffix: bool) -> String {
        let mut path = String::from(self.root);
        for segment in &mut self.segments {
            match segment {
                Segment::Index(index) => {
                    let _ = write!(path, "[{index}]");
                }
                Segment::Key { key, safe } => {
                    let redactor = self.redactor;
                    let safe = safe.get_or_insert_with(|| {
                        serde_json::to_string(&redactor.redact(key).text).unwrap()
                    });
                    path.push('[');
                    path.push_str(safe);
                    path.push(']');
                }
            }
        }
        if key_suffix {
            path.push_str(" (key)");
        }
        path
    }

    fn scan_text(&mut self, text: &str, key_suffix: bool) {
        let counts = self.redactor.redaction_counts(text);
        if counts.is_empty() {
            return;
        }
        let path = self.path(key_suffix);
        for (rule, count) in counts {
            self.findings.push(ReplaySecretFinding {
                rule,
                path: path.clone(),
                count,
            });
        }
    }
}

fn scan(
    value: &Value,
    root: &'static str,
    opaque: &BTreeSet<String>,
    redactor: &SecretRedactor,
) -> Vec<ReplaySecretFinding> {
    let mut walk = Scan {
        root,
        opaque,
        redactor,
        segments: Vec::new(),
        pointer: String::new(),
        findings: Vec::new(),
    };
    walk.scan(value);
    walk.findings
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn redactor() -> SecretRedactor {
        SecretRedactor::with_known_values(["known-credential-0123".to_owned()])
    }

    fn sk() -> String {
        format!("sk-{}", "Ab1Cd2Ef3".repeat(3))
    }

    fn ghp() -> String {
        format!("ghp_{}", "Zx9Qw3Lm7T".repeat(4))
    }

    fn lines(findings: &[ReplaySecretFinding]) -> Vec<String> {
        findings
            .iter()
            .map(|f| format!("{} | {} | {}", f.rule, f.path, f.count))
            .collect()
    }

    fn intent_fixture() -> Value {
        let (sk, ghp) = (sk(), ghp());
        json!({
            "active": true,
            "provider_input": {"request": {"messages": [
                {"role": "assistant", "content": [
                    {"type": "text", "text": format!("plain {sk} and {sk} and {ghp}")},
                    {"type": "responses_reasoning", "item": {
                        "type": "reasoning",
                        "encrypted_content": sk,
                        "summary": [{"text": "known-credential-0123"}],
                        "nested": {"encrypted_content": sk}}},
                    {"type": "responses_reasoning", "item": {
                        "encrypted_content": [sk, {"deep": ghp}]}},
                    {"type": "anthropic", "block": {
                        "type": "thinking", "thinking": "fine", "signature": ghp}},
                    {"type": "anthropic", "block": {"type": "redacted_thinking", "data": sk}},
                    {"type": "anthropic", "block": {
                        "type": "compaction", "signature": sk, "encrypted_content": ghp}},
                    {"type": "anthropic", "block": {"type": "text", "signature": sk}},
                    {"type": "other", "item": {"encrypted_content": sk}},
                    7, null, true,
                ]},
                {"role": "user", "content": "just a string"},
                {"role": "user", "content": {"0": {"type": "anthropic", "block": {
                    "type": "thinking", "signature": sk}}}},
                {"role": "user", "content": [[{"type": "anthropic", "block": {
                    "type": "thinking", "signature": sk}}]]},
            ]}},
            "compactions": [
                {"summary": {"content": [{"type": "anthropic", "block": {
                    "type": "thinking", "signature": ghp}}]}},
                {"summary": {"content": [{"type": "text", "text": sk}]}},
                {"no_summary": [sk]},
            ],
            "checkpoint": {"note": "known-credential-0123", "": [sk], "a/b~c": ghp},
            "metadata": {
                sk.clone(): "x",
                "we\"ird\\key/~é": "known-credential-0123",
                "outer": {"known-credential-0123": {"inner": [[sk]]}},
                "ghp_": {"Zx9Qw3Lm7TZx9Qw3Lm7TZx9Qw3Lm7TZx9Qw3Lm7T": sk},
            },
            "count": 3,
            "flag": false,
        })
    }

    fn intent_findings(value: &Value) -> Vec<ReplaySecretFinding> {
        match validate_intent(value, &redactor()) {
            Err(StorageError::ReplaySecretDetected { findings }) => findings,
            Ok(()) => Vec::new(),
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }

    /// Recorded from the pre-refactor implementation (path-string-per-node scan).
    const INTENT_EXPECTED: &[&str] = &[
        r#"openai-style-key | $["checkpoint"][""][0] | 1"#,
        r#"github-token | $["checkpoint"]["a/b~c"] | 1"#,
        r#"known-credential-value | $["checkpoint"]["note"] | 1"#,
        r#"openai-style-key | $["compactions"][1]["summary"]["content"][0]["text"] | 1"#,
        r#"openai-style-key | $["compactions"][2]["no_summary"][0] | 1"#,
        r#"openai-style-key | $["metadata"]["ghp_"]["Zx9Qw3Lm7TZx9Qw3Lm7TZx9Qw3Lm7TZx9Qw3Lm7T"] | 1"#,
        r#"known-credential-value | $["metadata"]["outer"]["[REDACTED:known-credential-value]"] (key) | 1"#,
        r#"openai-style-key | $["metadata"]["outer"]["[REDACTED:known-credential-value]"]["inner"][0][0] | 1"#,
        r#"openai-style-key | $["metadata"]["[REDACTED:openai-style-key]"] (key) | 1"#,
        r#"known-credential-value | $["metadata"]["we\"ird\\key/~é"] | 1"#,
        r#"openai-style-key | $["provider_input"]["request"]["messages"][0]["content"][0]["text"] | 2"#,
        r#"github-token | $["provider_input"]["request"]["messages"][0]["content"][0]["text"] | 1"#,
        r#"openai-style-key | $["provider_input"]["request"]["messages"][0]["content"][1]["item"]["nested"]["encrypted_content"] | 1"#,
        r#"known-credential-value | $["provider_input"]["request"]["messages"][0]["content"][1]["item"]["summary"][0]["text"] | 1"#,
        r#"openai-style-key | $["provider_input"]["request"]["messages"][0]["content"][2]["item"]["encrypted_content"][0] | 1"#,
        r#"github-token | $["provider_input"]["request"]["messages"][0]["content"][2]["item"]["encrypted_content"][1]["deep"] | 1"#,
        r#"openai-style-key | $["provider_input"]["request"]["messages"][0]["content"][6]["block"]["signature"] | 1"#,
        r#"openai-style-key | $["provider_input"]["request"]["messages"][0]["content"][7]["item"]["encrypted_content"] | 1"#,
        r#"openai-style-key | $["provider_input"]["request"]["messages"][2]["content"]["0"]["block"]["signature"] | 1"#,
        r#"openai-style-key | $["provider_input"]["request"]["messages"][3]["content"][0][0]["block"]["signature"] | 1"#,
    ];

    #[test]
    fn replay_scan_findings_are_stable_across_nesting_keys_and_opaque_fields() {
        assert_eq!(lines(&intent_findings(&intent_fixture())), INTENT_EXPECTED);
    }

    fn tool_input_fixture() -> Value {
        let (sk, ghp) = (sk(), ghp());
        json!({
            sk.clone(): [sk, {"k\"q": ghp, "ghp_": {"Zx9Qw3Lm7TZx9Qw3Lm7TZx9Qw3Lm7TZx9Qw3Lm7T": 1}}],
            "list": [[[{"known-credential-0123": "known-credential-0123"}]]],
            "encrypted_content": sk,
            "": "",
        })
    }

    /// Recorded from the pre-refactor implementation.
    const TOOL_INPUT_EXPECTED: &[&str] = &[
        r#"openai-style-key | input["encrypted_content"] | 1"#,
        r#"known-credential-value | input["list"][0][0][0]["[REDACTED:known-credential-value]"] (key) | 1"#,
        r#"known-credential-value | input["list"][0][0][0]["[REDACTED:known-credential-value]"] | 1"#,
        r#"openai-style-key | input["[REDACTED:openai-style-key]"] (key) | 1"#,
        r#"openai-style-key | input["[REDACTED:openai-style-key]"][0] | 1"#,
        r#"github-token | input["[REDACTED:openai-style-key]"][1]["k\"q"] | 1"#,
    ];

    #[test]
    fn tool_input_scan_findings_are_stable_and_nothing_is_opaque() {
        assert_eq!(
            lines(&scan_tool_input(&tool_input_fixture(), &redactor())),
            TOOL_INPUT_EXPECTED
        );
        assert_eq!(
            lines(&scan_tool_input(&json!([sk(), {"a": sk()}]), &redactor())),
            [
                "openai-style-key | input[0] | 1",
                r#"openai-style-key | input[1]["a"] | 1"#,
            ]
        );
        assert_eq!(
            lines(&scan_tool_input(&json!(sk()), &redactor())),
            ["openai-style-key | input | 1"]
        );
    }
}

/// Manual measurement, not a regression test. Run the same command on any commit:
/// `cargo test --release -p storage --lib scan_measurement -- --ignored --nocapture --test-threads 1`
/// It prints allocations, allocated bytes and median time of one scan over a ~2 MB,
/// secret-free synthetic intent. The counting allocator wraps the whole unit-test
/// binary, so only compare runs made with `--test-threads 1`.
#[cfg(test)]
mod scan_measurement {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    use super::*;
    use serde_json::json;

    struct Counting;
    static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
    static ALLOCATED_BYTES: AtomicU64 = AtomicU64::new(0);

    // SAFETY: every operation is delegated unchanged to `System`; only counters are added.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            ALLOCATED_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            ALLOCATED_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }

    #[global_allocator]
    static ALLOC: Counting = Counting;

    const WORDS: &[&str] = &[
        "src",
        "crates",
        "storage",
        "repo",
        "event",
        "payload",
        "build",
        "test",
        "running",
        "passed",
        "failed",
        "assert",
        "thread",
        "main",
        "note",
        "consider",
        "borrowing",
        "module",
        "trait",
        "async",
        "await",
        "serde",
        "json",
        "path",
        "file",
        "line",
        "diff",
        "index",
        "commit",
        "merge",
    ];

    fn sentence(state: &mut u64, words: usize) -> String {
        let mut out = String::new();
        for index in 0..words {
            *state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            if index > 0 {
                out.push(' ');
            }
            out.push_str(WORDS[(*state >> 33) as usize % WORDS.len()]);
        }
        out
    }

    fn intent(messages: usize) -> Value {
        let mut state = 7_u64;
        let mut list = Vec::with_capacity(messages);
        for index in 0..messages {
            let content = json!([
                {"type": "text", "text": sentence(&mut state, 40)},
                {"type": "tool_use", "id": format!("call_{index}"), "name": "shell",
                 "input": {"command": sentence(&mut state, 8), "cwd": "/work/project",
                           "env": {"A": "1", "B": ["x", "y", {"deep": sentence(&mut state, 6)}]}}},
                {"type": "responses_reasoning", "item": {
                    "type": "reasoning", "id": format!("rs_{index}"),
                    "encrypted_content": sentence(&mut state, 30).replace(' ', "A"),
                    "summary": [{"type": "summary_text", "text": sentence(&mut state, 20)}]}},
                {"type": "anthropic", "block": {
                    "type": "thinking", "thinking": sentence(&mut state, 20),
                    "signature": sentence(&mut state, 20).replace(' ', "B")}},
                {"type": "tool_result", "tool_use_id": format!("call_{index}"),
                 "content": [{"type": "text", "text": sentence(&mut state, 40)}]}
            ]);
            let role = if index % 2 == 0 { "user" } else { "assistant" };
            list.push(json!({"role": role, "content": content}));
        }
        let compactions: Vec<Value> = (0..20)
            .map(|index| {
                json!({"id": index, "summary": {"role": "user",
                       "content": [{"type": "text", "text": sentence(&mut state, 60)}]}})
            })
            .collect();
        json!({
            "active": true,
            "provider_input": {"request": {"model": "m", "messages": list}},
            "compactions": compactions,
        })
    }

    fn measure<R>(label: &str, mut run: impl FnMut() -> R) {
        let mut times = Vec::new();
        let (mut allocations, mut bytes) = (0, 0);
        for _ in 0..15 {
            let (a0, b0) = (
                ALLOCATIONS.load(Ordering::Relaxed),
                ALLOCATED_BYTES.load(Ordering::Relaxed),
            );
            let start = Instant::now();
            std::hint::black_box(run());
            times.push(start.elapsed().as_micros());
            allocations = ALLOCATIONS.load(Ordering::Relaxed) - a0;
            bytes = ALLOCATED_BYTES.load(Ordering::Relaxed) - b0;
        }
        times.sort_unstable();
        println!(
            "{label}: allocations={allocations} allocated_bytes={bytes} median_micros={}",
            times[times.len() / 2]
        );
    }

    #[test]
    #[ignore = "manual measurement"]
    fn measure_scan_over_a_two_megabyte_intent() {
        let value = intent(1200);
        println!("payload_bytes={}", value.to_string().len());
        let redactor = SecretRedactor::from_env();
        assert!(scan_tool_input(&value, &redactor).is_empty());
        assert!(validate_intent(&value, &redactor).is_ok());
        measure("scan_tool_input", || scan_tool_input(&value, &redactor));
        measure("validate_intent", || validate_intent(&value, &redactor));
    }
}
