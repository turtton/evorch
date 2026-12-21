//! Format Git display and reversible replay patches. Keep output private until every
//! selected file and object has been checked.
mod replay;
mod stats;
use super::{
    Output,
    config::Settings,
    repository::{abbreviation_width, unsupported},
};
use crate::git_patch::Stat;
use gix_hash::{Kind, ObjectId, Prefix};
use similar::TextDiff;
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

const MAX_OUTPUT: usize = 16 << 20;
const MAX_LINES: usize = 256_000;

#[derive(Default)]
pub(super) struct Patch {
    bytes: Vec<u8>,
    summary: stats::Summary,
    // Computed on the first display index line for this snapshot only.
    abbreviation: Option<usize>,
}

impl Write for Patch {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > MAX_OUTPUT - self.bytes.len() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn abbreviate(store: &gix_odb::Handle, id: ObjectId, width: usize) -> io::Result<String> {
    if id.is_null() {
        return Ok("0".repeat(width));
    }
    // An edited working file can have an ID absent from the object store.
    for length in width..id.kind().len_in_hex() {
        let prefix = Prefix::new(&id, length).map_err(|_| unsupported())?;
        match store
            .lookup_prefix(prefix, None)
            .map_err(|_| unsupported())?
        {
            None => return Ok(prefix.to_string()),
            Some(Ok(found)) if found == id => return Ok(prefix.to_string()),
            _ => (),
        }
    }
    Ok(id.to_string())
}

fn binary(data: &[u8]) -> bool {
    data[..data.len().min(8000)].contains(&0)
}

fn text(data: &[u8]) -> io::Result<&str> {
    if data.iter().filter(|b| **b == b'\n').count() > MAX_LINES
        || data
            .iter()
            .enumerate()
            .any(|(i, b)| *b == b'\r' && data.get(i + 1) != Some(&b'\n'))
    {
        return Err(unsupported());
    }
    std::str::from_utf8(data).map_err(|_| unsupported())
}

const LINE_TIMEOUT: Duration = Duration::from_secs(2);

fn line_diff<'a>(old: &'a [u8], new: &'a [u8]) -> io::Result<TextDiff<'a, 'a, 'a, str>> {
    Ok(TextDiff::configure()
        .algorithm(similar::Algorithm::Myers)
        .timeout(LINE_TIMEOUT)
        .diff_lines(text(old)?, text(new)?))
}

#[derive(Clone, Copy)]
pub(super) struct Version<'a> {
    pub id: ObjectId,
    pub mode: u32,
    pub data: &'a [u8],
}

pub(super) enum Format<'a> {
    Display {
        git: &'a Path,
        store: &'a gix_odb::Handle,
        settings: &'a Settings,
        output: Output,
    },
    Replay(Kind),
}

impl Patch {
    pub(super) fn finish(mut self) -> io::Result<Vec<u8>> {
        std::mem::take(&mut self.summary).write_to(&mut self)?;
        Ok(self.bytes)
    }

    pub(super) fn named(
        &mut self,
        settings: &Settings,
        output: Output,
        code: char,
        path: &str,
    ) -> io::Result<()> {
        match output {
            Output::NameStatus => write!(self, "{code}\t")?,
            Output::NameOnly => (),
            Output::Patch | Output::Stats { .. } => {
                return Err(unsupported());
            }
        }
        writeln!(self, "{}", settings.quote(path))
    }

    pub(super) fn change(
        &mut self,
        format: Format<'_>,
        path: &str,
        before: Option<Version<'_>>,
        after: Option<Version<'_>>,
        binary_diff: bool,
    ) -> io::Result<()> {
        if before.map(|v| (v.id, v.mode)) == after.map(|v| (v.id, v.mode)) {
            return Ok(());
        }
        if let Format::Display {
            settings, output, ..
        } = format
            && output.names()
        {
            let code = match (before, after) {
                (None, Some(_)) => 'A',
                (Some(_), None) => 'D',
                (Some(_), Some(_)) => 'M',
                (None, None) => unreachable!(),
            };
            return self.named(settings, output, code, path);
        }
        if let Format::Display {
            settings,
            output: Output::Stats { kind, minimal },
            ..
        } = format
        {
            let old = before.map_or(&[][..], |v| v.data);
            let new = after.map_or(&[][..], |v| v.data);
            let counts = if binary_diff || binary(old) || binary(new) {
                None
            } else {
                Some(stats::count(
                    old,
                    new,
                    minimal,
                    Instant::now() + LINE_TIMEOUT,
                )?)
            };
            return match kind {
                Stat::Numbers => stats::row(self, counts, &settings.quote(path)),
                Stat::Summary => self.summary.add(counts),
                Stat::Graph => {
                    let sizes = (before.map(|v| v.id) != after.map(|v| v.id))
                        .then_some((old.len(), new.len()));
                    self.summary.graph(settings.quote(path), counts, sizes)
                }
            };
        }
        let quote = |prefix| {
            let name = format!("{prefix}/{path}");
            match format {
                Format::Replay(_) => gix_quote::ansi_c::quote(name.as_str().into()).to_string(),
                Format::Display { settings, .. } => settings.quote(&name),
            }
        };
        let a = quote("a");
        let b = quote("b");
        let hash = match format {
            Format::Replay(kind) => kind,
            Format::Display { settings, .. } => settings.format,
        };
        let id = |side: Option<Version<'_>>| side.map_or_else(|| ObjectId::null(hash), |v| v.id);
        let old = id(before);
        let new = id(after);
        let mut suffix = String::new();
        writeln!(self, "diff --git {a} {b}")?;
        let (from, to) = match (before, after) {
            (None, Some(v)) => {
                writeln!(self, "new file mode {:o}", v.mode)?;
                ("/dev/null", b.as_str())
            }
            (Some(v), None) => {
                writeln!(self, "deleted file mode {:o}", v.mode)?;
                (a.as_str(), "/dev/null")
            }
            (Some(x), Some(y)) => {
                if x.mode != y.mode {
                    writeln!(self, "old mode {:o}\nnew mode {:o}", x.mode, y.mode)?;
                } else {
                    suffix = format!(" {:o}", x.mode);
                }
                (a.as_str(), b.as_str())
            }
            (None, None) => return Ok(()),
        };
        if old == new {
            return Ok(());
        }
        let (left, right) = match format {
            Format::Replay(_) => (old.to_string(), new.to_string()),
            Format::Display { git, store, .. } => {
                let width = match self.abbreviation {
                    Some(width) => width,
                    None => *self.abbreviation.insert(abbreviation_width(git, store)?),
                };
                (
                    abbreviate(store, old, width)?,
                    abbreviate(store, new, width)?,
                )
            }
        };
        writeln!(self, "index {left}..{right}{suffix}")?;
        let old = before.map_or(&[][..], |f| f.data);
        let new = after.map_or(&[][..], |f| f.data);
        if old.is_empty() && new.is_empty() {
            return Ok(());
        }
        let is_binary = binary_diff || binary(old) || binary(new);
        if matches!(format, Format::Display { .. }) {
            if is_binary {
                return writeln!(self, "Binary files {from} and {to} differ");
            }
        } else if is_binary || text(old).is_err() || text(new).is_err() {
            // Replay needs an exact, reversible representation of every blob.
            writeln!(self, "GIT binary patch")?;
            replay::literal(self, new)?;
            return replay::literal(self, old);
        }
        self.text_hunks(from, to, old, new)
    }

    fn text_hunks(&mut self, a: &str, b: &str, old: &[u8], new: &[u8]) -> io::Result<()> {
        let tab = |label: &str| if label.contains(' ') { "\t" } else { "" };
        writeln!(self, "--- {a}{}\n+++ {b}{}", tab(a), tab(b))?;
        let diff = line_diff(old, new)?;
        let mut before = 0;
        let mut declaration = None;
        for hunk in diff.unified_diff().context_radius(3).iter_hunks() {
            write!(self, "{}", hunk.header())?;
            // The default Git hunk header names the preceding declaration.
            let start = hunk.ops()[0].old_range().start;
            if let Some(line) = diff.old_slices()[before..start].iter().rev().find(|line| {
                line.as_bytes()
                    .first()
                    .is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, b'_' | b'$'))
            }) {
                declaration = Some(&line[..line.floor_char_boundary(80.min(line.len()))]);
            }
            before = start;
            if let Some(line) = declaration {
                write!(self, " {}", line.trim_end())?;
            }
            writeln!(self)?;
            for change in hunk.iter_changes() {
                write!(self, "{}{}", change.tag(), change.value())?;
                if change.missing_newline() {
                    writeln!(self, "\n\\ No newline at end of file")?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod labels;
