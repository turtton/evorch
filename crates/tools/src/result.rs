//! ツール実行結果の型を定義します。

use crate::origin::ContentOrigin;
use secret_guard::SecretRedactor;

mod redaction;
pub use redaction::{REDACTION_NOTICE, redact_agent_json, redact_agent_text};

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
    /// In-process provenance, never serialized or read from tool payloads.
    agent_redacted: bool,
    agent_body_omitted: bool,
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
    pub fn has_agent_redactions(&self) -> bool {
        self.agent_redacted
    }

    pub fn agent_body_omitted(&self) -> bool {
        self.agent_body_omitted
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

    /// Prepare a new result for the agent after publishing its live event.
    /// The history ingress repeats this without adding further replacements.
    pub fn redact_for_agent(&mut self) {
        self.redact_with(&SecretRedactor::from_env());
    }

    fn redact_with(&mut self, redactor: &SecretRedactor) {
        if let Some(line) = self.structured_line
            && let Some(slice) = self.content.split('\n').nth(line)
        {
            let start = slice.as_ptr() as usize - self.content.as_ptr() as usize;
            let end = start + slice.len();
            if let Ok(mut value) = serde_json::from_str(slice) {
                let (changed, omitted) = redact_agent_json(redactor, &mut value);
                if changed {
                    self.content.replace_range(start..end, &value.to_string());
                    self.agent_redacted = true;
                    self.agent_body_omitted |= omitted;
                }
            }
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
            let (changed, _) = redact_agent_json(redactor, detail);
            self.agent_redacted |= changed;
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
            agent_redacted: false,
            agent_body_omitted: false,
            structured_line: None,
        }
    }

    /// 異常終了の結果を生成する。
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_preserves_format_while_structured_payload_redacts_decoded_keys_and_values() {
        let fixture = ["gh", "p_", &"a".repeat(36)].concat();
        let redactor = SecretRedactor::with_known_values([]);
        let mut file = ToolResult::success(format!("{{\n  \"z\": \"{fixture}\", \"a\": 3\n}}\n"));
        file.redact_with(&redactor);
        assert!(!file.content.contains(&fixture));
        assert_eq!(
            file.content,
            "{\n  \"z\": \"[REDACTED:github-token]\", \"a\": 3\n}\n"
        );
        let snapshot = file.clone();
        file.redact_with(&redactor);
        assert_eq!(file, snapshot);

        let payload = serde_json::json!({fixture.clone(): ["safe", format!("\n{fixture}")]});
        let mut structured = ToolResult::success(payload.to_string())
            .with_detail(payload)
            .with_structured_content(true);
        structured.redact_with(&redactor);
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
        result.redact_with(&redactor);
        assert_eq!(result, unchanged);
    }

    // Given: 本文となる文字列と String / When: success と error で生成 / Then: content と is_error が対応し detail は None・origin は fail-closed の WebUntrusted
    #[test]
    fn result_success_and_error_constructors() {
        let ok = ToolResult::success("file content");
        assert_eq!(
            ok,
            ToolResult {
                content: "file content".to_string(),
                is_error: false,
                detail: None,
                origin: ContentOrigin::WebUntrusted,
                progress: None,
                idle_wait_ms: 0,
                runtime_only: None,
                images: Vec::new(),
                agent_redacted: false,
                agent_body_omitted: false,
                structured_line: None,
            }
        );

        let owned = String::from("owned content");
        let ok_owned = ToolResult::success(owned);
        assert_eq!(ok_owned.content, "owned content");
        assert!(!ok_owned.is_error);

        let failure = ToolResult::error("command failed");
        assert_eq!(
            failure,
            ToolResult {
                content: "command failed".to_string(),
                is_error: true,
                detail: None,
                origin: ContentOrigin::WebUntrusted,
                progress: None,
                idle_wait_ms: 0,
                runtime_only: None,
                images: Vec::new(),
                agent_redacted: false,
                agent_body_omitted: false,
                structured_line: None,
            }
        );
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
