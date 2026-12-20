//! Format an index-to-worktree patch. Keep output private until every
//! selected file and object has been checked.
mod replay;
use super::{config::Settings, index::Entry, repository::unsupported};
use gix_hash::{ObjectId, Prefix};
pub(super) use replay::Version;
use similar::TextDiff;
use std::io::{self, Write};

const MAX_OUTPUT: usize = 16 << 20;
const MAX_LINES: usize = 256_000;

#[derive(Default)]
pub(super) struct Patch(pub(super) Vec<u8>);

impl Write for Patch {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > MAX_OUTPUT - self.0.len() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.0.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn abbreviate(store: &gix_odb::Handle, id: ObjectId) -> io::Result<String> {
    for length in 7..id.kind().len_in_hex() {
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

pub(super) fn clean(
    data: &mut Vec<u8>,
    old: &[u8],
    settings: &Settings,
    force: bool,
) -> io::Result<()> {
    if !force && (!settings.autocrlf || binary(data) || old.windows(2).any(|p| p == b"\r\n")) {
        return Ok(());
    }
    if data.contains(&b'\r') {
        // Avoid guessing encodings or invoking content filters.
        if data
            .iter()
            .enumerate()
            .any(|(i, b)| *b == b'\r' && data.get(i + 1) != Some(&b'\n'))
        {
            return Err(unsupported());
        }
        data.retain(|b| *b != b'\r');
    }
    Ok(())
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

impl Patch {
    pub(super) fn append(
        &mut self,
        store: &gix_odb::Handle,
        settings: &Settings,
        entry: &Entry<'_>,
        old: &[u8],
        mut new: Option<Vec<u8>>,
        force: bool,
    ) -> io::Result<()> {
        if let Some(data) = &mut new {
            if !force && data == old {
                return Ok(());
            }
            clean(data, old, settings, force)?;
            if data == old {
                return Ok(());
            }
        }
        let label = |prefix| {
            let path = format!("{prefix}/{}", entry.path);
            if settings.quote_path {
                gix_quote::ansi_c::quote(path.as_str().into()).to_string()
            } else {
                path
            }
        };
        let a = label("a");
        let b = label("b");
        writeln!(self, "diff --git {a} {b}")?;
        let previous = abbreviate(store, entry.id)?;
        let (b, new) = match new.as_deref() {
            None => {
                writeln!(self, "deleted file mode {:o}", entry.mode)?;
                writeln!(self, "index {previous}..0000000")?;
                if old.is_empty() {
                    return Ok(());
                }
                ("/dev/null", &[][..])
            }
            Some(data) => {
                let next = abbreviate(store, super::blob_id(entry.id.kind(), data)?)?;
                writeln!(self, "index {previous}..{next} {:o}", entry.mode)?;
                (b.as_str(), data)
            }
        };
        if binary(old) || binary(new) {
            return writeln!(self, "Binary files {a} and {b} differ");
        }
        self.text_hunks(&a, b, old, new)
    }

    fn text_hunks(&mut self, a: &str, b: &str, old: &[u8], new: &[u8]) -> io::Result<()> {
        let tab = |label: &str| if label.contains(' ') { "\t" } else { "" };
        writeln!(self, "--- {a}{}\n+++ {b}{}", tab(a), tab(b))?;
        let diff = TextDiff::configure()
            .timeout(std::time::Duration::from_secs(2))
            .diff_lines(text(old)?, text(new)?);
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
