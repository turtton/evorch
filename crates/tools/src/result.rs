//! ツール実行結果の型を定義します。

use std::borrow::Cow;

use crate::origin::ContentOrigin;
use secret_guard::SecretRedactor;

pub use secret_guard::{
    redact_json_to_fixed_point as redact_agent_json,
    redact_text_to_fixed_point as redact_agent_text,
};

pub const REDACTION_NOTICE: &str = "This tool result may have contained information you should not read, so some of it was redacted. The redaction markers are not the original values; do not use them as valid values. Consider whether to change your exploration strategy.";

pub const BEFORE_EFFECT: &str = "Interrupted by shutdown before the protected operation ran.";
pub const BEFORE_RETRY: &str =
    "The first attempt ran; shutdown ended the wait for approval to retry. No retry ran.";
pub const DURING_RETRY: &str =
    "The first attempt ran; shutdown interrupted a protected operation during the approved retry.";

/// Follows a first attempt whose approved retry the untrusted-project gate
/// refused. The first attempt may itself have been refused, so it claims nothing
/// about what ran then.
pub const NOT_APPROVED_RETRY: &str = "The result above is from the first attempt. The retry was not run: the project is no longer approved (untrusted), so agents cannot change its files. To let agents change it, ask the user to approve the project in evorch (the project's \"Project settings\" → \"Approve project\").";

/// What the untrusted-project gate did to a result (see [`crate::untrusted`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UntrustedMark {
    /// The shell refused the operation: nothing of it ran.
    Refused,
    /// A first attempt's result: the approved retry was refused.
    RetryNotRun,
}

/// In-process outcome. A protected operation being skipped inside an approved
/// retry does not prove that the original call (which ran once) was skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryInterruption {
    BeforeRetry(Box<sandbox::approval::ApprovalShutdown>),
    DuringRetry,
}

/// ツール実行の結果。
///
/// `content` は LLM へ返される本文、`is_error` は異常終了を示す。`origin` は
/// 出力の由来で、ToolExecutor が権限宣言から機械導出する (ADR 0008 / AC5)。
/// 将来のフィールド追加に備えて `#[non_exhaustive]` としている。
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ToolResult {
    /// LLM へ返す本文。
    pub content: String,
    /// ツール実行が異常終了した場合に `true`。
    pub is_error: bool,
    /// ツールが添えたメタデータ。規定では `None`。
    pub detail: Option<serde_json::Value>,
    /// 出力の由来。コンストラクタでは fail-closed の [`ContentOrigin::WebUntrusted`]。
    pub origin: ContentOrigin,
    /// 反復呼び出しの停滞判定に使う runtime 専用の観測。本文・detail・イベントには
    /// 出さない。進捗を報告しない呼び出しでは `None`。
    pub progress: Option<Progress>,
    /// Time the call spent blocked on an outside event (a shell job finishing,
    /// new input). Runtime-only like `progress`: the run's elapsed-time budget
    /// excludes it, and it never reaches the content, detail or events.
    /// In whole milliseconds; zero when the call never waited.
    pub idle_wait_ms: u64,
    /// Facts for the host that must not reach the model, an event or the GUI (ADR 0039):
    /// the whole text of `content` for a `run_js` program, and what a `run_js` result
    /// told the model about cut-off commands. Runtime-only like `progress`, boxed so the
    /// common result stays small; see [`RuntimeOnly`].
    pub runtime_only: Option<Box<RuntimeOnly>>,
    /// Images returned to the model with `content`.
    pub images: Vec<ToolImage>,
    /// The video `read` opened, when the file was a video.
    pub video: Option<ToolVideo>,
    /// In-process provenance, never serialized or read from tool payloads.
    agent_redacted: bool,
    agent_body_omitted: bool,
    agent_body_bounded: bool,
    // Keep agent-specific structured/marker processing out of the owner-facing
    // preview, which still uses the shared text redactor.
    agent_capture: Option<Box<ToolResult>>,
    retry_interrupted: Option<RetryInterruption>,
    untrusted: Option<UntrustedMark>,
    /// Some producers append compact JSON on the final line. Do not try to
    /// parse arbitrary file/command output as JSON.
    structured_line: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolImage {
    pub media_type: String,
    /// Base64-encoded bytes.
    pub data: String,
    /// File holding the same bytes, so a model that cannot view images can
    /// hand the path to another agent.
    pub path: Option<std::path::PathBuf>,
}

/// A video opened for the model: the id its frames are read with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolVideo {
    pub video_id: String,
    pub media_type: String,
    pub path: Option<std::path::PathBuf>,
}

/// The runtime-only facts of a [`ToolResult`] (see [`ToolResult::runtime_only`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeOnly {
    /// The whole text of `content` when output limiting cut it down to a preview and an
    /// artifact reference, for a `run_js` program only: the program's context is its own
    /// memory, so it may have what the model's must not. The executor keeps it only for
    /// calls a `run_js` program made. Absent when the text was not cut or is larger than
    /// [`crate::output::FULL_CONTENT_BYTES`].
    pub whole_text: Option<String>,
    /// What a `run_js` result put on its summary line about commands cut off when the
    /// program ended (see [`CutOffTold`]).
    pub cut_off_told: Option<CutOffTold>,
}

/// The cut-off shell commands a `run_js` result names on its last line, and that line,
/// as `run_js` built them. The host acknowledges the commands only if the result it
/// adds to the history still ends with this line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutOffTold {
    /// Child call numbers of the commands the summary line names.
    pub seqs: Vec<u32>,
    pub summary_line: String,
}

impl ToolResult {
    pub(crate) fn with_retry_interruption(mut self, interruption: RetryInterruption) -> Self {
        self.retry_interrupted = Some(interruption);
        self
    }

    pub fn retry_interruption(&self) -> Option<&RetryInterruption> {
        self.retry_interrupted.as_ref()
    }

    pub(crate) fn into_trust_refusal(mut self) -> Self {
        self.untrusted = Some(UntrustedMark::Refused);
        self
    }

    pub(crate) fn is_trust_refusal(&self) -> bool {
        self.untrusted == Some(UntrustedMark::Refused)
    }

    pub(crate) fn with_untrusted_retry_refusal(mut self) -> Self {
        self.untrusted = Some(UntrustedMark::RetryNotRun);
        self
    }

    /// Whether the untrusted-project gate already explains this result.
    pub(crate) fn has_untrusted_mark(&self) -> bool {
        self.untrusted.is_some()
    }

    pub(crate) fn retry_notice(&self) -> Option<&'static str> {
        match &self.retry_interrupted {
            Some(RetryInterruption::BeforeRetry(_)) => Some(BEFORE_RETRY),
            Some(RetryInterruption::DuringRetry) => Some(DURING_RETRY),
            None => {
                (self.untrusted == Some(UntrustedMark::RetryNotRun)).then_some(NOT_APPROVED_RETRY)
            }
        }
    }

    /// Deliver the explanation outside captured output, after normalizing or
    /// replacing the preview. Reserve room for it inside the result ceiling.
    pub fn delivery_content(&self) -> Cow<'_, str> {
        match self.retry_notice() {
            Some(notice) => Cow::Owned(crate::output::with_retry_notice(&self.content, notice)),
            None => Cow::Borrowed(&self.content),
        }
    }

    pub fn has_agent_redactions(&self) -> bool {
        self.agent_redacted
    }

    pub fn agent_body_omitted(&self) -> bool {
        self.agent_body_omitted
    }

    pub fn agent_body_bounded(&self) -> bool {
        self.agent_body_bounded || self.agent_body_omitted
    }

    pub fn note_agent_redactions(&mut self, changed: bool) {
        self.agent_redacted |= changed;
    }

    pub fn mark_structured_tail(&mut self) {
        self.structured_line = Some(self.content.bytes().filter(|byte| *byte == b'\n').count());
    }

    pub(crate) fn with_structured_content(mut self, structured: bool) -> Self {
        if structured {
            self.mark_structured_tail();
        }
        self
    }

    pub(crate) fn clear_structured_tail(&mut self) {
        self.structured_line = None;
    }

    pub(crate) fn set_agent_capture(&mut self, capture: Option<ToolResult>) {
        self.agent_capture = capture.map(Box::new);
    }

    pub fn note_agent_omission(&mut self, omitted: bool) {
        self.agent_body_omitted |= omitted;
    }

    pub(crate) fn use_agent_capture(&mut self) -> bool {
        let Some(capture) = self.agent_capture.take() else {
            return false;
        };
        self.content = capture.content;
        if let Some(object) = self
            .detail
            .as_mut()
            .and_then(serde_json::Value::as_object_mut)
        {
            object.remove("output_artifact");
            if let Some(artifact) = capture
                .detail
                .and_then(|mut value| value.as_object_mut()?.remove("output_artifact"))
            {
                object.insert("output_artifact".into(), artifact);
            }
        } else {
            self.detail = capture.detail;
        }
        let whole = capture.runtime_only.and_then(|only| only.whole_text);
        if let Some(only) = &mut self.runtime_only {
            only.whole_text = whole;
        } else if let Some(whole) = whole {
            self.set_whole_text(whole);
        }
        self.agent_redacted |= capture.agent_redacted;
        self.agent_body_omitted |= capture.agent_body_omitted;
        self.clear_structured_tail();
        true
    }

    pub(crate) fn redacted_structured_text(
        &self,
        redactor: &SecretRedactor,
        escape_structured_markers: bool,
    ) -> Option<(String, usize, bool)> {
        let line = self.structured_line?;
        let Some(slice) = self.content.split('\n').nth(line) else {
            return Some((String::new(), 0, true));
        };
        let (serialized, replacements, omitted) = match serde_json::from_str(slice) {
            Ok(mut value) => {
                let (mut replacements, mut omitted) = redact_agent_json(redactor, &mut value);
                let escaped = escape_structured_markers
                    && crate::sanitize::escape_structured_body_markers(&mut value);
                if escaped {
                    let (more, not_serializable) = redact_agent_json(redactor, &mut value);
                    replacements += more;
                    omitted |= not_serializable;
                }
                if replacements == 0 && !omitted && !escaped {
                    return None;
                }
                (value.to_string(), replacements, omitted)
            }
            Err(_) => ("null".into(), 0, true),
        };
        let start = slice.as_ptr() as usize - self.content.as_ptr() as usize;
        let mut content = self.content.clone();
        content.replace_range(start..start + slice.len(), &serialized);
        Some((content, replacements, omitted))
    }

    /// This result with `redactor` applied the way delivery to the agent does,
    /// for a tool that must judge its own size after redaction.
    pub(crate) fn redacted_for_agent_with(mut self, redactor: &SecretRedactor) -> Self {
        self.redact_with(redactor, false);
        self
    }

    /// Prepare a new result for the agent after publishing its live event.
    /// The history ingress repeats this without adding further replacements.
    pub fn redact_for_agent(&mut self) {
        self.redact_with(&SecretRedactor::from_env(), false);
    }

    fn redact_with(&mut self, redactor: &SecretRedactor, escape_structured_markers: bool) {
        if let Some((content, replacements, omitted)) =
            self.redacted_structured_text(redactor, escape_structured_markers)
        {
            self.content = content;
            self.agent_redacted |= replacements > 0 || omitted;
            self.agent_body_omitted |= omitted;
        }
        let safe = redact_agent_text(redactor, &self.content);
        // Plain text before this line may have lost newlines (e.g. a PEM block).
        if safe.replacements > 0 {
            self.structured_line = None;
        }
        self.content = safe.text;
        self.agent_redacted |= safe.replacements > 0;
        self.agent_body_omitted |= safe.omitted;
        if let Some(detail) = &mut self.detail {
            let (replacements, omitted) = redact_agent_json(redactor, detail);
            self.agent_redacted |= replacements > 0 || omitted;
        }
        if let Some(only) = &mut self.runtime_only {
            if let Some(whole) = &mut only.whole_text {
                let safe = redact_agent_text(redactor, whole);
                *whole = safe.text;
                self.agent_redacted |= safe.replacements > 0;
            }
            if let Some(told) = &mut only.cut_off_told {
                let safe = redact_agent_text(redactor, &told.summary_line);
                if self.agent_body_omitted || safe.omitted {
                    only.cut_off_told = None;
                } else {
                    told.summary_line = safe.text;
                }
            }
        }
    }

    /// Fresh result only: bound the remapped body before a reader can account
    /// for it or add it to history.
    pub fn prepare_for_agent(self) -> Self {
        self.prepare(false)
    }

    /// Executor display also escapes markers inside decoded structured bodies.
    /// Runtime-owned tool results only use the redaction path above.
    pub(crate) fn prepare_for_executor(self) -> Self {
        self.prepare(true)
    }

    fn prepare(mut self, escape_structured_markers: bool) -> Self {
        let original_len = self.content.len();
        self.use_agent_capture();
        let redactor = SecretRedactor::from_env();
        self.redact_with(&redactor, escape_structured_markers);
        let needs_recheck = self.content.len() > original_len || self.has_agent_redactions();
        if !needs_recheck && self.retry_notice().is_none() {
            return self;
        }
        let oversized_body = crate::output::exceeds_delivery_limit(&self);
        if !needs_recheck && !oversized_body {
            return self;
        }
        let oversized_detail = self
            .detail
            .as_ref()
            .is_some_and(|value| value.to_string().len() > crate::output::PREVIEW_BYTES);
        if oversized_body || oversized_detail {
            self.agent_body_bounded |= oversized_body;
            let original_detail = (!oversized_detail).then(|| self.detail.clone()).flatten();
            self = crate::output::limit_result_with_structured_escaping(
                self,
                escape_structured_markers,
            );
            self.use_agent_capture();
            if oversized_body
                && let Some(serde_json::Value::Object(original)) = original_detail
                && let Some(serde_json::Value::Object(bounded)) = self.detail.as_mut()
            {
                // Keep original positions and cursors alongside the artifact;
                // they describe the source, not offsets into the new preview.
                let mut merged = original;
                merged.extend(bounded.clone());
                let merged = serde_json::Value::Object(merged);
                if merged.to_string().len() <= crate::output::PREVIEW_BYTES {
                    self.detail = Some(merged);
                }
            }
            self.redact_with(&redactor, escape_structured_markers);
        }
        self
    }

    /// The whole text a `run_js` program gets of this result, if it is kept.
    pub fn whole_text(&self) -> Option<&str> {
        self.runtime_only.as_deref()?.whole_text.as_deref()
    }

    pub fn set_whole_text(&mut self, text: String) {
        self.runtime_only
            .get_or_insert_with(Default::default)
            .whole_text = Some(text);
    }

    pub fn cut_off_told(&self) -> Option<&CutOffTold> {
        self.runtime_only.as_deref()?.cut_off_told.as_ref()
    }

    pub fn with_cut_off_told(mut self, told: CutOffTold) -> Self {
        self.runtime_only
            .get_or_insert_with(Default::default)
            .cut_off_told = Some(told);
        self
    }
}

/// [`Tool::reports_progress`](crate::Tool::reports_progress) が真の呼び出しの観測結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// 前回の観測から新しい出力・状態変化があったか、呼び出し中に実際に待機した。
    Advanced,
    /// 前回と同じ結果を即座に返した。
    Stalled,
}

impl ToolResult {
    /// 正常終了の結果を生成する。
    ///
    /// Protect decoded payloads at the producer before embedding them as JSON,
    /// quoting, or cutting a display window. For a known, standalone JSON line,
    /// prefer [`Self::mark_structured_tail`] to preserve the owner's live view.
    pub fn success(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            detail: None,
            origin: ContentOrigin::WebUntrusted,
            progress: None,
            idle_wait_ms: 0,
            runtime_only: None,
            images: Vec::new(),
            video: None,
            agent_redacted: false,
            agent_body_omitted: false,
            agent_body_bounded: false,
            agent_capture: None,
            retry_interrupted: None,
            untrusted: None,
            structured_line: None,
        }
    }

    /// 異常終了の結果を生成する。
    ///
    /// The same producer rules as [`Self::success`] apply to error displays.
    pub fn error(content: impl Into<String>) -> Self {
        Self {
            is_error: true,
            ..Self::success(content)
        }
    }

    /// メタデータを添えた結果へ変換する。
    pub fn with_detail(mut self, detail: serde_json::Value) -> Self {
        self.detail = Some(detail);
        self
    }

    pub fn with_image(mut self, image: ToolImage) -> Self {
        self.images.push(image);
        self
    }

    pub fn with_video(mut self, video: ToolVideo) -> Self {
        self.video = Some(video);
        self
    }
}

/// Combine the facts from the pieces actually included by a display producer.
#[derive(Default)]
pub(crate) struct ProducerRedactions {
    changed: bool,
    omitted: bool,
}

impl ProducerRedactions {
    pub(crate) fn include(&mut self, safe: &secret_guard::FixedPointText) {
        self.changed |= safe.replacements > 0 || safe.omitted;
        self.omitted |= safe.omitted;
    }

    pub(crate) fn text(&mut self, safe: secret_guard::FixedPointText) -> String {
        self.include(&safe);
        safe.text
    }

    pub(crate) fn apply(self, result: &mut ToolResult) {
        result.note_agent_redactions(self.changed);
        result.note_agent_omission(self.omitted);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_keeps_json_like_file_text_with_an_incomplete_escape() {
        let suffix = ["gh", "p_", &"X".repeat(36)].concat();
        let original = format!(r#"{{ "ordinary": "\u000{suffix}" }}"#);
        let mut file = ToolResult::success(original.clone());
        file.redact_with(&SecretRedactor::with_known_values([]), false);
        assert!(file.content == original && !file.has_agent_redactions());
        assert!(!file.agent_body_omitted());
    }

    #[test]
    fn text_preserves_format_while_structured_payload_redacts_decoded_keys_and_values() {
        let fixture = ["gh", "p_", &"a".repeat(36)].concat();
        let redactor = SecretRedactor::with_known_values([]);
        let mut file = ToolResult::success(format!("{{\n  \"z\": \"{fixture}\", \"a\": 3\n}}\n"));
        file.redact_with(&redactor, false);
        assert!(!file.content.contains(&fixture));
        assert_eq!(
            file.content,
            "{\n  \"z\": \"[REDACTED:github-token]\", \"a\": 3\n}\n"
        );
        let snapshot = file.clone();
        file.redact_with(&redactor, false);
        assert_eq!(file, snapshot);

        let payload = serde_json::json!({fixture.clone(): ["safe", format!("\n{fixture}")]});
        let mut structured = ToolResult::success(payload.to_string())
            .with_detail(payload)
            .with_structured_content(true);
        structured.redact_with(&redactor, false);
        let body: serde_json::Value = serde_json::from_str(&structured.content).unwrap();
        assert!(
            !body.to_string().contains(&fixture)
                && body["[REDACTED:github-token]"][1] == "\n[REDACTED:github-token]"
        );
        assert!(
            structured
                .detail
                .as_ref()
                .is_some_and(|detail| detail == &body)
        );

        let unchanged = ToolResult::success("  [ \"no change\" ] ").with_structured_content(true);
        let mut result = unchanged.clone();
        result.redact_with(&redactor, false);
        assert_eq!(result, unchanged);
    }

    #[test]
    fn result_success_and_error_constructors() {
        for (result, expected_body, is_error) in [
            (ToolResult::success("file content"), "file content", false),
            (ToolResult::error("command failed"), "command failed", true),
        ] {
            assert_eq!(result.content, expected_body);
            assert_eq!(result.is_error, is_error);
            assert_eq!(result.origin, ContentOrigin::WebUntrusted);
            assert!(result.detail.is_none());
            assert!(result.runtime_only.is_none());
            assert!(result.progress.is_none());
            assert_eq!(result.idle_wait_ms, 0);
            assert!(result.images.is_empty());
            assert!(!result.has_agent_redactions());
        }
    }

    // Given: 正常終了の結果 / When: with_detail でメタデータを添える / Then: detail に値が入り他のフィールドは不変
    #[test]
    fn with_detail_attaches_metadata() {
        let result = ToolResult::success("本文").with_detail(serde_json::json!({ "k": "v" }));

        assert_eq!(result.content, "本文");
        assert!(!result.is_error);
        assert_eq!(result.detail, Some(serde_json::json!({ "k": "v" })));
    }
}
