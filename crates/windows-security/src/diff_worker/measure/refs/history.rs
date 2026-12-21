//! A bounded history of verified commits. No external revision parsers,
//! formatters, reflog, replacement objects, or index and worktree reads.
mod tracking;
use super::*;
pub(super) use tracking::divergence;

const MAX_EDGES: usize = 4096;
use crate::git_head::{Format, History};
use std::{cmp::Reverse, collections::BinaryHeap};

/// Return the verified commit and tree, without reading beyond the
/// requested endpoint (which can itself be a shallow root).
pub(super) fn select(
    git: &Path,
    store: &gix_odb::Handle,
    first: &Tip<'_>,
    base: crate::git_patch::CommitBase,
    budget: &mut Budget,
) -> io::Result<(ObjectId, ObjectId)> {
    let depth = base.first.depth();
    let steps = depth + u8::from(base.second_parent);
    if steps == 0 {
        return Ok((first.id, first.commit.tree()));
    }
    let mut buf = Vec::new();
    let mut walk = Walk::start(git, store, first.id, budget, &mut buf)?;
    let mut step = |tip: &Tip<'_>, position, budget: &mut Budget| {
        if position < depth {
            return walk.next(tip, true, store, budget)?.ok_or_else(unsupported);
        }
        // ^2 names the second recorded parent, independent of dates.
        // Do not enqueue or read any of its siblings.
        if walk.shallow.contains(&tip.id) {
            return Err(unsupported());
        }
        walk.edges.consume(tip.commit.parents.len())?;
        tip.commit.parents().nth(1).ok_or_else(unsupported)
    };
    let mut id = step(first, 0, budget)?;
    for position in 1..steps {
        let current = verified_commit(store, id, budget, &mut buf)?;
        id = step(&current, position, budget)?;
    }
    let selected = verified_commit(store, id, budget, &mut buf)?;
    Ok((selected.id, selected.commit.tree()))
}

pub(super) fn abbreviate(git: &Path, store: &gix_odb::Handle, id: ObjectId) -> io::Result<String> {
    short_id(store, id, abbreviation_width(git, store)?)
}

pub(super) fn report(
    git: &Path,
    store: &gix_odb::Handle,
    first: Tip<'_>,
    options: History,
    budget: &mut Budget,
) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut walk = Walk::start(git, store, first.id, budget, &mut buf)?;
    let width = if options.format == Format::Short {
        abbreviation_width(git, store)?
    } else {
        0
    };
    let mut output = patch::Patch::default();
    let mut append =
        |tip: Tip<'_>, last: bool, budget: &mut Budget| -> io::Result<Option<ObjectId>> {
            let id = tip.id;
            let commit = &tip.commit;
            timestamp(commit)?;
            if commit.encoding.is_some_and(|name| {
                !name.eq_ignore_ascii_case(b"utf-8") && !name.eq_ignore_ascii_case(b"utf8")
            }) || commit.message.contains(&0)
            {
                return Err(unsupported());
            }
            let message = std::str::from_utf8(commit.message).map_err(|_| unsupported())?;
            match options.format {
                Format::Id => write!(output, "{id}")?,
                Format::Message => output.write_all(message.as_bytes())?,
                style => {
                    match style {
                        Format::Oneline => write!(output, "{id} ")?,
                        Format::Short => write!(output, "{} ", short_id(store, id, width)?)?,
                        _ => {}
                    }
                    subject(&mut output, message)?;
                }
            }
            writeln!(output)?;
            if last {
                return Ok(None);
            }
            walk.next(&tip, options.first_parent, store, budget)
        };
    let mut parent = append(first, options.count == 1, budget)?;
    for step in 1..options.count {
        let Some(id) = parent else { break };
        parent = append(
            verified_commit(store, id, budget, &mut buf)?,
            step + 1 == options.count,
            budget,
        )?;
    }
    output.finish()
}

/// Git records local roots even when their parents are still present.
/// Validate the entire list before looking up any additional objects.
fn boundaries(
    git: &Path,
    store: &gix_odb::Handle,
    head: ObjectId,
    budget: &mut Budget,
    buf: &mut Vec<u8>,
) -> io::Result<HashSet<ObjectId>> {
    if git.join("info/grafts").try_exists()? || git.join("shallow.lock").try_exists()? {
        return Err(unsupported());
    }
    let mut ids = HashSet::new();
    let path = git.join("shallow");
    if !path.try_exists()? {
        return Ok(ids);
    }
    let width = head.kind().len_in_hex();
    let data = read(&path, (MAX_REFS * (width + 2)) as u64)?;
    let text = std::str::from_utf8(&data).map_err(|_| unsupported())?;
    if text.is_empty() {
        return Err(unsupported());
    }
    for line in text.lines() {
        if ids.len() == MAX_REFS || !oid(line, width) {
            return Err(unsupported());
        }
        let id = ObjectId::from_hex(line.as_bytes()).map_err(|_| unsupported())?;
        if id.is_null() || !ids.insert(id) {
            return Err(unsupported());
        }
    }
    for &id in &ids {
        if id != head {
            verified_commit(store, id, budget, buf)?;
        }
    }
    Ok(ids)
}

// Git's default date walk visits the newest *discovered* commit. Equal
// timestamps keep discovery order, including the order of a merge's parents.
// Track only keys in the queue. Every object read, even for a queued parent
// outside the final output window, consumes the shared byte budget.
struct Walk {
    edges: Budget,
    seen: HashSet<ObjectId>,
    shallow: HashSet<ObjectId>,
    queue: BinaryHeap<(u64, Reverse<usize>, ObjectId)>,
    scratch: Vec<u8>,
}

impl Walk {
    fn start(
        git: &Path,
        store: &gix_odb::Handle,
        head: ObjectId,
        budget: &mut Budget,
        buf: &mut Vec<u8>,
    ) -> io::Result<Self> {
        Ok(Self {
            shallow: boundaries(git, store, head, budget, buf)?,
            edges: Budget(MAX_EDGES),
            seen: HashSet::from([head]),
            queue: BinaryHeap::new(),
            scratch: Vec::new(),
        })
    }

    fn next(
        &mut self,
        tip: &Tip<'_>,
        first_parent: bool,
        store: &gix_odb::Handle,
        budget: &mut Budget,
    ) -> io::Result<Option<ObjectId>> {
        // Reaching a shallow root stops this arm of a merge only.
        if self.shallow.contains(&tip.id) {
            return Ok(self.queue.pop().map(|(_, _, id)| id));
        }
        let commit = &tip.commit;
        self.edges.consume(commit.parents.len())?;
        let count = if first_parent {
            1
        } else {
            commit.parents.len()
        };
        for id in commit.parents().take(count) {
            if !self.seen.insert(id) {
                continue;
            }
            if count == 1 && self.queue.is_empty() {
                // A straight line (or --first-parent) needs no lookahead.
                return Ok(Some(id));
            }
            let candidate = verified_commit(store, id, budget, &mut self.scratch)?;
            let time = timestamp(&candidate.commit)?;
            self.queue.push((time, Reverse(self.seen.len()), id));
        }
        Ok(self.queue.pop().map(|(_, _, id)| id))
    }
}

fn timestamp(commit: &gix_object::CommitRef<'_>) -> io::Result<u64> {
    let signature = commit.committer().map_err(|_| unsupported())?;
    let date = signature.time().map_err(|_| unsupported())?;
    date.seconds.try_into().map_err(|_| unsupported())
}

fn subject(out: &mut impl Write, message: &str) -> io::Result<()> {
    let mut started = false;
    for line in message.split('\n') {
        let line = line.trim_end_matches([' ', '\t', '\r']);
        if line.is_empty() {
            if started {
                break;
            }
            continue;
        }
        if started {
            out.write_all(b" ")?;
        }
        out.write_all(line.as_bytes())?;
        started = true;
    }
    Ok(())
}

// Git sizes automatic abbreviations from the approximate *packed* object
// count. Require a complete set of ordinary pack/index pairs.
fn abbreviation_width(git: &Path, store: &gix_odb::Handle) -> io::Result<usize> {
    let packs = git.join("objects/pack");
    if packs.try_exists()? {
        for entry in fs::read_dir(packs)? {
            let entry = entry?;
            let name = entry.file_name().into_string().map_err(|_| unsupported())?;
            if name.to_ascii_lowercase().starts_with("multi-pack-index") {
                return Err(unsupported());
            }
            let path = entry.path();
            let other = match path.extension().and_then(|s| s.to_str()) {
                Some("idx") => "pack",
                Some("pack") => "idx",
                _ => continue,
            };
            if !entry.file_type()?.is_file() || !path.with_extension(other).is_file() {
                return Err(unsupported());
            }
        }
    }
    let packed = store.packed_object_count().map_err(|_| unsupported())?;
    Ok(width(packed))
}

fn width(packed: u64) -> usize {
    (u64::BITS - packed.leading_zeros()).div_ceil(2).max(7) as usize
}

fn short_id(store: &gix_odb::Handle, id: ObjectId, width: usize) -> io::Result<String> {
    for n in width..=id.kind().len_in_hex() {
        let prefix = gix_hash::Prefix::new(&id, n).map_err(|_| unsupported())?;
        match store
            .lookup_prefix(prefix, None)
            .map_err(|_| unsupported())?
        {
            Some(Ok(found)) if found == id => return Ok(prefix.to_string()),
            Some(Err(())) => continue,
            _ => return Err(unsupported()),
        }
    }
    Err(unsupported())
}

#[test]
fn automatic_width_uses_packed_object_count_boundaries() {
    for (count, expected) in [(0, 7), (16383, 7), (16384, 8), (65535, 8), (65536, 9)] {
        assert_eq!(width(count), expected);
    }
}
