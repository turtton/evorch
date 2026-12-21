//! Verify each object reached from the host-supplied tree and compute the
//! result using Git's canonical directory ordering, without writing an index.
use super::*;
use gix_object::{Tree, TreeRef, WriteTo, tree::Entry};

pub(super) type Base = BTreeMap<String, (u32, ObjectId)>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Gitlinks {
    Reject,
    Opaque,
}

pub(super) fn flatten(
    store: &gix_odb::Handle,
    start: ObjectId,
    budget: &mut Budget,
    links: Gitlinks,
) -> io::Result<Base> {
    flatten_roots(
        store,
        vec![(String::new(), start, 0)],
        budget,
        &mut Budget(MAX_ENTRIES),
        &mut Budget(32 << 20),
        links,
        index::Labels::Checkout,
    )
}

/// Both endpoints share the entry, path and object limits. Each tree
/// must independently satisfy the path, mode and alias checks.
pub(super) fn pair(
    store: &gix_odb::Handle,
    trees: (ObjectId, ObjectId),
    budget: &mut Budget,
) -> io::Result<(Base, Base)> {
    let mut remaining = Budget(MAX_ENTRIES);
    let mut paths = Budget(32 << 20);
    let mut read = |id| {
        flatten_roots(
            store,
            vec![(String::new(), id, 0)],
            budget,
            &mut remaining,
            &mut paths,
            Gitlinks::Reject,
            index::Labels::CommitFiles,
        )
    };
    Ok((read(trees.0)?, read(trees.1)?))
}

// Expand only the trees actually named by the verified index. Never
// consult HEAD or the worktree. Charge a repeated tree at every prefix.
pub(in crate::diff_worker) fn expand_index(
    store: &gix_odb::Handle,
    entries: Vec<index::Entry>,
) -> io::Result<Vec<index::Entry>> {
    expand_with_limits(store, entries, Budget(MAX_ENTRIES), Budget(32 << 20))
}

pub(super) fn expand_with_limits(
    store: &gix_odb::Handle,
    mut entries: Vec<index::Entry>,
    mut remaining: Budget,
    mut paths: Budget,
) -> io::Result<Vec<index::Entry>> {
    let mut roots = Vec::new();
    remaining.consume(entries.len())?;
    for entry in &entries {
        paths.consume(entry.path.len())?;
        if entry.sparse_directory() {
            let depth = entry.path.matches('/').count();
            roots.push((entry.path.clone(), entry.id, depth));
        }
    }
    // Apply the same opaque gitlink treatment as a full logical index.
    let expanded = flatten_roots(
        store,
        roots,
        &mut Budget(512 << 20),
        &mut remaining,
        &mut paths,
        Gitlinks::Opaque,
        index::Labels::Checkout,
    )?;
    entries.retain(|e| !e.sparse_directory());
    entries.extend(expanded.into_iter().map(|(path, (mode, id))| index::Entry {
        path,
        mode,
        stat_size: 0,
        id,
        stage: 0,
        skip_worktree: true,
    }));
    entries.sort_unstable_by(|a, b| (&a.path, a.stage).cmp(&(&b.path, b.stage)));
    let mut names = index::Names::default();
    for group in entries.chunk_by(|a, b| a.path == b.path) {
        let first = &group[0];
        if group.len() > 1 && first.stage == 0 {
            return Err(unsupported());
        }
        names.insert(&first.path)?;
    }
    Ok(entries)
}

fn flatten_roots(
    store: &gix_odb::Handle,
    mut pending: Vec<(String, ObjectId, usize)>,
    budget: &mut Budget,
    remaining: &mut Budget,
    path_bytes: &mut Budget,
    links: Gitlinks,
    labels: index::Labels,
) -> io::Result<Base> {
    let mut base = Base::new();
    let mut buf = Vec::new();
    while let Some((prefix, id, depth)) = pending.pop() {
        if depth >= MAX_DEPTH {
            return Err(unsupported());
        }
        let obj = store.find(&id, &mut buf).map_err(|_| unsupported())?;
        budget.consume(obj.data.len())?;
        if obj.kind != gix_object::Kind::Tree
            || gix_object::compute_hash(id.kind(), obj.kind, obj.data).map_err(|_| unsupported())?
                != id
        {
            return Err(unsupported());
        }
        let tree = TreeRef::from_bytes(obj.data, id.kind()).map_err(|_| unsupported())?;
        remaining.consume(tree.entries.len())?;
        if !tree.entries.windows(2).all(|w| w[0] < w[1]) {
            return Err(unsupported());
        }
        for entry in tree.entries {
            let part = std::str::from_utf8(entry.filename).map_err(|_| unsupported())?;
            let mode = u32::from(entry.mode.value());
            if labels == index::Labels::CommitFiles && matches!(mode, 0o100644 | 0o100755) {
                crate::relative::check_git_label(part)?;
            } else {
                crate::relative::check_long_name(part)?;
            }
            let name = format!("{prefix}{part}");
            path_bytes.consume(name.len())?;
            if part.eq_ignore_ascii_case(".git")
                || (part.eq_ignore_ascii_case(attributes::NAME)
                    && (part != attributes::NAME || !matches!(mode, 0o100644 | 0o100755)))
            {
                return Err(unsupported());
            }
            match mode {
                0o040000 => pending.push((format!("{name}/"), entry.oid.to_owned(), depth + 1)),
                0o160000 if links == Gitlinks::Reject => return Err(unsupported()),
                0o100644 | 0o100755 | 0o160000 => {
                    if base.insert(name, (mode, entry.oid.to_owned())).is_some() {
                        return Err(unsupported());
                    }
                }
                _ => return Err(unsupported()),
            }
        }
    }
    let mut names = index::Names::new(labels);
    for name in base.keys() {
        names.insert(name)?;
    }
    Ok(base)
}

#[derive(Default)]
pub(super) struct Builder(BTreeMap<String, Tree>);

impl Builder {
    pub(super) fn add(&mut self, path: &str, mode: u32, oid: ObjectId) -> io::Result<()> {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        self.0
            .entry(parent.to_owned())
            .or_default()
            .entries
            .push(Entry {
                filename: name.into(),
                mode: mode.try_into().map_err(|_| unsupported())?,
                oid,
            });
        Ok(())
    }

    pub(super) fn finish(mut self, hash: Kind) -> io::Result<ObjectId> {
        self.0.entry(String::new()).or_default();
        let mut bytes = Vec::new();
        // A child sorts after its parent. Pop it first, hash it and attach
        // just its ID to the parent. Empty directories have no Git entry.
        while let Some((path, mut tree)) = self.0.pop_last() {
            tree.entries.sort_unstable();
            bytes.clear();
            tree.write_to(&mut bytes)?;
            let id = gix_object::compute_hash(hash, gix_object::Kind::Tree, &bytes)
                .map_err(|_| unsupported())?;
            if path.is_empty() {
                return Ok(id);
            }
            self.add(&path, 0o040000, id)?;
        }
        Err(unsupported())
    }
}
