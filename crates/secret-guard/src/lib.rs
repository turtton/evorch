//! Shared heuristic credential redaction for persisted context and tool output.
//! Values stay private; diagnostics expose only rules and replacement counts.

use std::fmt;

mod fixed_point;
pub use fixed_point::{
    FixedPointText, json_redacted, project_window, project_window_with_origin, quote_redacted,
    redact_json_to_fixed_point, redact_text_to_fixed_point,
};

/// secret guard が検出に用いた規則を識別します。
///
/// 診断には規則名のみを含め、検出対象となった値本体やその前後コンテキストは
/// 一切含みません（ADR 0008 の credential 非漏洩方針）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretRule {
    /// 明示的に注入された既知 credential 値、または限定的な credential 環境変数の
    /// 値と一致しました。
    KnownCredentialValue,
    /// 高シグナルな API key 形状（プロバイダ接頭辞、private key block 等）に
    /// 一致しました。保持するのは規則ラベルのみです。
    ApiKeyShape(&'static str),
}

impl fmt::Display for SecretRule {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KnownCredentialValue => formatter.write_str("known-credential-value"),
            Self::ApiKeyShape(label) => formatter.write_str(label),
        }
    }
}

/// guard が既知 credential 値として取り込む環境変数名の限定リストです。
///
/// これ以外の環境変数は読みません。値そのものは診断・ログ・[`fmt::Debug`] 出力へ
/// 一切出さず、比較の内部処理にのみ使用します。
const CREDENTIAL_ENV_NAMES: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "MOONSHOT_API_KEY",
    "KIMI_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "OPENROUTER_API_KEY",
    "OPENCODE_API_KEY",
    "NEURALWATT_API_KEY",
    "GROQ_API_KEY",
    "MISTRAL_API_KEY",
    "COHERE_API_KEY",
    "HF_TOKEN",
    "AWS_SECRET_ACCESS_KEY",
    "SLACK_BOT_TOKEN",
    "SLACK_APP_TOKEN",
];

/// 既知 credential 値として扱う最小長です。短すぎる値による通常文の過剰拒否を
/// 防ぎます。
const MIN_KNOWN_VALUE_LEN: usize = 8;

/// Longest credential, in bytes, that the shape rules and the known-value list
/// are designed to cover. A caller that keeps only a bounded window of
/// streaming text must discard more than this from the window's start before
/// showing anything: a credential cut by the window start loses its recognisable
/// opening, so only text at least this far from the start is certain to be
/// whole. See [`SecretRedactor::max_credential_len`].
pub const MAX_CREDENTIAL_BYTES: usize = 8 * 1024;

/// An owned, sanitized copy of text and the number of removed spans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedactedText {
    pub text: String,
    pub count: usize,
}

/// Matches configured credential values and deterministic credential shapes.
pub struct SecretRedactor {
    known_values: Vec<String>,
}

impl SecretRedactor {
    #[must_use]
    pub fn from_env() -> Self {
        Self::with_known_values(
            CREDENTIAL_ENV_NAMES
                .iter()
                .filter_map(|name| std::env::var(name).ok()),
        )
    }

    #[must_use]
    pub fn with_known_values(values: impl IntoIterator<Item = String>) -> Self {
        let mut known_values: Vec<_> = values
            .into_iter()
            .filter(|value| value.len() >= MIN_KNOWN_VALUE_LEN && !value.trim().is_empty())
            .flat_map(|value| {
                // Serialize only the original value, not the added spelling.
                let quoted = serde_json::Value::String(value.clone()).to_string();
                let escaped = &quoted[1..quoted.len() - 1];
                let extra = (escaped != value).then(|| escaped.to_owned());
                std::iter::once(value).chain(extra)
            })
            .collect();
        known_values.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        known_values.dedup();
        Self { known_values }
    }

    pub(crate) fn max_known_backslash_prefix(&self) -> usize {
        self.known_values
            .iter()
            .map(|spelling| spelling.len() - spelling.trim_start_matches('\\').len())
            .max()
            .unwrap_or(0)
    }

    /// The design bound [`MAX_CREDENTIAL_BYTES`], or the byte length of the
    /// longest configured credential spelling (including JSON escapes), if greater.
    #[must_use]
    pub fn max_credential_len(&self) -> usize {
        self.known_values
            .first()
            .map_or(MAX_CREDENTIAL_BYTES, |longest| {
                longest.len().max(MAX_CREDENTIAL_BYTES)
            })
    }

    /// Returns only a rule, never the matching credential.
    #[must_use]
    pub fn detect(&self, text: &str) -> Option<SecretRule> {
        detect_secret(text, &self.known_values).map(|(rule, _)| rule)
    }

    /// Redacts an owned copy. The caller's live text is never modified.
    #[must_use]
    pub fn redact(&self, text: &str) -> RedactedText {
        let merged = self.merged_spans(text);
        render(text, &merged, 0).0
    }

    /// Counts the same disjoint spans as redaction, grouped by rule. Neither the
    /// credential bytes nor their surrounding text are returned.
    #[must_use]
    pub fn redaction_counts(&self, text: &str) -> Vec<(SecretRule, usize)> {
        let mut counts: Vec<(SecretRule, usize)> = Vec::new();
        for (_, _, rule) in self.merged_spans(text) {
            if let Some((_, count)) = counts.iter_mut().find(|(found, _)| *found == rule) {
                *count += 1;
            } else {
                counts.push((rule, 1));
            }
        }
        counts
    }

    /// The disjoint, ordered byte ranges of `text` that hold a credential.
    fn merged_spans(&self, text: &str) -> Vec<(usize, usize, SecretRule)> {
        let mut spans = Vec::new();
        for known in &self.known_values {
            for (start, _) in text.match_indices(known) {
                spans.push((start, start + known.len(), SecretRule::KnownCredentialValue));
            }
        }
        for &(prefix, label, minimum, body) in PREFIX_RULES {
            collect_spans(
                text,
                |text, from, boundary| scan_prefixed(text, from, prefix, minimum, body, boundary),
                SecretRule::ApiKeyShape(label),
                &mut spans,
            );
        }
        collect_spans(
            text,
            detect_slack_token,
            SecretRule::ApiKeyShape("slack-token"),
            &mut spans,
        );
        collect_spans(text, detect_jwt, SecretRule::ApiKeyShape("jwt"), &mut spans);
        let mut offset = 0;
        while let Some(header) = detect_private_key_block(&text[offset..]) {
            let start = offset + text[offset..].find(header).expect("matched header exists");
            let label = header
                .strip_prefix("-----BEGIN ")
                .unwrap()
                .strip_suffix("-----")
                .unwrap();
            let end_marker = format!("-----END {label}-----");
            let end = text[start + header.len()..]
                .find(&end_marker)
                .map_or(text.len(), |index| {
                    start + header.len() + index + end_marker.len()
                });
            spans.push((start, end, SecretRule::ApiKeyShape("private-key-block")));
            offset = end;
        }
        // Merge overlapping matches (e.g. a configured key inside a PEM block).
        spans.sort_unstable_by_key(|(start, end, _)| (*start, std::cmp::Reverse(*end)));
        let mut merged: Vec<(usize, usize, SecretRule)> = Vec::new();
        for (start, end, rule) in spans {
            if let Some(last) = merged.last_mut()
                && start < last.1
            {
                last.1 = last.1.max(end);
            } else {
                merged.push((start, end, rule));
            }
        }
        merged
    }

    /// Like [`Self::redact`] for text that is still being written. An unfinished
    /// credential at the very end is masked too, so one never shows up in pieces:
    /// a trailing token that already opens like a credential, or a trailing run
    /// that is the beginning of a known credential value.
    #[must_use]
    pub fn redact_streaming(&self, text: &str) -> RedactedText {
        self.redact_streaming_after(text, 0)
    }

    /// Like [`Self::redact_streaming`], but returns only what follows the first
    /// `skip` bytes of `text`.
    ///
    /// The whole text is redacted first, so a credential that begins before the
    /// boundary and ends after it is masked whole and never leaves a visible
    /// remainder; the shown part then starts after such a credential. For a
    /// window whose start was cut from a longer stream, a `skip` of
    /// [`Self::max_credential_len`] leaves out every fragment of a credential
    /// whose opening was cut off, however much redaction later shortens the text.
    #[must_use]
    pub fn redact_streaming_after(&self, text: &str, skip: usize) -> RedactedText {
        let mut merged = self.merged_spans(text);
        // Check raw suffixes before replacement can hide the start of one. A
        // complete match inside an unfinished longer value must not expose the rest.
        if !merged.is_empty()
            && let Some(start) = self.known_prefix_start(text)
        {
            let first = merged.partition_point(|&(_, end, _)| end <= start);
            if let Some(&(first_start, first_end, _)) = merged.get(first)
                && (first_start > start || first_end < text.len())
            {
                let start = start.min(first_start);
                merged.truncate(first);
                merged.push((
                    start,
                    text.len(),
                    SecretRule::ApiKeyShape("partial-credential"),
                ));
                return render(text, &merged, skip.min(start)).0;
            }
        }
        let (mut redacted, mut shown_from) = render(text, &merged, skip);
        let token_start = redacted
            .text
            .char_indices()
            .rev()
            .find(|(_, character)| !is_token_character(*character))
            .map_or(0, |(index, character)| index + character.len_utf8());
        // The trailing token may start with the letters/digits of an escape.
        let mut cut = [token_start, token_start + 1, token_start + 5]
            .into_iter()
            .find(|&start| {
                redacted.text.get(start..).is_some_and(|token| {
                    STREAMING_PREFIXES
                        .iter()
                        .any(|prefix| token.starts_with(prefix))
                        && (start == token_start
                            || ends_in_non_word_escape(&redacted.text.as_bytes()[..start]))
                })
            });
        cut = cut
            .into_iter()
            .chain(self.known_prefix_start(&redacted.text))
            .min();
        if let Some(start) = cut {
            redacted.text.truncate(start);
            redacted.text.push_str("[REDACTED:partial-credential]");
            redacted.count += 1;
            // A credential that began before the boundary is shown as its marker.
            shown_from = shown_from.min(start);
        }
        redacted.text.drain(..shown_from);
        redacted
    }

    fn known_prefix_start(&self, text: &str) -> Option<usize> {
        self.known_values
            .iter()
            .filter_map(|known| known_prefix_start(text, known))
            .min()
    }

    /// Redact textual JSON payloads, including credential-shaped object keys.
    /// Callers must exclude protocol identifiers from this payload-only traversal.
    pub fn redact_json(&self, value: &mut serde_json::Value) -> usize {
        match value {
            serde_json::Value::String(text) => {
                let redacted = self.redact(text);
                *text = redacted.text;
                redacted.count
            }
            serde_json::Value::Array(values) => {
                values.iter_mut().map(|value| self.redact_json(value)).sum()
            }
            serde_json::Value::Object(values) => {
                let original = std::mem::take(values);
                let mut count = 0;
                for (key, mut value) in original {
                    let redacted = self.redact(&key);
                    count += redacted.count + self.redact_json(&mut value);
                    let mut key = redacted.text;
                    // Distinct secret keys must not collapse entries into one marker.
                    while values.contains_key(&key) {
                        key.push('_');
                    }
                    values.insert(key, value);
                }
                count
            }
            _ => 0,
        }
    }
}

impl fmt::Debug for SecretRedactor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SecretRedactor")
            .field(
                "known_values",
                &format_args!("<{} redacted>", self.known_values.len()),
            )
            .finish()
    }
}

/// `text` with the credential `spans` replaced by markers, and the offset in
/// that result where the part after the first `skip` bytes of `text` begins. A
/// credential that straddles the boundary is dropped whole.
fn render(text: &str, spans: &[(usize, usize, SecretRule)], skip: usize) -> (RedactedText, usize) {
    let mut from = skip.min(text.len());
    while !text.is_char_boundary(from) {
        from += 1;
    }
    for &(start, end, _) in spans {
        if start < from && from < end {
            from = end;
        }
    }
    let mut result = String::with_capacity(text.len());
    let mut shown_from = None;
    let mut offset = 0;
    for &(start, end, rule) in spans {
        if shown_from.is_none() && from <= start {
            let at = from.max(offset);
            result.push_str(&text[offset..at]);
            shown_from = Some(result.len());
            result.push_str(&text[at..start]);
        } else {
            result.push_str(&text[offset..start]);
        }
        result.push_str(&format!("[REDACTED:{rule}]"));
        offset = end;
    }
    if shown_from.is_none() {
        let at = from.max(offset);
        result.push_str(&text[offset..at]);
        shown_from = Some(result.len());
        result.push_str(&text[at..]);
    } else {
        result.push_str(&text[offset..]);
    }
    (
        RedactedText {
            text: result,
            count: spans.len(),
        },
        shown_from.unwrap_or_default(),
    )
}

#[derive(Clone, Copy)]
enum ShapeBoundary {
    Legacy,
    JsonEscape,
}

fn collect_spans<'a>(
    text: &'a str,
    matcher: impl Fn(&'a str, usize, ShapeBoundary) -> Option<(usize, &'a str)>,
    rule: SecretRule,
    spans: &mut Vec<(usize, usize, SecretRule)>,
) {
    // Preserve the coverage from before #998. An escape-aware match can
    // consume text that the legacy scan needed to confirm an earlier copy.
    let mut offset = 0;
    while let Some((_, matched)) = matcher(&text[offset..], 0, ShapeBoundary::Legacy) {
        let start = offset
            + text[offset..]
                .find(matched)
                .expect("matched credential exists");
        let end = start + matched.len();
        spans.push((start, end, rule));
        offset = end;
    }

    let mut offset = 0;
    while let Some((start, matched)) = matcher(text, offset, ShapeBoundary::JsonEscape) {
        let end = start + matched.len();
        // A boundary-confirmed spelling is also sensitive where it occurred
        // earlier inside a word. Visit the preceding window only once.
        for (relative, _) in text[offset..end].match_indices(matched) {
            let earlier = offset + relative;
            if earlier == start {
                break;
            }
            spans.push((earlier, earlier + matched.len(), rule));
        }
        spans.push((start, end, rule));
        offset = end;
    }
}

/// テキスト中の credential らしき値を規則と一致部分とともに返します。
///
/// 判定は deterministic（時刻・乱数非依存）で、新規 dependency を要さない
/// 手書きマッチャで構成します。過剰拒否を避けるため、いずれの規則も
/// プロバイダ接頭辞か十分な長さ・字種の双方を要求します。
fn detect_secret<'a>(text: &'a str, known_values: &'a [String]) -> Option<(SecretRule, &'a str)> {
    if let Some(matched) = detect_known_value(text, known_values) {
        return Some((SecretRule::KnownCredentialValue, matched));
    }
    detect_key_shape(text)
}

/// 既知 credential 値の完全一致（部分文字列）を検出します。返り値は既知値側を
/// 指し、呼び出し側テキストからの切り出しを行わないため、診断へ前後
/// コンテキストが紛れ込む経路を構造的に排除します。
fn detect_known_value<'a>(text: &str, known_values: &'a [String]) -> Option<&'a str> {
    known_values
        .iter()
        .find(|value| text.contains(value.as_str()))
        .map(String::as_str)
}

const fn base64url(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'
}

/// Preserve the original left context even when a scan resumes from an offset.
fn has_token_boundary(text: &str, index: usize, boundary: ShapeBoundary) -> bool {
    let before = &text.as_bytes()[..index];
    !before.last().is_some_and(u8::is_ascii_alphanumeric)
        || (matches!(boundary, ShapeBoundary::JsonEscape) && ends_in_non_word_escape(before))
}

/// Recognize a JSON escape at the end of arbitrary text, without parsing it.
fn ends_in_non_word_escape(before: &[u8]) -> bool {
    let escape_start = match before {
        [.., b'\\', b'b' | b'f' | b'n' | b'r' | b't'] => before.len() - 2,
        [.., b'\\', b'u', _, _, _, _] => {
            let hex = &before[before.len() - 4..];
            let Some(unit) = std::str::from_utf8(hex)
                .ok()
                .filter(|hex| hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
                .and_then(|hex| u16::from_str_radix(hex, 16).ok())
            else {
                return false;
            };
            // A lone surrogate is a valid escape and not an ASCII alphanumeric.
            if u8::try_from(unit).is_ok_and(|byte| byte.is_ascii_alphanumeric()) {
                return false;
            }
            before.len() - 6
        }
        _ => return false,
    };
    before[..=escape_start]
        .iter()
        .rev()
        .take_while(|&&byte| byte == b'\\')
        .count()
        % 2
        == 1
}

/// `prefix + 本体` 形状を走査します。接頭辞の直前が英数字の場合は語中の
/// 偶然一致（例: `ask-...` 中の `sk-`）なので棄却します。
fn scan_prefixed<'a>(
    text: &'a str,
    from: usize,
    prefix: &str,
    min_body: usize,
    body_char: fn(u8) -> bool,
    boundary: ShapeBoundary,
) -> Option<(usize, &'a str)> {
    for (relative, _) in text[from..].match_indices(prefix) {
        let index = from + relative;
        if !has_token_boundary(text, index, boundary) {
            continue;
        }
        let body_start = index + prefix.len();
        let body_len = text.as_bytes()[body_start..]
            .iter()
            .take_while(|&&byte| body_char(byte))
            .count();
        if body_len >= min_body {
            return Some((index, &text[index..body_start + body_len]));
        }
    }
    None
}

type Rule = (&'static str, &'static str, usize, fn(u8) -> bool);
/// Credential openings that identify an unfinished token while it streams in.
const STREAMING_PREFIXES: &[&str] = &[
    "sk-",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "AKIA",
    "AIza",
    "xox",
    "eyJ",
];

/// Fewest characters of a known value that count as a recognisable beginning.
const MIN_KNOWN_PREFIX_LEN: usize = 4;

/// Start of the longest ending of `text` that is a proper beginning of `known`.
fn known_prefix_start(text: &str, known: &str) -> Option<usize> {
    (MIN_KNOWN_PREFIX_LEN..=text.len().min(known.len() - 1))
        .rev()
        .filter(|length| known.is_char_boundary(*length))
        .find(|length| text.ends_with(&known[..*length]))
        .map(|length| text.len() - length)
}

fn is_token_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.')
}

const PREFIX_RULES: &[Rule] = &[
    ("sk-", "openai-style-key", 20, base64url),
    ("ghp_", "github-token", 30, |byte| {
        byte.is_ascii_alphanumeric()
    }),
    ("gho_", "github-token", 30, |byte| {
        byte.is_ascii_alphanumeric()
    }),
    ("ghu_", "github-token", 30, |byte| {
        byte.is_ascii_alphanumeric()
    }),
    ("ghs_", "github-token", 30, |byte| {
        byte.is_ascii_alphanumeric()
    }),
    ("ghr_", "github-token", 30, |byte| {
        byte.is_ascii_alphanumeric()
    }),
    ("github_pat_", "github-pat", 22, base64url),
    ("AKIA", "aws-access-key-id", 16, |byte| {
        byte.is_ascii_uppercase() || byte.is_ascii_digit()
    }),
    ("AIza", "google-api-key", 30, base64url),
];

fn detect_key_shape(text: &str) -> Option<(SecretRule, &str)> {
    for (prefix, label, min_body, body_char) in PREFIX_RULES {
        if let Some((_, matched)) = scan_prefixed(
            text,
            0,
            prefix,
            *min_body,
            *body_char,
            ShapeBoundary::JsonEscape,
        ) {
            return Some((SecretRule::ApiKeyShape(label), matched));
        }
    }
    if let Some((_, matched)) = detect_slack_token(text, 0, ShapeBoundary::JsonEscape) {
        return Some((SecretRule::ApiKeyShape("slack-token"), matched));
    }
    if let Some(matched) = detect_private_key_block(text) {
        return Some((SecretRule::ApiKeyShape("private-key-block"), matched));
    }
    if let Some((_, matched)) = detect_jwt(text, 0, ShapeBoundary::JsonEscape) {
        return Some((SecretRule::ApiKeyShape("jwt"), matched));
    }
    None
}

/// Slack token 形状 `xox[baprs]-...` を検出します。
fn detect_slack_token(text: &str, from: usize, boundary: ShapeBoundary) -> Option<(usize, &str)> {
    for (relative, _) in text[from..].match_indices("xox") {
        let index = from + relative;
        if !has_token_boundary(text, index, boundary) {
            continue;
        }
        let bytes = &text.as_bytes()[index..];
        let body_start = index + 5;
        if !(bytes.len() > 5
            && matches!(bytes[3], b'b' | b'a' | b'p' | b'r' | b's')
            && bytes[4] == b'-')
        {
            continue;
        }
        let body_len = text.as_bytes()[body_start..]
            .iter()
            .take_while(|&&byte| byte.is_ascii_alphanumeric() || byte == b'-')
            .count();
        if body_len >= 10 {
            return Some((index, &text[index..body_start + body_len]));
        }
    }
    None
}

/// PEM 等の private key block ヘッダを検出します。過剰拒否を避けるため PEM
/// label 形状（`-----BEGIN ` の後は英大文字・数字・空白のみ）を要求し、
/// 一致部分は鍵本体ではなくヘッダのみとします。
fn detect_private_key_block(text: &str) -> Option<&str> {
    for (index, _) in text.match_indices("-----BEGIN ") {
        let rest = &text[index..];
        let window = &rest[..rest.floor_char_boundary(rest.len().min(80))];
        let label_and_key = &window["-----BEGIN ".len()..];
        let Some(key_at) = label_and_key.find("PRIVATE KEY") else {
            continue;
        };
        let label = &label_and_key[..key_at];
        if !label
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b' ')
        {
            continue;
        }
        let tail = &label_and_key[key_at + "PRIVATE KEY".len()..];
        let end = if tail.starts_with(" BLOCK-----") {
            key_at + "PRIVATE KEY BLOCK-----".len()
        } else if tail.starts_with("-----") {
            key_at + "PRIVATE KEY-----".len()
        } else {
            continue;
        };
        return Some(&rest[.."-----BEGIN ".len() + end]);
    }
    None
}

/// JWT 形状（`eyJ` 始まりの三区分 base64url）を検出します。
fn detect_jwt(text: &str, from: usize, boundary: ShapeBoundary) -> Option<(usize, &str)> {
    for (relative, _) in text[from..].match_indices("eyJ") {
        let index = from + relative;
        if !has_token_boundary(text, index, boundary) {
            continue;
        }
        let bytes = &text.as_bytes()[index..];
        let take = |from: usize| -> usize {
            bytes[from..]
                .iter()
                .take_while(|&&byte| base64url(byte))
                .count()
        };
        let first = take(0);
        if first < 10 || bytes.get(first) != Some(&b'.') {
            continue;
        }
        let second = take(first + 1);
        if second < 16 || bytes.get(first + 1 + second) != Some(&b'.') {
            continue;
        }
        let third = take(first + second + 2);
        if third < 16 {
            continue;
        }
        return Some((index, &text[index..index + first + second + third + 2]));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    const JWT_SHAPED: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJVadQssw5c";
    const KNOWN_VALUE: &str = "evorch-known-credential-fixture-value-0123456789";

    #[test]
    fn detect_rejects_representative_api_key_shapes() {
        // Given: 代表的な credential 形状を本文へ混入させたテキスト
        let cases: [(&str, &str, SecretRule); 7] = [
            (
                "leak: sk-test-evorch-9f8e7d6c5b4a3f2e1d",
                "sk-test-evorch-9f8e7d6c5b4a3f2e1d",
                SecretRule::ApiKeyShape("openai-style-key"),
            ),
            (
                "key=sk-ant-api03-aaaa-bbbb-cccc-dddd-eeee",
                "sk-ant-api03-aaaa-bbbb-cccc-dddd-eeee",
                SecretRule::ApiKeyShape("openai-style-key"),
            ),
            (
                "token ghp_0123456789abcdefghijklmnopqrstuvwxyz end",
                "ghp_0123456789abcdefghijklmnopqrstuvwxyz",
                SecretRule::ApiKeyShape("github-token"),
            ),
            (
                "bearer github_pat_11ABCDEFGH_ijklmnopqrstuvwxyz",
                "github_pat_11ABCDEFGH_ijklmnopqrstuvwxyz",
                SecretRule::ApiKeyShape("github-pat"),
            ),
            (
                "slack xoxb-1234-5678-abcdefgh",
                "xoxb-1234-5678-abcdefgh",
                SecretRule::ApiKeyShape("slack-token"),
            ),
            (
                "aws AKIAIOSFODNN7EXAMPLE",
                "AKIAIOSFODNN7EXAMPLE",
                SecretRule::ApiKeyShape("aws-access-key-id"),
            ),
            (
                "google AIzaSyAbcdefghijklmnopqrstuvwxyz01234567",
                "AIzaSyAbcdefghijklmnopqrstuvwxyz01234567",
                SecretRule::ApiKeyShape("google-api-key"),
            ),
        ];

        // When / Then: 各形状が規則ラベル付きで検出される
        for (text, matched, rule) in cases {
            assert_eq!(
                detect_secret(text, &[]),
                Some((rule, matched)),
                "text: {text}"
            );
        }
        let jwt = format!("auth: {JWT_SHAPED}");
        assert_eq!(
            detect_secret(&jwt, &[]),
            Some((SecretRule::ApiKeyShape("jwt"), JWT_SHAPED))
        );
        assert_eq!(
            detect_secret("-----BEGIN PRIVATE KEY-----\nMIIB", &[]),
            Some((
                SecretRule::ApiKeyShape("private-key-block"),
                "-----BEGIN PRIVATE KEY-----"
            ))
        );
    }

    #[test]
    fn detect_ignores_normal_prose_and_short_tokens() {
        // Given: 通常文と credential に見えるが規則を満たさない文字列群
        let negatives = [
            "hello, this is a normal message",
            "これは通常の日本語の文章です。環境変数 OPENAI_API_KEY を設定してください。",
            "abc12345",
            "ghp_short",
            "sk-x",
            "ask-this-boundary-must-not-trip-the-guard-0123456789abcdef",
            "123e4567-e89b-12d3-a456-426614174000",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4",
            "a fragment eyJhbGciOiJIUzI1NiIs without dot segments",
            "-----BEGIN CERTIFICATE-----\nMIIB",
            "-----BEGIN not-a-pem private key-----",
            "wordAKIAIOSFODNN7EXAMPLE",
            "xsk-test-evorch-9f8e7d6c5b4a3f2e1d",
        ];

        // When / Then: いずれも検出されない
        for text in negatives {
            assert_eq!(detect_secret(text, &[]), None, "text: {text}");
        }
    }

    #[test]
    fn known_values_reject_exact_occurrence_and_never_leak_into_debug() {
        // Given: 既知 credential 値を注入した guard
        let guard = SecretRedactor::with_known_values([KNOWN_VALUE.to_owned(), "short".to_owned()]);

        // When / Then: 既知値の含有を known-credential-value 規則で検出する
        let text = format!("prefix {KNOWN_VALUE} suffix");
        let Some((rule, matched)) = detect_secret(&text, &guard.known_values) else {
            panic!("known credential value must be detected");
        };
        assert_eq!(rule, SecretRule::KnownCredentialValue);
        assert_eq!(matched, KNOWN_VALUE);
        // 最小長未満の既知値は過剰拒否防止のため取り込まない
        assert_eq!(detect_secret("note: short", &guard.known_values), None);

        // And: Debug 出力に値本体が現れない（数のみ）
        let debug = format!("{guard:?}");
        assert!(debug.contains("<1 redacted>"));
        assert!(!debug.contains(KNOWN_VALUE));
    }
}

#[cfg(test)]
#[test]
fn json_escaped_known_values_are_protected_in_console_text() {
    let value = "synthetic\nknown \"value\" \\ with \u{0001}";
    let guard = SecretRedactor::with_known_values([
        value.to_owned(),
        "a\u{0001}".to_owned(),
        "\n\t\r\n\t\r\n\t\r".to_owned(),
        value.to_owned(),
    ]);
    let object = serde_json::json!({ (value): [value] });
    let input = format!("before {value} {object} after\n");
    let marker = "[REDACTED:known-credential-value]";
    let expected = format!("before {marker} {{\"{marker}\":[\"{marker}\"]}} after\n");
    assert!(
        guard.redact(&input).text == expected,
        "the once-escaped known value must not survive in either key or value"
    );
    assert_eq!(
        guard.detect(&object.to_string()),
        Some(SecretRule::KnownCredentialValue)
    );
    assert_eq!(
        guard.redaction_counts(&input),
        [(SecretRule::KnownCredentialValue, 3)]
    );
    let safe = redact_text_to_fixed_point(&guard, &input);
    assert!(safe.text == expected && safe.replacements == 3 && !safe.omitted);
    assert_eq!(
        guard.known_values.len(),
        2,
        "origins and spellings must be deduplicated"
    );
    for ordinary in [r"a\u0001", r"\n\t\r\n\t\r\n\t\r"] {
        assert_eq!(guard.detect(ordinary), None);
    }
    // Exercise the backslash itself, so no unescaped candidate is a substring.
    let once = serde_json::to_string(value).unwrap();
    let twice = serde_json::to_string(&once[1..once.len() - 1]).unwrap();
    assert_eq!(guard.detect(&twice), None);
}

#[cfg(test)]
#[test]
fn a_confirmed_shape_also_masks_the_earlier_identical_spelling() {
    let guard = SecretRedactor::with_known_values([]);
    let sample = ["gh", "p_", &"G".repeat(36)].concat();
    let word = format!("word{sample}");
    let rule = SecretRule::ApiKeyShape("github-token");
    assert_eq!(guard.detect(&word), None);
    assert!(guard.redact(&word).text == word);

    let input = format!("{word} other {sample}!");
    let expected = "word[REDACTED:github-token] other [REDACTED:github-token]!";
    assert_eq!(guard.detect(&input), Some(rule));
    assert!(
        guard.redact(&input).text == expected,
        "a confirmed spelling was left visible earlier in the result"
    );
    assert_eq!(guard.redaction_counts(&input), [(rule, 2)]);
    let shown = guard.redact_streaming_after(&input, "word".len() + 5);
    assert!(shown.text == " other [REDACTED:github-token]!" && shown.count == 2);
}

#[cfg(test)]
#[test]
fn token_shapes_use_the_same_escaped_boundary_for_detection_and_replacement() {
    let guard = SecretRedactor::with_known_values([]);
    let github = ["gh", "p_", &"G".repeat(36)].concat();
    let slack = ["xo", "xb-", &"S".repeat(20)].concat();
    let jwt = format!(
        "ey{}{}.{}.{}",
        'J',
        "A".repeat(12),
        "B".repeat(18),
        "C".repeat(20)
    );
    for (sample, label) in [
        (github, "github-token"),
        (slack, "slack-token"),
        (jwt, "jwt"),
    ] {
        let rule = SecretRule::ApiKeyShape(label);
        let marker = format!("[REDACTED:{label}]");
        for escape in [
            r"\b", r"\f", r"\n", r"\r", r"\t", r"\u000A", r"\uD800", r"\\\n",
        ] {
            let input = format!(r#""{escape}{sample}""#);
            assert_eq!(guard.detect(&input), Some(rule));
            assert_eq!(guard.redaction_counts(&input), [(rule, 1)]);
            assert!(guard.redact(&input).text == format!(r#""{escape}{marker}""#));
        }
        for ordinary in [
            "word", r"\\n", r"\\u000a", r"\q", r"\u000g", r"\u000", r"\u0041", r"\u0039",
        ] {
            let input = format!(r#""{ordinary}{sample}""#);
            assert!(guard.detect(&input).is_none() && guard.redaction_counts(&input).is_empty());
            assert!(guard.redact(&input).text == input);
        }
        // Once the spelling is confirmed at a valid boundary, mask its earlier copy too.
        let input = format!(r"word{sample} \n{sample}\t{sample}\u001F{sample}!");
        let expected = format!(r"word{marker} \n{marker}\t{marker}\u001F{marker}!");
        assert!(guard.redact(&input).text == expected);
        assert_eq!(guard.redaction_counts(&input), [(rule, 4)]);
    }
    // Without a delimiter the two bodies form one continuous match.
    let access_key = ["AK", "IA", &"A".repeat(16)].concat();
    let input = format!("{access_key}{access_key}");
    assert_eq!(guard.redact(&input).count, 1);
}

#[cfg(test)]
#[test]
fn streaming_hides_escaped_partials_and_matches_across_skip() {
    let value = "opaque\nfixture\\with-controls";
    let guard = SecretRedactor::with_known_values([value.to_owned()]);
    for prefix in [r"\n", r"\u001f", r"\uDFFF", r"\\\t"] {
        let partial = ["gh", "p_", "abc"].concat();
        let text = format!("{prefix}{partial}");
        let shown = guard.redact_streaming_after(&text, prefix.len() + 5);
        assert!(shown.text == "[REDACTED:partial-credential]" && shown.count == 1);
        let complete = format!("{text}{} tail", "A".repeat(36));
        let shown = guard.redact_streaming_after(&complete, prefix.len() + 5);
        assert!(shown.text == " tail" && shown.count == 1);
    }
    for ordinary in [r"\\n", r"\u00ZZ", r"\u0030", r"\u005", "word", "file."] {
        let partial = format!("{ordinary}{}{}abc", "gh", "p_");
        let shown = guard.redact_streaming(&partial);
        assert!(shown.text == partial && shown.count == 0);
    }
    for input in [r#"before "opaque\nfixture"#, "before opaque\nfixt"] {
        let shown = guard.redact_streaming(input);
        assert!(shown.text.starts_with("before ") && !shown.text.contains("opaque"));
        let shown = guard.redact_streaming_after(input, input.len() - 3);
        assert!(shown.text == "[REDACTED:partial-credential]" && shown.count == 1);
    }
    let complete = serde_json::to_string(value).unwrap();
    let shown = guard.redact_streaming_after(&complete, 10);
    assert!(shown.text == "\"" && shown.count == 1);

    let overlapping =
        SecretRedactor::with_known_values(["opaque\nfi".to_owned(), value.to_owned()]);
    let partial = r"opaque\nfixture";
    let shown = overlapping.redact_streaming_after(partial, 12);
    assert!(shown.text == "[REDACTED:partial-credential]");
}

#[cfg(test)]
mod redaction_tests;
