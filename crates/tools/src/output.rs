//! Bounded tool output and temporary, redacted artifacts.
//!
//! A fixed number of independently locked slots bounds disk use across restarts
//! and processes. Replacing a slot removes at most one bounded file. Paths carry
//! unique IDs, so an expired reference never silently reads another command's log.
//! The ring cursor is stored under the root and locked across processes: a new
//! process must not start over at slot zero and expire a freshly returned path.
#[cfg(unix)]
use std::ffi::OsStr;
use std::fs::File;
#[cfg(unix)]
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

use crate::ToolResult;
use secret_guard::SecretRedactor;

pub const PREVIEW_BYTES: usize = 16 * 1024;
pub const PREVIEW_LINES: usize = 300;
pub const CAPTURE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_RESULT_IMAGES: usize = 4;
/// Largest text a `run_js` program gets whole when the model's copy was cut to a
/// preview. It is held in memory only, for the duration of the call.
pub const FULL_CONTENT_BYTES: usize = 1024 * 1024;
const SLOTS: usize = 64;
const TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const MARKER: &str = "\n[Output artifact: ";
const RESULT_BYTES: usize = PREVIEW_BYTES + 2048;
const RESULT_LINES: usize = PREVIEW_LINES + 8;

#[cfg(test)]
#[path = "output_physical_tests.rs"]
mod physical_tests;

pub(crate) fn artifact_path(result: &ToolResult) -> Option<&str> {
    result
        .detail
        .as_ref()?
        .get("output_artifact")?
        .get("path")?
        .as_str()
}

/// Keeps an initial bounded artifact and a bounded tail while draining all bytes.
#[derive(Debug)]
pub(crate) struct Capture {
    pub(crate) bytes: u64,
    prefix: Vec<u8>,
    tail: Vec<u8>,
    overlap: Vec<u8>,
    context_limit: usize,
}
impl Default for Capture {
    fn default() -> Self {
        Self {
            bytes: 0,
            prefix: Vec::new(),
            tail: Vec::new(),
            overlap: Vec::new(),
            context_limit: SecretRedactor::from_env()
                .max_credential_len()
                .saturating_add(4),
        }
    }
}
impl Capture {
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.bytes = self.bytes.saturating_add(bytes.len() as u64);
        let available = CAPTURE_BYTES.saturating_sub(self.prefix.len());
        let keep = bytes.len().min(available);
        self.prefix.extend_from_slice(&bytes[..keep]);
        let context = (bytes.len() - keep).min(self.context_limit - self.overlap.len());
        self.overlap.extend_from_slice(&bytes[keep..keep + context]);
        if bytes.len() >= PREVIEW_BYTES {
            self.tail.clear();
            self.tail
                .extend_from_slice(&bytes[bytes.len() - PREVIEW_BYTES..]);
        } else {
            let excess = (self.tail.len() + bytes.len()).saturating_sub(PREVIEW_BYTES);
            self.tail.drain(..excess);
            self.tail.extend_from_slice(bytes);
        }
    }
    pub(crate) fn append(&mut self, other: &Self) {
        if other.bytes == 0 {
            return;
        }
        if self.bytes > 0 && self.tail.last() != Some(&b'\n') {
            self.push(b"\n");
        }
        let before = self.bytes;
        self.push(&other.prefix);
        self.push(&other.overlap);
        self.bytes = before.saturating_add(other.bytes);
        if other.bytes > other.prefix.len() as u64 {
            self.tail.clone_from(&other.tail);
        }
    }
    pub(crate) fn finish(self) -> ToolResult {
        self.finish_with_agent_capture(None, false).0
    }

    fn finish_with_agent_capture(
        self,
        source: Option<&ToolResult>,
        escape_structured_markers: bool,
    ) -> (ToolResult, Option<ToolResult>) {
        let text = String::from_utf8_lossy(&self.prefix);
        let truncated = self.bytes > self.prefix.len() as u64;
        let large = truncated || text.len() > PREVIEW_BYTES || text.lines().count() > PREVIEW_LINES;
        let redactor = SecretRedactor::from_env();
        let projected = truncated.then(|| {
            secret_guard::project_window(
                &redactor,
                "",
                &text,
                &String::from_utf8_lossy(&self.overlap),
            )
        });
        let safe = match &projected {
            Some(safe) => secret_guard::RedactedText {
                text: safe.text.clone(),
                count: safe.replacements,
            },
            None => redactor.redact(&text),
        };
        if !large {
            let mut result = ToolResult::success(safe.text);
            result.note_agent_redactions(safe.count > 0);
            return (result, None);
        }
        let structured =
            source.and_then(|source| source.redacted_structured_text(&redactor, false));
        let (input, earlier, omitted) = match &structured {
            Some((text, count, omitted)) => (text.as_str(), *count, *omitted),
            None => (
                safe.text.as_str(),
                safe.count,
                projected.as_ref().is_some_and(|p| p.omitted),
            ),
        };
        let end = input.floor_char_boundary(input.len().min(CAPTURE_BYTES));
        let checked = crate::result::redact_agent_text(&redactor, &input[..end]);
        let omitted = checked.omitted || omitted;
        let complete = !truncated && end == input.len() && !omitted;
        let mut live = artifact_result(
            &checked.text,
            &safe.text,
            self.bytes,
            complete,
            earlier + checked.replacements,
        );
        if complete && checked.text.len() <= FULL_CONTENT_BYTES {
            live.set_whole_text(checked.text.clone());
        }
        live.note_agent_omission(omitted);
        // Control-marker escaping is for presentation, not a reason to change
        // the bytes or metadata of an otherwise unchanged artifact.
        let escaped = source
            .filter(|_| escape_structured_markers)
            .and_then(|source| source.redacted_structured_text(&redactor, true))
            .filter(|(text, _, _)| text != input)
            .map(|(text, replacements, omitted)| {
                let end = text.floor_char_boundary(text.len().min(CAPTURE_BYTES));
                let safe = crate::result::redact_agent_text(&redactor, &text[..end]);
                let complete = end == text.len() && !omitted && !safe.omitted;
                (safe, replacements, complete)
            });
        let agent_text = escaped
            .as_ref()
            .map_or(&checked.text, |(safe, ..)| &safe.text);
        let agent = (agent_text != &safe.text).then(|| {
            let mut agent = live.clone();
            let preview_len = tail_preview(&safe.text).len();
            agent
                .content
                .replace_range(..preview_len, tail_preview(agent_text));
            if let Some((safe, replacements, fully_escaped)) = &escaped {
                agent.note_agent_redactions(*replacements > 0 || safe.replacements > 0);
                agent.note_agent_omission(safe.omitted);
                if complete && *fully_escaped && safe.text.len() <= FULL_CONTENT_BYTES {
                    agent.set_whole_text(safe.text.clone());
                } else if let Some(only) = &mut agent.runtime_only {
                    only.whole_text = None;
                }
            }
            agent
        });
        (live, agent)
    }
}

#[cfg(test)]
#[test]
fn physical_window_capture_artifact() {
    let (first, last) = ("orchard-", "thermometer");
    let value = [first, last].concat();
    if !crate::physical_window_tests::with_known_value(
        module_path!(),
        "physical_window_capture_artifact",
        &value,
    ) {
        return;
    }
    let padding = "x".repeat(CAPTURE_BYTES - first.len() - 1);
    let mut capture = Capture::default();
    capture.push(padding.as_bytes());
    capture.push(b" ");
    capture.push(first.as_bytes());
    capture.push(last.as_bytes());
    let started = Instant::now();
    let result = capture.finish();
    eprintln!("capture finish: {} ms", started.elapsed().as_millis());
    let path = artifact_path(&result).expect("capture artifact");
    let saved = std::fs::read(path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(
        !saved.ends_with(first.as_bytes()),
        "artifact ends with fragment"
    );
    assert!(!result.content.contains(first), "preview contains fragment");
    assert!(
        result.has_agent_redactions(),
        "capture did not note projection"
    );
    let detail = &result.detail.unwrap()["output_artifact"];
    assert!(detail["original_bytes"].as_u64() == Some((CAPTURE_BYTES + last.len()) as u64));
    assert!(detail["saved_bytes"].as_u64() == Some(saved.len() as u64));
    assert!(detail["complete"].as_bool() == Some(false));
}

#[cfg(test)]
#[test]
fn artifact_only_replacement_still_marks_the_returned_capture() {
    let fixture = ["gh", "p_", &"a".repeat(36)].concat();
    let mut capture = Capture::default();
    capture.push(format!("{fixture}\n{}", "safe output\n".repeat(1500)).as_bytes());
    let result = capture.finish();
    assert!(result.has_agent_redactions());
    assert!(!result.content.contains(&fixture) && !result.content.contains("[REDACTED:"));
    let detail = result.detail.as_ref().unwrap();
    let path = detail["output_artifact"]["path"].as_str().unwrap();
    let saved = std::fs::read_to_string(path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(!saved.contains(&fixture));
    assert!(saved.starts_with("[REDACTED:github-token]\n"));
}

#[cfg(test)]
#[test]
fn limiter_keeps_the_live_capture_but_protects_the_agent_artifact_and_whole_text() {
    let first = ["AK", "IA", &"A".repeat(16)].concat();
    let second = ["gh", "o_", &"b".repeat(36)].concat();
    let plain = ToolResult::success(format!("{first}{second}\n{}", "data\n".repeat(600)));
    let structured = |separator: &str| {
        let mut result = ToolResult::success(
            serde_json::json!({"aaa_padding":"data".repeat(6000),"answer":format!("{separator}{second}")})
                .to_string(),
        );
        result.mark_structured_tail();
        result
    };
    for (source, redactions, separate, live_contains_second) in [
        // The plain case still needs a second pass after the first replacement.
        (plain, 2, true, None),
        (structured("\n"), 1, false, Some(false)),
        (structured(r"\n"), 1, true, Some(true)),
    ] {
        let legacy = SecretRedactor::from_env().redact(&source.content);
        let artifact_path = |result: &ToolResult| {
            result.detail.as_ref().unwrap()["output_artifact"]["path"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let mut limited = limit_result(source);
        let live_path = artifact_path(&limited);
        let detail = &limited.detail.as_ref().unwrap()["output_artifact"];
        let saved = std::fs::read_to_string(&live_path).unwrap();
        assert_eq!(detail["saved_bytes"], saved.len());
        assert_eq!(detail["redactions"], redactions);
        assert!(limited.content.starts_with(tail_preview(&legacy.text)));
        if let Some(visible) = live_contains_second {
            assert_eq!(legacy.count, usize::from(!visible));
            assert_eq!(limited.content.contains(&second), visible);
        }
        assert!(
            limited
                .content
                .contains(&format!("redacted spans: {redactions}."))
        );
        assert!(
            limited
                .content
                .contains(&format!("captured {} of", saved.len()))
        );
        assert_eq!(limited.use_agent_capture(), separate);
        let agent_path = artifact_path(&limited);
        assert_eq!(agent_path, live_path);
        std::fs::remove_file(live_path).unwrap();
        assert!(!saved.contains(&first) && !saved.contains(&second));
        assert!(saved.contains("[REDACTED:github-token]"));
        if live_contains_second.is_some() {
            assert!(!limited.content.contains(&second));
            assert!(limited.content.contains("[REDACTED:github-token]"));
        }
        assert!(limited.whole_text().is_some_and(|whole| whole == saved));
        assert!(limited.has_agent_redactions());
    }
}

#[cfg(test)]
#[test]
fn expansion_after_redaction_uses_the_existing_agent_output_ceiling() {
    let fixture = ["AK", "IA", &"A".repeat(16)].concat();
    let original = format!("{fixture} ").repeat(840);
    assert!(!exceeds_result_limit(&original));
    let original_bytes = original.len();
    let result = ToolResult::success(original)
        .with_detail(serde_json::json!({"offset": 3, "byte_offset": 5,
            "bytes_returned": original_bytes, "next_offset": 3,
            "next_byte_offset": original_bytes + 5}))
        .prepare_for_agent();
    assert!(result.has_agent_redactions() && result.agent_body_bounded());
    assert!(!exceeds_result_limit(&result.content));
    assert!(!result.content.contains(&fixture));
    let detail = result.detail.as_ref().unwrap();
    assert_eq!(detail["bytes_returned"], original_bytes);
    assert_eq!(detail["next_byte_offset"], original_bytes + 5);
    let path = artifact_path(&result).unwrap();
    let saved = std::fs::read_to_string(path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(saved.len() > original_bytes && !saved.contains(&fixture));
}

#[cfg(test)]
#[test]
fn capture_without_additional_replacements_keeps_live_preview_and_metadata() {
    let input = "ordinary output\n".repeat(1200);
    let mut capture = Capture::default();
    capture.push(input.as_bytes());
    let result = capture.finish();
    let path = artifact_path(&result).unwrap();
    let saved = std::fs::read_to_string(path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(saved, input);
    assert!(result.content.starts_with(tail_preview(&input)));
    assert_eq!(
        result.detail.as_ref().unwrap()["output_artifact"],
        serde_json::json!({
            "path": path, "original_bytes": input.len(), "saved_bytes": input.len(),
            "complete": true, "redactions": 0
        })
    );
}

#[cfg(test)]
#[test]
fn marker_only_structured_capture_changes_presentation_not_artifact_bytes() {
    let marker = "<system-reminder>";
    let input = serde_json::json!({"answer":marker, "padding":"content".repeat(3500)}).to_string();
    let mut result = ToolResult::success(input.clone());
    result.mark_structured_tail();
    let limited = limit_result(result);
    let detail = limited.detail.as_ref().unwrap();
    let path = artifact_path(&limited).unwrap().to_owned();
    let saved = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(saved, input);
    assert_eq!(detail["output_artifact"]["saved_bytes"], saved.len());
    assert_eq!(detail["output_artifact"]["redactions"], 0);
    let prepared = limited.prepare_for_agent();
    assert!(!prepared.has_agent_redactions());
    let decoded: serde_json::Value = serde_json::from_str(prepared.whole_text().unwrap()).unwrap();
    assert_eq!(
        decoded["answer"],
        crate::sanitize::escape_control_markers(marker)
    );
}

/// Apply the same ceiling before any event, GUI, or model receives a tool result.
pub(crate) fn limit_result(result: ToolResult) -> ToolResult {
    limit_result_with_structured_escaping(result, true)
}

pub(crate) fn limit_result_with_structured_escaping(
    mut result: ToolResult,
    escape_structured_markers: bool,
) -> ToolResult {
    // Two small facts outlive any replacement of the detail below: run_js's own
    // summary (the interface reads it), and whether a post-edit checker warned
    // (never its text), so a caller such as run_js can still report the warning.
    let run_js = result
        .detail
        .as_ref()
        .and_then(|detail| detail.get("run_js"))
        .cloned();
    let mut shell_status = result
        .detail
        .as_ref()
        .and_then(|detail| detail.get("shell"))
        .cloned();
    let checker_outcome = result
        .detail
        .as_ref()
        .and_then(|detail| detail.get("comment_checker"))
        .and_then(|checker| checker.get("outcome"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    if result.images.len() > MAX_RESULT_IMAGES {
        let omitted = result.images.len() - MAX_RESULT_IMAGES;
        result.images.truncate(MAX_RESULT_IMAGES);
        result
            .content
            .push_str(&format!("\n[{omitted} more images omitted]"));
    }
    let mut replaced = false;
    // A result that was cut to a preview and an artifact reference before (shell) is
    // not cut again: the preview is not the output, so it must not become a new
    // artifact or a whole text, and its reference must keep pointing at the output.
    let already_cut = result
        .detail
        .as_ref()
        .is_some_and(|detail| detail.get("output_artifact").is_some());
    if exceeds_delivery_limit(&result) {
        if already_cut {
            // Only a long reference can push it over the ceiling. Drop the head of the
            // preview, so the reference at its end survives.
            let kept = tail_preview(&result.content);
            if kept.len() < result.content.len() {
                // The status header was at the start: say it is gone, in the detail that
                // stays and in the copy a rebuilt detail gets.
                for status in result
                    .detail
                    .as_mut()
                    .and_then(|detail| detail.get_mut("shell"))
                    .into_iter()
                    .chain(shell_status.as_mut())
                {
                    status["header"] = serde_json::json!(false);
                }
            }
            result.content = kept.to_owned();
        } else {
            let mut capture = Capture::default();
            capture.push(result.content.as_bytes());
            let (limited, agent_capture) =
                capture.finish_with_agent_capture(Some(&result), escape_structured_markers);
            result.note_agent_redactions(limited.has_agent_redactions());
            if let Some(whole) = limited.whole_text() {
                result.set_whole_text(whole.to_owned());
            }
            result.content = limited.content;
            result.detail = limited.detail;
            result.set_agent_capture(agent_capture);
            replaced = true;
        }
        result.clear_structured_tail();
    }
    // Structured output from external tools must not bypass the text ceiling.
    if result
        .detail
        .as_ref()
        .is_some_and(|value| value.to_string().len() > PREVIEW_BYTES)
    {
        result.detail =
            Some(serde_json::json!({"detail_omitted": "structured output exceeded 16 KiB"}));
        replaced = true;
    }
    if replaced {
        if let Some(run_js) = run_js {
            result.detail.get_or_insert_with(|| serde_json::json!({}))["run_js"] = run_js;
        }
        if let Some(shell_status) = shell_status {
            result.detail.get_or_insert_with(|| serde_json::json!({}))["shell"] = shell_status;
        }
        if let Some(outcome) = checker_outcome {
            result.detail.get_or_insert_with(|| serde_json::json!({}))["comment_checker"] =
                serde_json::json!({"outcome": outcome});
        }
    }
    result
}

fn exceeds_result_limit(text: &str) -> bool {
    text.len() > RESULT_BYTES || text.lines().count() > RESULT_LINES
}

pub(crate) fn exceeds_delivery_limit(result: &ToolResult) -> bool {
    let body = &result.content;
    match result.retry_notice() {
        // Test the same budget as delivery, but capture only the first
        // attempt's output; the explanation is not part of that output.
        Some(notice) => retry_preview(body, notice).len() < body.len(),
        None => exceeds_result_limit(body),
    }
}

fn retry_preview<'a>(body: &'a str, notice: &str) -> &'a str {
    tail_within(body, RESULT_BYTES - notice.len() - 1, RESULT_LINES - 2)
}

pub(crate) fn with_retry_notice(preview: &str, notice: &str) -> String {
    // Trim only the displayed preview, not the stored artifact. Leave the
    // artifact reference at the end where readers expect it.
    let kept = retry_preview(preview, notice);
    if let Some(reference) = artifact_reference(kept) {
        let before = &kept[..kept.len() - reference.len()];
        format!("{before}{notice}\n{reference}")
    } else {
        format!("{kept}\n{notice}")
    }
}

pub(crate) fn artifact_result(
    text: &str,
    tail: &str,
    original_bytes: u64,
    complete: bool,
    redactions: usize,
) -> ToolResult {
    let end = text.floor_char_boundary(text.len().min(CAPTURE_BYTES));
    let safe = crate::result::redact_agent_text(&SecretRedactor::from_env(), &text[..end]);
    let complete = complete && end == text.len() && !safe.omitted;
    let redactions = redactions + safe.replacements;
    let saved = output_root().and_then(|root| store().save(&root, &safe.text));
    let preview = tail_preview(tail);
    let (notice, path, saved_bytes, complete) = match saved {
        Ok((path, bytes)) => {
            let complete = complete && bytes == safe.text.len();
            let status = if complete {
                "complete"
            } else {
                "prefix only: capture limit reached; preview is the end of the captured prefix"
            };
            (
                format!(
                    "{MARKER}{}; captured {bytes} of {original_bytes} bytes; {status}; redacted spans: {redactions}. Use read with offset/limit or grep. Temporary logs can expire.]",
                    path.display()
                ),
                Some(path),
                bytes,
                complete,
            )
        }
        Err(error) => (
            format!(
                "\n[Output truncated; {original_bytes} bytes produced. Artifact unavailable: {error}]"
            ),
            None,
            0,
            false,
        ),
    };
    let mut result = ToolResult::success(format!("{preview}{notice}")).with_detail(serde_json::json!({
        "output_artifact": {"path": path, "original_bytes": original_bytes, "saved_bytes": saved_bytes, "complete": complete, "redactions": redactions}
    }));
    result.note_agent_redactions(redactions > 0);
    result.note_agent_omission(safe.omitted);
    result
}

/// The largest length per text at which all `lengths` fit in `budget`, so
/// short texts leave their unused share to long ones. `usize::MAX` when all of
/// them fit uncut.
pub(crate) fn shared_cap(mut lengths: Vec<usize>, budget: usize) -> usize {
    lengths.sort_unstable();
    let mut remaining = budget;
    for (fitted, &length) in lengths.iter().enumerate() {
        let share = remaining / (lengths.len() - fitted);
        if length > share {
            return share;
        }
        remaining -= length;
    }
    usize::MAX
}

fn tail_preview(text: &str) -> &str {
    tail_within(text, PREVIEW_BYTES, PREVIEW_LINES)
}

fn tail_within(text: &str, bytes: usize, newlines: usize) -> &str {
    let mut start = text.len().saturating_sub(bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let text = &text[start..];
    let mut count = 0;
    for (index, ch) in text.char_indices().rev() {
        if ch == '\n' {
            count += 1;
        }
        if count > newlines {
            return &text[index + 1..];
        }
    }
    text
}

/// Extract a self-contained artifact reference for shell job metadata.
pub fn artifact_reference(text: &str) -> Option<&str> {
    let index = text.rfind(MARKER)?;
    text.ends_with(']').then_some(&text[index + 1..])
}

struct OutputStore;
fn store() -> &'static OutputStore {
    &OutputStore
}

#[cfg(unix)]
fn root_from(base: Option<&OsStr>, euid: u32) -> io::Result<PathBuf> {
    let base = Path::new(
        base.filter(|value| !value.is_empty())
            .unwrap_or(OsStr::new("/var/tmp")),
    );
    if !base.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "EVORCH_OUTPUT_DIR must be an absolute path",
        ));
    }
    Ok(base.join(format!("evorch-output-{euid}")))
}

/// Where [`output_root`] is, without creating it or starting its cleanup: for a screen that
/// only names the path.
pub fn output_root_path() -> io::Result<PathBuf> {
    let base = std::env::var_os("EVORCH_OUTPUT_DIR");
    #[cfg(unix)]
    {
        root_from(base.as_deref(), rustix::process::geteuid().as_raw())
    }
    #[cfg(windows)]
    {
        let base = base
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os("LOCALAPPDATA"))
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Expected an absolute EVORCH_OUTPUT_DIR or LOCALAPPDATA",
                )
            })?;
        Ok(base.join("evorch-output"))
    }
}

/// Host path mounted read-only into the command sandbox. Never uses TMPDIR.
/// EVORCH_OUTPUT_DIR overrides the /var/tmp base directory when nonempty.
pub fn output_root() -> io::Result<PathBuf> {
    let root = output_root_path()?;
    std::fs::create_dir_all(
        root.parent()
            .expect("output root has an absolute base directory"),
    )?;
    private_dir(&root)?;
    start_cleanup(root.clone());
    Ok(root)
}
#[cfg(windows)]
use windows_security::ensure_private as private_dir;
#[cfg(unix)]
fn private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
    {
        return Err(io::Error::other(
            "output directory must be private and owned by the current user",
        ));
    }
    Ok(())
}
/// Slot directory below `root`. The name is zero-padded to a fixed width: the saved path is
/// part of the text a model receives, so its length must not depend on which slot a result
/// lands in. Otherwise two equal conversations send requests of different byte sizes whenever
/// their slots differ in digit count (9 vs 10, 63 vs 0), which breaks any size comparison.
fn slot_dir(root: &Path, index: usize) -> PathBuf {
    root.join(format!("{index:02}"))
}

fn locked_slot(root: &Path, index: usize) -> io::Result<(PathBuf, File)> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let dir = slot_dir(root, index);
    private_dir(&dir)?;
    #[cfg(windows)]
    let lock = crate::windows::private_file(&dir.join(".lock"), true)?;
    #[cfg(unix)]
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(dir.join(".lock"))?;
    lock.try_lock().map_err(io::Error::other)?;
    Ok((dir, lock))
}

fn lock_cursor(cursor: &File) -> io::Result<()> {
    // The sandbox can lock this file through its read-only output mount. Allow
    // ordinary writers time to finish, but never wait indefinitely for a holder
    // that refuses to release it, especially while a shell job holds its mutex.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut backoff = Duration::from_millis(1);
    loop {
        match cursor.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
            Err(std::fs::TryLockError::WouldBlock) => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "temporary output cursor is busy",
            ));
        }
        std::thread::sleep(backoff.min(remaining));
        backoff = (backoff * 2).min(Duration::from_millis(25));
    }
}

fn next_slot(root: &Path) -> io::Result<(PathBuf, File)> {
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    #[cfg(windows)]
    let mut cursor = crate::windows::private_file(&root.join(".next"), true)?;
    #[cfg(unix)]
    let mut cursor = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(root.join(".next"))?;
    let meta = cursor.metadata()?;
    #[cfg(unix)]
    if !meta.is_file()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
    {
        return Err(io::Error::other("invalid temporary output cursor file"));
    }
    if meta.len() > 1 {
        return Err(io::Error::other("invalid temporary output cursor file"));
    }
    lock_cursor(&cursor)?;
    let mut next = [0];
    let first = match cursor.read(&mut next)? {
        0 => 0,
        _ => usize::from(next[0]),
    };
    if first >= SLOTS {
        return Err(io::Error::other("invalid temporary output cursor index"));
    }
    for offset in 0..SLOTS {
        let index = (first + offset) % SLOTS;
        if let Ok((dir, lock)) = locked_slot(root, index) {
            cursor.rewind()?;
            cursor.write_all(&[((index + 1) % SLOTS) as u8])?;
            // Release the allocator before writing bytes, but keep this slot
            // locked until save_bytes finishes replacing its artifact.
            return Ok((dir, lock));
        }
    }
    Err(io::Error::other("all temporary output slots are busy"))
}

/// Store bytes such as an image in a temporary slot; it can expire like logs.
pub fn save_file(bytes: &[u8], extension: &str) -> io::Result<PathBuf> {
    let root = output_root()?;
    store()
        .save_bytes(&root, bytes, extension)
        .map(|(path, _)| path)
}

impl OutputStore {
    fn save(&self, root: &Path, text: &str) -> io::Result<(PathBuf, usize)> {
        let mut end = text.len().min(CAPTURE_BYTES);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let prefix = &text[..end];
        if !SecretRedactor::from_env()
            .redaction_counts(prefix)
            .is_empty()
        {
            return Err(io::Error::other(
                "output artifact failed redaction validation",
            ));
        }
        self.save_bytes(root, prefix.as_bytes(), "txt")
    }

    fn save_bytes(
        &self,
        root: &Path,
        bytes: &[u8],
        extension: &str,
    ) -> io::Result<(PathBuf, usize)> {
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt;
        let (dir, _lock) = next_slot(root)?;
        // Each slot contains one artifact and its lock; no recursive deletion.
        for entry in std::fs::read_dir(&dir)?.take(3) {
            let entry = entry?;
            if entry.file_name() != ".lock" {
                std::fs::remove_file(entry.path())?;
            }
        }
        let path = dir.join(format!("{}.{extension}", uuid::Uuid::new_v4()));
        #[cfg(windows)]
        let mut file = crate::windows::create_new(&path)?;
        #[cfg(unix)]
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let end = bytes.len().min(CAPTURE_BYTES);
        file.write_all(&bytes[..end])?;
        Ok((path, end))
    }
}
fn cleanup_slot(root: &Path, slot: usize, now: SystemTime) {
    if slot_dir(root, slot).is_dir()
        && let Ok((dir, _lock)) = locked_slot(root, slot)
        && let Ok(entries) = std::fs::read_dir(dir)
    {
        for entry in entries.take(3).flatten() {
            if entry.file_name() != ".lock"
                && entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| now.duration_since(t).ok())
                    .is_some_and(|age| age > TTL)
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

fn start_cleanup(root: PathBuf) {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("output-cleanup".into())
            .spawn(move || {
                let mut slot = 0;
                loop {
                    std::thread::sleep(Duration::from_secs(60));
                    // One already-existing slot per minute, outside UI/runtime threads.
                    cleanup_slot(&root, slot, SystemTime::now());
                    slot = (slot + 1) % SLOTS;
                }
            });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marked_json_is_protected_before_the_capture_cap() {
        let first = ["orchard-", "measurement-"].concat().repeat(8);
        let last = "reference station";
        let value = [first.as_str(), last].concat();
        if !crate::physical_window_tests::with_known_value(
            module_path!(),
            "marked_json_is_protected_before_the_capture_cap",
            &value,
        ) {
            return;
        }

        // The plain producer prelude fits in the capture. The marked JSON
        // must be protected using its complete line before capping the artifact.
        let mut source = ToolResult::success("structured result\n");
        source.mark_structured_tail();
        source.content.push_str(r#"{"report":""#);
        let pad_len = CAPTURE_BYTES - source.content.len() - 1 - first.len();
        source.content.push_str(&"x".repeat(pad_len));
        source.content.push(' ');
        source.content.push_str(&value);
        let trailing = r#" followed by ordinary text"}"#;
        source.content.push_str(trailing);

        let result = limit_result(source);
        let path = artifact_path(&result).expect("capture artifact");
        let saved =
            std::fs::read_to_string(path).unwrap_or_else(|_| panic!("read artifact failed"));
        std::fs::remove_file(path).unwrap_or_else(|_| panic!("remove artifact failed"));
        assert!(
            !saved.contains(&first) && result.has_agent_redactions(),
            "artifact did not protect the boundary"
        );
        assert!(
            saved.len() <= CAPTURE_BYTES && saved.ends_with(trailing),
            "capture did not retain the safe end of the marked line within its cap"
        );
    }

    #[test]
    fn artifact_ttl_removes_only_strictly_older_than_seven_days_and_preserves_slot_lock() {
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        for (age, removed) in [
            (Duration::ZERO, false),
            (TTL - Duration::from_nanos(1), false),
            (TTL, false),
            (TTL + Duration::from_nanos(1), true),
        ] {
            let root = tempfile::tempdir().unwrap();
            let (path, _) = OutputStore.save(root.path(), "output").unwrap();
            File::open(&path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(modified))
                .unwrap();
            cleanup_slot(root.path(), 0, modified + age);
            assert_eq!(!path.exists(), removed, "age={age:?}");
            assert!(slot_dir(root.path(), 0).join(".lock").is_file());
        }
        let root = tempfile::tempdir().unwrap();
        let (path, _) = OutputStore.save(root.path(), "future").unwrap();
        File::open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        cleanup_slot(root.path(), 0, modified - Duration::from_secs(1));
        assert!(path.exists());
    }

    #[test]
    fn artifact_ttl_skips_busy_slots_then_collects_after_unlock() {
        let root = tempfile::tempdir().unwrap();
        let (path, _) = OutputStore.save(root.path(), "output").unwrap();
        let modified = SystemTime::UNIX_EPOCH;
        File::open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let (_, busy) = locked_slot(root.path(), 0).unwrap();
        cleanup_slot(root.path(), 0, modified + TTL + Duration::from_secs(1));
        assert!(path.exists());
        drop(busy);
        cleanup_slot(root.path(), 0, modified + TTL + Duration::from_secs(1));
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn artifact_ttl_rejects_public_or_symlinked_slot_without_touching_its_contents() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        for linked in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (path, _) = OutputStore.save(root.path(), "keep").unwrap();
            File::open(&path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
                .unwrap();
            let dir = slot_dir(root.path(), 0);
            if linked {
                let aside = root.path().join("aside");
                std::fs::rename(&dir, &aside).unwrap();
                symlink(&aside, &dir).unwrap();
            } else {
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            cleanup_slot(
                root.path(),
                0,
                SystemTime::UNIX_EPOCH + TTL + Duration::from_secs(1),
            );
            assert_eq!(std::fs::read(&path).unwrap(), b"keep");
        }
    }

    #[test]
    fn trimming_the_start_of_a_cut_shell_result_records_that_its_header_is_gone() {
        let status =
            |header| serde_json::json!({"exit_code": 1, "timed_out_ms": null, "header": header});
        let long_note = format!(
            "\n[Output artifact: /var/tmp/o/{}.txt; captured 9 of 9 bytes]",
            "p".repeat(30_000)
        );
        let result = |content: String| {
            ToolResult::error(content).with_detail(serde_json::json!({
                "output_artifact": {"path": "/var/tmp/o/4.txt", "original_bytes": 9},
                "shell": status(true),
            }))
        };

        let trimmed = limit_result(result(format!("exit_code: 1\ntail{long_note}")));
        assert!(
            !trimmed.content.starts_with("exit_code: 1"),
            "the header went with the head"
        );
        assert_eq!(trimmed.detail.as_ref().unwrap()["shell"]["header"], false);

        let kept = limit_result(result(
            "exit_code: 1\ntail\n[Output artifact: /var/tmp/o/4.txt]".into(),
        ));
        assert!(kept.content.starts_with("exit_code: 1"));
        assert_eq!(kept.detail.as_ref().unwrap()["shell"]["header"], true);
    }

    #[test]
    fn a_checker_warning_outlives_the_artifact_but_its_text_does_not() {
        let detail = serde_json::json!({"comment_checker": {"outcome": "warning", "message": "UNTRUSTED TEXT"}});
        for result in [
            ToolResult::success("line\n".repeat(20_000)).with_detail(detail.clone()),
            ToolResult::success("short").with_detail(serde_json::json!({
                "comment_checker": {"outcome": "warning", "message": "UNTRUSTED TEXT"},
                "diff": "x".repeat(20_000),
            })),
        ] {
            let limited = limit_result(result);
            let detail = limited.detail.unwrap();
            assert_eq!(
                detail["comment_checker"],
                serde_json::json!({"outcome": "warning"})
            );
            assert!(!detail.to_string().contains("UNTRUSTED"));
        }
    }

    #[test]
    fn a_large_run_js_result_keeps_its_summary_next_to_the_artifact() {
        let content = "line\n".repeat(20_000);
        let result = ToolResult::success(content)
            .with_detail(serde_json::json!({"run_js": {"calls": [{"seq": 1, "name": "read"}]}}));

        let limited = limit_result(result);

        let detail = limited.detail.unwrap();
        assert!(detail["output_artifact"]["path"].is_string());
        assert_eq!(detail["run_js"]["calls"][0]["name"], "read");
    }

    #[cfg(unix)]
    #[test]
    fn root_defaults_to_var_tmp() {
        assert_eq!(
            root_from(None, 1000).unwrap(),
            PathBuf::from("/var/tmp/evorch-output-1000")
        );
    }

    #[cfg(unix)]
    #[test]
    fn root_uses_output_directory_override() {
        assert_eq!(
            root_from(Some(OsStr::new("/custom/output")), 1000).unwrap(),
            PathBuf::from("/custom/output/evorch-output-1000")
        );
    }

    #[cfg(unix)]
    #[test]
    fn root_requires_an_absolute_base() {
        for base in ["relative", ".", "../output", "~/output", " "] {
            let error = root_from(Some(OsStr::new(base)), 1000).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(error.to_string().contains("EVORCH_OUTPUT_DIR"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn root_defaults_to_var_tmp_for_empty_override() {
        assert_eq!(
            root_from(Some(OsStr::new("")), 1000).unwrap(),
            root_from(None, 1000).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn root_preserves_base_and_uid_child() {
        for base in ["/", "/custom/output/", "/custom/with spaces"] {
            for uid in [0, 42, u32::MAX] {
                let root = root_from(Some(OsStr::new(base)), uid).unwrap();
                assert_eq!(root.parent(), Some(Path::new(base)));
                assert_eq!(
                    root.file_name().unwrap(),
                    format!("evorch-output-{uid}").as_str()
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn root_preserves_non_utf8_absolute_base() {
        use std::os::unix::ffi::OsStrExt;
        let base = OsStr::from_bytes(b"/custom/\xff");
        assert_eq!(
            root_from(Some(base), 42).unwrap(),
            Path::new(base).join("evorch-output-42")
        );
    }

    #[cfg(unix)]
    #[test]
    fn custom_root_is_private_and_owned_by_current_user() {
        use std::os::unix::fs::MetadataExt;
        let base = tempfile::tempdir().unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let root = root_from(Some(base.path().as_os_str()), uid).unwrap();
        private_dir(&root).unwrap();
        let meta = std::fs::symlink_metadata(&root).unwrap();
        assert!(meta.is_dir());
        assert_eq!(meta.uid(), uid);
        assert_eq!(meta.mode() & 0o777, 0o700);
        private_dir(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn custom_root_rejects_non_private_directory() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        let root = root_from(
            Some(base.path().as_os_str()),
            rustix::process::geteuid().as_raw(),
        )
        .unwrap();
        private_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(private_dir(&root).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn custom_root_rejects_symlink() {
        let base = tempfile::tempdir().unwrap();
        let root = root_from(
            Some(base.path().as_os_str()),
            rustix::process::geteuid().as_raw(),
        )
        .unwrap();
        std::os::unix::fs::symlink(base.path(), &root).unwrap();
        assert!(private_dir(&root).is_err());
    }

    #[test]
    fn bounded_capture_retains_tail_and_counts_discarded_bytes() {
        let mut capture = Capture::default();
        capture.push(&vec![b'x'; CAPTURE_BYTES + 100]);
        capture.push(b"\nlast line\n");
        assert_eq!(capture.prefix.len(), CAPTURE_BYTES);
        assert!(capture.tail.ends_with(b"last line\n"));
        assert_eq!(capture.bytes, (CAPTURE_BYTES + 111) as u64);
    }
    #[test]
    fn independent_processes_retain_artifacts_until_the_shared_ring_wraps() {
        const CHILD: &str = "EVORCH_OUTPUT_RING_CHILD";
        const TEST: &str =
            "output::tests::independent_processes_retain_artifacts_until_the_shared_ring_wraps";
        if let Some(label) = std::env::var_os(CHILD) {
            let path = save_file(label.as_encoded_bytes(), "txt").unwrap();
            let base = PathBuf::from(std::env::var_os("EVORCH_OUTPUT_DIR").unwrap());
            std::fs::write(base.join(label), path.as_os_str().as_encoded_bytes()).unwrap();
            return;
        }

        let base = tempfile::tempdir().unwrap();
        let save_in_new_process = |label: &str| {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, label)
                .env("EVORCH_OUTPUT_DIR", base.path())
                .status()
                .unwrap();
            assert!(status.success(), "writer {label} failed");
            PathBuf::from(std::fs::read_to_string(base.path().join(label)).unwrap())
        };

        // Force save(A) -> save(B) -> read(A), without timing or scheduler
        // assumptions. A process-local cursor starts at slot zero every time.
        let first = save_in_new_process("first");
        let second = save_in_new_process("second");
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "first");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "second");
        let root = first.parent().unwrap().parent().unwrap();
        for _ in 2..SLOTS {
            store().save(root, "filler").unwrap();
        }
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "first");
        save_in_new_process("wrap");
        assert!(!first.exists(), "the oldest reference expires at capacity");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "second");
    }

    #[test]
    fn concurrent_processes_allocate_distinct_slots() {
        const CHILD: &str = "EVORCH_OUTPUT_CONCURRENT_CHILD";
        const TEST: &str = "output::tests::concurrent_processes_allocate_distinct_slots";
        if let Ok(label) = std::env::var(CHILD) {
            // A pipe gates all writers until the parent has spawned them.
            std::io::stdin().read_exact(&mut [0]).unwrap();
            let path = save_file(label.as_bytes(), "txt").unwrap();
            let base = PathBuf::from(std::env::var_os("EVORCH_OUTPUT_DIR").unwrap());
            std::fs::write(base.join(label), path.as_os_str().as_encoded_bytes()).unwrap();
            return;
        }
        let base = tempfile::tempdir().unwrap();
        let mut children = (0..8)
            .map(|index| {
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", TEST, "--nocapture"])
                    .env(CHILD, index.to_string())
                    .env("EVORCH_OUTPUT_DIR", base.path())
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        for child in &mut children {
            child.stdin.take().unwrap().write_all(b"x").unwrap();
        }
        for mut child in children {
            assert!(child.wait().unwrap().success(), "writer failed");
        }
        let mut slots = std::collections::HashSet::new();
        for index in 0..8 {
            let label = index.to_string();
            let path = PathBuf::from(std::fs::read_to_string(base.path().join(&label)).unwrap());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), label);
            assert!(slots.insert(path.parent().unwrap().to_owned()));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_cursor_lock_cannot_stall_saves_and_is_released_on_process_death() {
        use std::io::BufRead;
        use std::os::unix::process::ExitStatusExt;

        const CHILD: &str = "EVORCH_OUTPUT_CURSOR_HOLDER";
        const READY: &str = "output cursor locked";
        const TEST: &str = "output::tests::a_read_only_cursor_lock_cannot_stall_saves_and_is_released_on_process_death";
        if let Some(root) = std::env::var_os(CHILD) {
            // A read-only sandbox mount does not prevent flock(LOCK_EX).
            let cursor = File::open(Path::new(&root).join(".next")).unwrap();
            cursor.lock().unwrap();
            println!("\n{READY}");
            std::io::stdout().flush().unwrap();
            let _ = std::io::stdin().read_exact(&mut [0]);
            return;
        }

        let root = tempfile::tempdir().unwrap();
        let (first, _) = store().save(root.path(), "first").unwrap();
        let cursor_path = root.path().join(".next");
        let before = std::fs::read(&cursor_path).unwrap();
        let entries = std::fs::read_dir(root.path()).unwrap().count();
        let mut holder = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, root.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut control = std::io::BufReader::new(holder.stdout.take().unwrap());
        let ready = (&mut control).lines().any(|line| line.unwrap() == READY);
        assert!(ready, "holder exited before acquiring the read-only lock");

        // The holder cannot release its lock until this save returns: a blocking
        // allocator forms a dependency cycle, not a test-time deadline failure.
        let error = store().save(root.path(), "blocked").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(std::fs::read(&cursor_path).unwrap(), before);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), entries);
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "first");

        holder.kill().unwrap();
        assert!(holder.wait().unwrap().signal().is_some());
        drop(control);
        let (after, _) = store().save(root.path(), "after process death").unwrap();
        assert_eq!(
            std::fs::read_to_string(after).unwrap(),
            "after process death"
        );
        assert_eq!(std::fs::read_to_string(first).unwrap(), "first");
    }

    #[test]
    fn allocation_skips_busy_slots_and_fails_without_expiring_them_when_full() {
        let root = tempfile::tempdir().unwrap();
        let (dir, lock) = locked_slot(root.path(), 0).unwrap();
        let held = dir.join("held.txt");
        std::fs::write(&held, "held").unwrap();
        let (saved, _) = store().save(root.path(), "saved").unwrap();
        assert_ne!(saved.parent().unwrap(), dir);
        assert_eq!(std::fs::read_to_string(&held).unwrap(), "held");

        let mut locks = vec![lock];
        for index in 1..SLOTS {
            locks.push(locked_slot(root.path(), index).unwrap().1);
        }
        assert!(store().save(root.path(), "no room").is_err());
        assert_eq!(std::fs::read_to_string(&held).unwrap(), "held");
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "saved");
        drop(locks);
        assert!(store().save(root.path(), "unlocked").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn cursor_rejects_symlinks_hardlinks_public_files_and_invalid_data() {
        use std::os::unix::fs::PermissionsExt;
        for case in [
            "symlink",
            "hardlink",
            "directory",
            "public",
            "oversized",
            "index",
        ] {
            let root = tempfile::tempdir().unwrap();
            let target = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(target.path(), [0]).unwrap();
            let cursor = root.path().join(".next");
            match case {
                "symlink" => std::os::unix::fs::symlink(target.path(), &cursor).unwrap(),
                "hardlink" => std::fs::hard_link(target.path(), &cursor).unwrap(),
                "directory" => std::fs::create_dir(&cursor).unwrap(),
                "public" => {
                    std::fs::write(&cursor, [0]).unwrap();
                    std::fs::set_permissions(&cursor, std::fs::Permissions::from_mode(0o644))
                        .unwrap();
                }
                _ => {
                    std::fs::write(
                        &cursor,
                        if case == "index" {
                            vec![SLOTS as u8]
                        } else {
                            vec![0; 2]
                        },
                    )
                    .unwrap();
                    std::fs::set_permissions(&cursor, std::fs::Permissions::from_mode(0o600))
                        .unwrap();
                }
            }
            assert!(store().save(root.path(), "blocked").is_err(), "{case}");
            assert_eq!(std::fs::read(target.path()).unwrap(), [0], "{case}");
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1, "{case}");
        }
    }

    #[test]
    fn rotating_slots_bound_disk_and_expire_unique_paths() {
        let root = tempfile::tempdir().unwrap();
        let store = OutputStore;
        let (first, _) = store.save(root.path(), "first").unwrap();
        for _ in 0..SLOTS {
            store.save(root.path(), "new").unwrap();
        }
        assert!(!first.exists());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), SLOTS + 1);
        assert_eq!(
            std::fs::metadata(root.path().join(".next")).unwrap().len(),
            1
        );
        for index in 0..SLOTS {
            assert_eq!(
                std::fs::read_dir(slot_dir(root.path(), index))
                    .unwrap()
                    .count(),
                2
            );
        }
    }
    #[test]
    fn every_slot_directory_name_has_the_same_width() {
        let root = tempfile::tempdir().unwrap();
        let widths = (0..SLOTS)
            .map(|index| slot_dir(root.path(), index).file_name().unwrap().len())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(widths, std::collections::HashSet::from([2]));
        // Results landing in slots 9 -> 10 and 63 -> 0 report equally long paths.
        for first in [9, 63] {
            #[cfg(windows)]
            crate::windows::private_file(&root.path().join(".next"), true)
                .unwrap()
                .write_all(&[first])
                .unwrap();
            #[cfg(unix)]
            std::fs::write(root.path().join(".next"), [first]).unwrap();
            #[cfg(unix)]
            std::fs::set_permissions(
                root.path().join(".next"),
                std::os::unix::fs::PermissionsExt::from_mode(0o600),
            )
            .unwrap();
            let (a, _) = store().save(root.path(), "a").unwrap();
            let (b, _) = store().save(root.path(), "b").unwrap();
            assert_ne!(a.parent(), b.parent());
            assert_eq!(a.as_os_str().len(), b.as_os_str().len(), "slot {first}");
        }
    }

    #[test]
    fn preview_respects_unicode_and_line_limits() {
        let text = "日本語\n".repeat(5000);
        let preview = tail_preview(&text);
        assert!(preview.len() <= PREVIEW_BYTES);
        assert!(preview.lines().count() <= PREVIEW_LINES);
    }
}
