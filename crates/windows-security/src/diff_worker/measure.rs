//! Measure a completed replay without executing Git or following its config.
//! The stage is a read-only copy of the whole clone. The start tree and
//! configuration fingerprint come from the host, not from a ref in this copy.
mod files;
mod refs;
pub(super) use refs::query_head;
pub(super) mod staged;
pub(super) mod status;
mod tree;
use super::*;
use crate::measurement::{Baseline, Measurement, ORIGIN_DIR};
use gix_hash::Kind;
use patch::Version;
use std::collections::BTreeMap;
pub(super) use tree::expand_index;

const MAX_ENTRIES: usize = 32_768;
const MAX_DEPTH: usize = 64;

struct Budget(usize);
impl Budget {
    fn consume(&mut self, n: usize) -> io::Result<()> {
        self.0 = self.0.checked_sub(n).ok_or(io::ErrorKind::FileTooLarge)?;
        Ok(())
    }
}

fn compare(
    root: &Path,
    store: &gix_odb::Handle,
    start: ObjectId,
    budget: &mut Budget,
) -> io::Result<(ObjectId, Vec<u8>)> {
    let hash = start.kind();
    let data = read(&root.join(".git/index"), 64 << 20)?;
    let index = index::parse(&data, hash)?;
    // The clone is checked out with core.autocrlf=false. Tracked eol
    // attributes still apply. Never evaluate helpers or external filters.
    let settings = config::Settings {
        format: hash,
        autocrlf: false,
        ignore_case: true,
        ..Default::default()
    };
    // Replay keeps its original root-only restriction for reversible patches.
    let mut rules = attributes::Attributes::load(
        root,
        &mut Directories::default(),
        &index,
        store,
        &settings,
        attributes::Usage::Replay,
    )?;
    let files = files::collect(root, &index, settings.ignore_case, false, None)?;
    let base = tree::flatten(store, start, budget, tree::Gitlinks::Reject)?;
    if base
        .keys()
        .any(|name| attributes::rule_directory(name).is_some_and(|d| !d.is_empty()))
    {
        return Err(unsupported());
    }
    let mut patch = patch::Patch::default();
    let mut result = tree::Builder::default();
    let mut buf = Vec::new();
    let mut staged = Vec::new();
    for path in base
        .keys()
        .chain(files.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        let before = if let Some(&(mode, id)) = base.get(path) {
            let data = original(store, id, &mut buf)?;
            budget.consume(data.len())?;
            Some(Version { id, mode, data })
        } else {
            None
        };
        let mut bytes;
        let after = if let Some(&mode) = files.get(path) {
            bytes = read(&root.join(path), MAX_FILE as u64)?;
            budget.consume(bytes.len())?;
            let digest = rules.for_path(path).eol;
            // Under text=auto Git preserves CRLF already in the current
            // index, which can differ from both the base and the worktree.
            let indexed = if digest.is_auto_text()
                && bytes.contains(&b'\r')
                && let Ok(i) = index.binary_search_by(|e| e.path.cmp(path))
            {
                let entry = &index[i];
                if let Some(base) = &before
                    && entry.id == base.id
                {
                    base.data
                } else {
                    let blob = original(store, entry.id, &mut staged)?;
                    budget.consume(blob.len())?;
                    blob
                }
            } else {
                &[][..]
            };
            attributes::clean(&mut bytes, indexed, digest)?;
            let id = blob_id(hash, &bytes)?;
            result.add(path, mode, id)?;
            Some(Version {
                id,
                mode,
                data: &bytes,
            })
        } else {
            None
        };
        patch.change(patch::Format::Replay(hash), path, before, after, false)?;
    }
    Ok((result.finish(hash)?, patch.finish()?))
}

pub(super) fn run(root: &Path, baseline: Baseline) -> io::Result<Vec<u8>> {
    let git = root.join(".git");
    let origin = git.join(ORIGIN_DIR);
    for dir in [&git, &origin] {
        repository::layout(dir)?;
        // Replay always uses a fresh, independent clone and origin.
        if dir.join("worktrees").try_exists()?
            || !dir.join("refs").is_dir()
            || !dir.join("objects").is_dir()
            || !dir.join("HEAD").is_file()
        {
            return Err(unsupported());
        }
    }
    if Baseline::capture(root, &baseline.start_tree)?.configuration != baseline.configuration {
        return Err(unsupported());
    }
    let start = ObjectId::from_hex(baseline.start_tree.as_bytes()).map_err(|_| unsupported())?;
    let mut budget = Budget(512 << 20);
    let store = objects(&git, start.kind())?;
    let (tree, diff) = compare(root, &store, start, &mut budget)?;
    let origin_refs = refs::collect(&origin, start.kind(), &mut budget)?;
    Measurement {
        final_tree: tree.to_string(),
        diff,
        origin_refs,
    }
    .encode()
}

#[cfg(test)]
mod tests;
