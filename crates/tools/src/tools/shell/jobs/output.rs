//! Complete-line redaction plus bounded live history and final artifact capture.
use crate::output::Capture;
use secret_guard::SecretRedactor;
use std::{collections::VecDeque, ops::Range};
const LIVE_BYTES: usize = 64 * 1024;

pub(super) struct LiveOutput {
    captures: [Capture; 2],
    separate_streams: bool,
    pub(super) text: String,
    pub(super) offset: u64,
    redacted_lines: VecDeque<Range<u64>>,
    pending: [Vec<u8>; 2],
    discarding: [bool; 2],
    private_key: [bool; 2],
    redactor: SecretRedactor,
}
impl Default for LiveOutput {
    fn default() -> Self {
        Self {
            captures: Default::default(),
            separate_streams: false,
            text: String::new(),
            offset: 0,
            redacted_lines: VecDeque::new(),
            pending: [Vec::new(), Vec::new()],
            discarding: [false; 2],
            private_key: [false; 2],
            redactor: SecretRedactor::from_env(),
        }
    }
}
impl LiveOutput {
    pub(super) fn new(separate_streams: bool) -> Self {
        Self {
            separate_streams,
            ..Self::default()
        }
    }
    pub(super) fn take_capture(&mut self) -> Capture {
        let [mut out, err] = std::mem::take(&mut self.captures);
        out.append(&err);
        out
    }
    pub(super) fn push(&mut self, stream: usize, bytes: &[u8]) {
        self.captures[if self.separate_streams { stream } else { 0 }].push(bytes);
        // Do not publish partial secret-shaped strings across read boundaries.
        // Live previews flush complete lines; EOF also flushes an unfinished line.
        for byte in bytes {
            if !self.discarding[stream] {
                self.pending[stream].push(*byte);
                if self.pending[stream].len() >= LIVE_BYTES {
                    let partial = self
                        .redactor
                        .redact(&String::from_utf8_lossy(&self.pending[stream]))
                        .text;
                    self.private_key[stream] |= partial.contains("[REDACTED:private-key-block]");
                    self.pending[stream].clear();
                    self.discarding[stream] = true;
                    self.append(
                        &format!("{}\n", super::super::LIVE_OUTPUT_OVERSIZED_LINE_NOTICE),
                        false,
                    );
                }
            }
            if *byte == b'\n' {
                self.flush(stream);
                self.discarding[stream] = false;
            }
        }
    }
    pub(super) fn flush(&mut self, stream: usize) {
        let line = std::mem::take(&mut self.pending[stream]);
        if !line.is_empty() {
            let raw = String::from_utf8_lossy(&line);
            let end_key = raw.contains("-----END ") && raw.contains("PRIVATE KEY-----");
            if self.private_key[stream] {
                if end_key {
                    self.private_key[stream] = false;
                }
                return;
            }
            let safe = self.redactor.redact(&raw);
            self.private_key[stream] =
                safe.text.contains("[REDACTED:private-key-block]") && !end_key;
            self.append(&safe.text, safe.count > 0);
        }
    }
    pub(super) fn redacted_in(&self, start: u64, end: u64) -> bool {
        start < end
            && self
                .redacted_lines
                .iter()
                .any(|line| line.start < end && line.end > start)
    }

    fn append(&mut self, text: &str, redacted: bool) {
        if redacted {
            let start = self.offset + self.text.len() as u64;
            self.redacted_lines
                .push_back(start..start + text.len() as u64);
        }
        self.text.push_str(text);
        let mut remove = if self.text.len() > LIVE_BYTES {
            self.text
                .len()
                .saturating_sub(LIVE_BYTES)
                .max(LIVE_BYTES / 2)
        } else {
            0
        };
        while !self.text.is_char_boundary(remove) {
            remove += 1;
        }
        if remove > 0 {
            self.text.drain(..remove);
            self.offset += remove as u64;
            while self
                .redacted_lines
                .front()
                .is_some_and(|line| line.end <= self.offset)
            {
                self.redacted_lines.pop_front();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::LiveOutput;

    #[test]
    fn a_live_page_reports_only_replacements_in_output_overlapping_the_page() {
        let fixture = ["gh", "p_", &"a".repeat(36)].concat();
        let mut output = LiveOutput::default();
        let innocent = "[REDACTED:github-token]\n";
        output.push(0, innocent.as_bytes());
        let start = output.text.len() as u64;
        output.push(0, format!("{fixture}\n").as_bytes());
        let end = output.text.len() as u64;
        output.push(0, b"safe\n");
        assert!(!output.text.contains(&fixture));
        assert!(!output.redacted_in(0, start));
        assert!(output.redacted_in(start, end));
        assert!(!output.redacted_in(end, output.text.len() as u64));
    }

    #[test]
    fn live_cursor_marks_dropped_output_and_remains_utf8_aligned() {
        let mut output = LiveOutput::default();
        for _ in 0..3000 {
            output.push(0, "日本語のテスト行です\n".as_bytes());
        }
        assert!(output.offset > 0);
        assert!(output.text.len() <= 64 * 1024);
        assert!(output.text.is_char_boundary(0));
    }
}
