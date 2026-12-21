//! Count the same line operations used to render a patch. Never generate
//! a patch to parse it again, or expose the totals of a rejected query.
mod graph;
use super::{Instant, Patch, Write, io, line_diff};

#[derive(Clone, Copy, Default)]
pub(super) struct Counts {
    added: usize,
    deleted: usize,
}

fn add(total: &mut usize, value: usize) -> io::Result<()> {
    *total = total
        .checked_add(value)
        .ok_or(io::ErrorKind::FileTooLarge)?;
    Ok(())
}

pub(super) fn count(
    old: &[u8],
    new: &[u8],
    minimal: bool,
    deadline: Instant,
) -> io::Result<Counts> {
    let diff = line_diff(old, new)?;
    // similar can return an approximation at its timeout. Our deadline
    // starts before the line split, so we cannot publish that result.
    if Instant::now() >= deadline {
        return Err(io::ErrorKind::TimedOut.into());
    }
    let mut counts = Counts::default();
    for op in diff.ops() {
        let (tag, before, after) = op.as_tag_tuple();
        if tag != similar::DiffTag::Equal {
            // A single changed span leaves only a common prefix and suffix.
            // With several spans Git can trade a shorter edit for speed.
            // Never silently substitute shortest-edit counts in that case.
            if !minimal && (counts.added != 0 || counts.deleted != 0) {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "multiple changed spans in one file, add --minimal for exact shortest-edit counts",
                ));
            }
            add(&mut counts.added, after.len())?;
            add(&mut counts.deleted, before.len())?;
        }
    }
    Ok(counts)
}

pub(super) fn row(out: &mut Patch, counts: Option<Counts>, path: &str) -> io::Result<()> {
    match counts {
        Some(Counts { added, deleted }) => writeln!(out, "{added}\t{deleted}\t{path}"),
        None => writeln!(out, "-\t-\t{path}"),
    }
}

#[derive(Default)]
pub(super) struct Summary {
    files: usize,
    lines: Counts,
    graph: Option<Box<graph::Graph>>,
}

impl Summary {
    pub(super) fn add(&mut self, counts: Option<Counts>) -> io::Result<()> {
        add(&mut self.files, 1)?;
        if let Some(counts) = counts {
            add(&mut self.lines.added, counts.added)?;
            add(&mut self.lines.deleted, counts.deleted)?;
        }
        Ok(())
    }

    pub(super) fn graph(
        &mut self,
        path: String,
        counts: Option<Counts>,
        sizes: Option<(usize, usize)>,
    ) -> io::Result<()> {
        self.add(counts)?;
        self.graph
            .get_or_insert_with(Box::default)
            .push(path, counts, sizes)
    }

    pub(super) fn write_to(self, out: &mut Patch) -> io::Result<()> {
        if self.files == 0 {
            return Ok(());
        }
        if !out.bytes.is_empty() {
            return Err(super::unsupported());
        }
        if let Some(graph) = self.graph {
            graph.write_to(out)?;
        }
        let suffix = |n| if n == 1 { "" } else { "s" };
        let files = self.files;
        let Counts { added, deleted } = self.lines;
        write!(out, " {files} file{} changed", suffix(files))?;
        if added > 0 || deleted == 0 {
            write!(out, ", {added} insertion{}(+)", suffix(added))?;
        }
        if deleted > 0 || added == 0 {
            write!(out, ", {deleted} deletion{}(-)", suffix(deleted))?;
        }
        writeln!(out)
    }
}

#[test]
fn expired_line_computation_cannot_return_counts() {
    assert!(matches!(
        count(b"old\n", b"new\n", true, Instant::now()),
        Err(e) if e.kind() == io::ErrorKind::TimedOut
    ));
}
