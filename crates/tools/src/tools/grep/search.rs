//! Line search over one open file with a buffer of fixed size.
//!
//! Memory does not depend on the size of the file or on how long a line is:
//! the file is read in chunks into one buffer, the complete lines of each chunk
//! are matched, and the unfinished last line is carried to the front. A line
//! that fills the whole buffer is matched window by window instead, and only
//! the window and a small overlap are kept.

use std::fs::File;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};

use regex::Regex;

/// Room for the longest line that is matched as one piece.
const BUFFER: usize = 1 << 20;
/// Bytes asked of the file per read. A read that brings in a NUL byte makes a
/// walked file binary, like the `quit` binary detection of ripgrep.
const READ: usize = 64 << 10;
/// Bytes of a longer line kept from one window to the next, so that a match
/// lying across the cut is still found when it is shorter than this.
const OVERLAP: usize = 4 << 10;

/// What kind of file is searched.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Mode {
    /// A file named by the caller: every line has to be UTF-8, and a NUL byte
    /// is ordinary text.
    Whole,
    /// A file found by a directory walk: a line that is not UTF-8 never
    /// matches, and the search of a file stops at the read that brings in the
    /// first NUL byte.
    Walked,
}

/// A line that matched.
pub(super) enum Hit<'a> {
    Line(&'a str),
    /// A line longer than the buffer: it matched, but it is too long to show.
    TooLong,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Flow {
    Continue,
    Stop,
}

#[derive(Debug)]
pub(super) enum ScanError {
    Cancelled,
    InvalidUtf8,
    Io(io::Error),
}

impl From<io::Error> for ScanError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub(super) type Sink<'a> = dyn FnMut(u64, Hit<'_>) -> Flow + 'a;

pub(super) struct Scanner {
    buffer: Box<[u8]>,
}

impl Scanner {
    pub(super) fn new() -> Self {
        Self {
            buffer: vec![0; BUFFER].into_boxed_slice(),
        }
    }

    /// Reports every matching line of `file` to `sink` with its line number,
    /// until `sink` asks to stop or the file ends.
    pub(super) fn scan(
        &mut self,
        file: &mut File,
        regex: &Regex,
        mode: Mode,
        cancel: &AtomicBool,
        sink: &mut Sink<'_>,
    ) -> Result<(), ScanError> {
        let buf = &mut self.buffer[..];
        let (mut start, mut end, mut number) = (0_usize, 0_usize, 0_u64);
        loop {
            check(cancel)?;
            if start > 0 {
                buf.copy_within(start..end, 0);
                end -= start;
                start = 0;
            }
            if end == buf.len() {
                match long_line(buf, file, regex, mode, cancel, &mut number, sink)? {
                    Long::Next(carried) => {
                        end = carried;
                        continue;
                    }
                    Long::Done => return Ok(()),
                }
            }
            let old = end;
            let want = READ.min(buf.len() - end);
            let read = read_some(file, &mut buf[end..end + want])?;
            let eof = read == 0;
            if mode == Mode::Walked && buf[old..old + read].contains(&0) {
                return Ok(());
            }
            end += read;
            let complete = if eof {
                end
            } else if let Some(at) = buf[old..end].iter().rposition(|&byte| byte == b'\n') {
                old + at + 1
            } else {
                continue;
            };
            if lines(&buf[..complete], regex, mode, &mut number, sink)? == Flow::Stop || eof {
                return Ok(());
            }
            start = complete;
        }
    }
}

pub(super) fn cancelled(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Relaxed)
}

fn check(cancel: &AtomicBool) -> Result<(), ScanError> {
    if cancelled(cancel) {
        Err(ScanError::Cancelled)
    } else {
        Ok(())
    }
}

fn read_some(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match file.read(buf) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            other => return other,
        }
    }
}

/// Matches the complete lines of `chunk`, which is empty or ends a line (or the
/// file).
fn lines(
    chunk: &[u8],
    regex: &Regex,
    mode: Mode,
    number: &mut u64,
    sink: &mut Sink<'_>,
) -> Result<Flow, ScanError> {
    if let Ok(text) = std::str::from_utf8(chunk) {
        for line in text.split_terminator('\n') {
            *number += 1;
            if regex.is_match(line) && sink(*number, Hit::Line(line)) == Flow::Stop {
                return Ok(Flow::Stop);
            }
        }
        return Ok(Flow::Continue);
    }
    if mode == Mode::Whole {
        return Err(ScanError::InvalidUtf8);
    }
    for raw in chunk
        .strip_suffix(b"\n")
        .unwrap_or(chunk)
        .split(|&byte| byte == b'\n')
    {
        *number += 1;
        if let Ok(line) = std::str::from_utf8(raw)
            && regex.is_match(line)
            && sink(*number, Hit::Line(line)) == Flow::Stop
        {
            return Ok(Flow::Stop);
        }
    }
    Ok(Flow::Continue)
}

enum Long {
    /// The line ended; this many bytes after it are at the front of the buffer.
    Next(usize),
    /// The rest of the file is not searched.
    Done,
}

/// A line that fills the buffer is matched window by window. A window starts
/// with the last character before the part that is new to it, which only
/// serves as look-behind context, so `^` and `\b` do not take a cut for a line
/// start. A window ends where the buffer does, so a pattern anchored with `$`
/// can match at a cut; that is the price of bounded memory for such lines.
fn long_line(
    buf: &mut [u8],
    file: &mut File,
    regex: &Regex,
    mode: Mode,
    cancel: &AtomicBool,
    number: &mut u64,
    sink: &mut Sink<'_>,
) -> Result<Long, ScanError> {
    *number += 1;
    let line_number = *number;
    let mut end = buf.len();
    let (mut matched, mut skip) = (false, false);
    let mut context = 0;
    let mut limit = end;
    loop {
        check(cancel)?;
        let mut incomplete = 0;
        if !skip {
            match window(&buf[..limit], context, false, regex, mode, &mut matched)? {
                Some(valid) => incomplete = limit - valid,
                None => skip = true,
            }
        }
        if skip {
            end = 0;
            context = 0;
        } else {
            let text = std::str::from_utf8(&buf[..limit - incomplete]).expect("validated window");
            let mut tail = text.len().saturating_sub(OVERLAP);
            while !text.is_char_boundary(tail) {
                tail += 1;
            }
            let mut from = tail.saturating_sub(1);
            while !text.is_char_boundary(from) {
                from -= 1;
            }
            buf.copy_within(from..end, 0);
            end -= from;
            context = tail - from;
        }
        let old = end;
        let want = READ.min(buf.len() - end);
        let read = read_some(file, &mut buf[end..end + want])?;
        if read == 0 {
            if incomplete > 0 && !skip {
                if mode == Mode::Whole {
                    return Err(ScanError::InvalidUtf8);
                }
                skip = true;
            }
            return Ok(finish(matched && !skip, line_number, sink, None));
        }
        end += read;
        if mode == Mode::Walked && buf[old..end].contains(&0) {
            return Ok(Long::Done);
        }
        let Some(at) = buf[old..end].iter().position(|&byte| byte == b'\n') else {
            limit = end;
            continue;
        };
        let line_end = old + at;
        if !skip && window(&buf[..line_end], context, true, regex, mode, &mut matched)?.is_none() {
            skip = true;
        }
        let rest = line_end + 1;
        buf.copy_within(rest..end, 0);
        return Ok(finish(
            matched && !skip,
            line_number,
            sink,
            Some(end - rest),
        ));
    }
}

fn finish(hit: bool, number: u64, sink: &mut Sink<'_>, carried: Option<usize>) -> Long {
    if hit && sink(number, Hit::TooLong) == Flow::Stop {
        return Long::Done;
    }
    carried.map_or(Long::Done, Long::Next)
}

/// Tests one window. Returns how many of its bytes are valid UTF-8 (an
/// unfinished character at the end is allowed unless `last`), or `None` when
/// the line is not UTF-8 and a walked file's line is dropped.
fn window(
    bytes: &[u8],
    context: usize,
    last: bool,
    regex: &Regex,
    mode: Mode,
    matched: &mut bool,
) -> Result<Option<usize>, ScanError> {
    let valid = match std::str::from_utf8(bytes) {
        Ok(_) => bytes.len(),
        Err(error) if !last && error.error_len().is_none() => error.valid_up_to(),
        Err(_) if mode == Mode::Whole => return Err(ScanError::InvalidUtf8),
        Err(_) => return Ok(None),
    };
    if !*matched {
        let text = std::str::from_utf8(&bytes[..valid]).expect("validated window");
        *matched = regex.is_match_at(text, context.min(text.len()));
    }
    Ok(Some(valid))
}
