//! Compare a committed tree to the index, working tree or another commit.
//! Only the working comparison may use edited content as an endpoint.
use super::*;

#[derive(Default)]
pub(super) struct Pair<'a> {
    previous: Option<(u32, ObjectId)>,
    pub(super) entry: Option<&'a index::Entry>,
    // One bit per nonzero stage (ancestor, ours, theirs). Never infer
    // conflict state from HEAD or from the presence of a working file.
    pub(super) conflict: u8,
}

impl Pair<'_> {
    pub(super) fn tracked(&self) -> bool {
        self.entry.is_some() || self.conflict != 0
    }

    pub(super) fn code(&self) -> char {
        match (self.previous, self.entry) {
            (None, Some(_)) => 'A',
            (Some(_), None) => 'D',
            (Some(old), Some(new)) if old != (new.mode, new.id) => 'M',
            _ => ' ',
        }
    }
}

pub(super) struct Head {
    pub(super) branch: Option<String>,
    pub(super) base: Option<tree::Base>,
}

pub(super) fn head(
    git: &Path,
    store: &gix_odb::Handle,
    settings: &config::Settings,
    budget: &mut Budget,
    coverage: Coverage,
    links: tree::Gitlinks,
) -> io::Result<Head> {
    let (branch, tree) = refs::head_tree(git, store, settings, budget)?;
    let base = tree
        .map(|tree| tree::flatten(store, tree, budget, links))
        .transpose()?;
    if let Some(base) = &base {
        coverage.check(base.keys().map(String::as_str))?;
    }
    Ok(Head { branch, base })
}

pub(super) fn compare<'a>(
    base: &'a tree::Base,
    entries: &'a [index::Entry],
    names: &mut index::Names<'a>,
    filter: Option<&str>,
    no_renames: bool,
) -> io::Result<BTreeMap<&'a str, Pair<'a>>> {
    let mut pairs = BTreeMap::new();
    for (path, &old) in base {
        names.insert(path)?;
        if !selected(filter, path) {
            continue;
        }
        pairs.insert(
            path.as_str(),
            Pair {
                previous: Some(old),
                ..Pair::default()
            },
        );
    }
    let mut added = false;
    for entry in entries {
        if entry.stage == 0 {
            names.check_spelling(&entry.path)?;
        } else {
            names.insert(&entry.path)?;
        }
        if !selected(filter, &entry.path) {
            continue;
        }
        let pair = pairs.entry(&entry.path).or_default();
        if entry.stage != 0 {
            pair.conflict |= 1 << (entry.stage - 1);
            continue;
        }
        added |= pair.previous.is_none();
        pair.entry = Some(entry);
    }
    if !no_renames && added && pairs.values().any(|pair| !pair.tracked()) {
        return Err(ambiguous_rename());
    }
    Ok(pairs)
}

pub(in crate::diff_worker) fn ambiguous_rename() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "possible rename, use --no-renames for separate additions and deletions",
    )
}

// A local diff driver can change the presentation of staged data. The
// verified index rules are already loaded. Check for untracked overrides
// even when there is no need to open the working file itself.
fn check_parents(
    root: &Path,
    path: &str,
    checked: &mut HashSet<PathBuf>,
    directories: &Directories,
) -> io::Result<()> {
    for (end, _) in path.match_indices('/') {
        let dir = root.join(&path[..end]);
        if checked.contains(&dir) {
            continue;
        }
        match fs::metadata(&dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(e),
            Ok(meta) if !meta.is_dir() => break,
            Ok(_) => (),
        }
        if !directories.rule_dirs.contains(&dir) && dir.join(attributes::NAME).try_exists()? {
            return Err(unsupported());
        }
        checked.insert(dir);
    }
    Ok(())
}

fn version<'a>(
    store: &gix_odb::Handle,
    entry: Option<(u32, ObjectId)>,
    buffer: &'a mut Vec<u8>,
    budget: &mut Budget,
) -> io::Result<Option<Version<'a>>> {
    let Some((mode, id)) = entry else {
        return Ok(None);
    };
    let data = original(store, id, buffer)?;
    budget.consume(data.len())?;
    Ok(Some(Version { mode, id, data }))
}

// Verify every link before filtering. With --ignore-submodules=all a
// changed pointer at the same path is omitted, but type changes and
// unresolved or one-sided links need different comparison semantics.
fn check_endpoints(
    base: &tree::Base,
    entries: &[index::Entry],
    links: tree::Gitlinks,
) -> io::Result<()> {
    if base.values().any(|(_, id)| id.is_null()) {
        return Err(unsupported());
    }
    let mut paired = 0;
    for entry in entries {
        if entry.id.is_null() {
            return Err(unsupported());
        }
        match entry.mode {
            0o100644 | 0o100755 => (),
            0o160000
                if links == tree::Gitlinks::Opaque
                    && entry.stage == 0
                    && matches!(base.get(&entry.path), Some((0o160000, _))) =>
            {
                paired += 1
            }
            _ => return Err(unsupported()),
        }
    }
    if paired != base.values().filter(|(mode, _)| *mode == 0o160000).count() {
        return Err(unsupported());
    }
    Ok(())
}

pub(in crate::diff_worker) fn run(
    root: &Path,
    settings: &config::Settings,
    entries: &[index::Entry],
    filter: Option<&str>,
    source: Source,
    coverage: Coverage,
    presentation: Output,
) -> io::Result<Vec<u8>> {
    let git = root.join(".git");
    let store = objects(&git, settings.format)?;
    let mut budget = Budget(512 << 20);
    let scoped = scoped_links(source, filter, settings).is_some();
    let links = if scoped || matches!(source, Source::IndexIgnoringSubmodules { .. }) {
        tree::Gitlinks::Opaque
    } else {
        tree::Gitlinks::Reject
    };
    let mut names = index::Names::default();
    let actual_index = entries;
    let committed;
    let (base, entries, cached, no_renames) = match source {
        Source::Commits { base, no_renames } => {
            if settings.partial || base == crate::git_head::Revision::HEAD.into() {
                return Err(unsupported());
            }
            if let Some(path) = filter
                && path != "."
            {
                // Only labels read from verified trees may be device names.
                if path.contains('^') {
                    return Err(unsupported());
                }
                crate::git_head::check_blob_path(path)?;
            }
            let ids = refs::comparison_trees(&git, &store, settings.format, &mut budget, base)?;
            let (before, after) = tree::pair(&store, ids, &mut budget)?;
            // Both leaves are object labels, never working paths. Only
            // strict directory prefixes participate in check_parents.
            names = index::Names::new(index::Labels::CommitFiles);
            coverage.check(before.keys().chain(after.keys()).map(String::as_str))?;
            // The newer tree has exactly one resolved version of each file.
            // Compare through the same path ordering and rename checks as
            // an index diff. Reject file/directory transitions and aliases
            // across endpoints, even outside a selected subtree.
            committed = after
                .into_iter()
                .map(|(path, (mode, id))| index::Entry {
                    path,
                    mode,
                    stat_size: 0,
                    id,
                    stage: 0,
                    skip_worktree: false,
                })
                .collect::<Vec<_>>();
            for entry in &committed {
                names.insert(&entry.path)?;
            }
            (before, committed.as_slice(), true, no_renames)
        }
        Source::Index { no_renames } | Source::IndexIgnoringSubmodules { no_renames } => {
            let base = head(&git, &store, settings, &mut budget, coverage, links)?
                .base
                .unwrap_or_default();
            (base, entries, true, no_renames)
        }
        Source::Against {
            base,
            cached,
            no_renames,
        } => {
            // An explicit revision always requires a verified commit.
            // Only implicit --cached may start from an empty unborn tree.
            if settings.partial && base != crate::git_head::Revision::HEAD {
                return Err(unsupported());
            }
            let (tree, _) =
                refs::comparison_trees(&git, &store, settings.format, &mut budget, base.into())?;
            let before = tree::flatten(&store, tree, &mut budget, links)?;
            coverage.check(before.keys().map(String::as_str))?;
            (before, entries, cached, no_renames)
        }
        Source::Head { no_renames } => (
            head(&git, &store, settings, &mut budget, coverage, links)?
                .base
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HEAD has no commit"))?,
            entries,
            false,
            no_renames,
        ),
        Source::Worktree { .. } => return Err(unsupported()),
    };
    if scoped || source.metadata_names(presentation) || matches!(source, Source::Commits { .. }) {
        check_endpoints(&base, entries, links)?;
    }
    // For working comparisons only the effective versions determine ambiguous
    // pairs. An indexed addition may have disappeared in the meantime.
    let pairs = compare(&base, entries, &mut names, filter, !cached || no_renames)?;
    if source.metadata_names(presentation) {
        // Compare verified modes and IDs without loading the blobs.
        // No checkout, attribute driver or working conflict can affect this.
        let mut output = patch::Patch::default();
        for (path, pair) in pairs {
            if pair.entry.is_some_and(|entry| entry.mode == 0o160000) {
                continue;
            }
            let code = if pair.conflict != 0 { 'U' } else { pair.code() };
            if code != ' ' {
                output.named(settings, presentation, code, path)?;
            }
        }
        return output.finish();
    }
    let mut directories = Directories::default();
    // Attribute selection depends on the actual checkout even when
    // the patch compares two immutable trees.
    let mut attributes = attributes::Attributes::load(
        root,
        &mut directories,
        actual_index,
        &store,
        settings,
        attributes::Usage::Report(filter),
    )?;
    let mut checked = HashSet::new();
    let mut output = patch::Patch::default();
    let mut old = Vec::new();
    let mut new = Vec::new();
    let (mut added, mut deleted) = (false, false);
    for (path, pair) in pairs {
        if pair.conflict != 0 {
            return Err(unsupported());
        }
        // A verified absent skip-worktree path still represents its
        // indexed version when comparing the working tree to HEAD.
        let use_index = cached || pair.entry.is_some_and(|entry| entry.skip_worktree);
        if use_index && pair.code() == ' ' {
            continue;
        }
        check_parents(root, path, &mut checked, &directories)?;
        let rules = attributes.for_path(path);
        let before = version(&store, pair.previous, &mut old, &mut budget)?;
        let indexed = match (before, pair.entry) {
            (Some(v), Some(e)) if v.id == e.id => Some(Version { mode: e.mode, ..v }),
            (_, entry) => version(&store, entry.map(|e| (e.mode, e.id)), &mut new, &mut budget)?,
        };
        let mut data;
        let after = match (use_index, indexed) {
            (true, _) => indexed,
            // Even a recreated file is untracked after a staged deletion.
            (false, None) => None,
            (false, Some(indexed)) => {
                data = directories.worktree(root, path)?;
                budget.consume(data.as_ref().map_or(0, Vec::len))?;
                working_version(indexed, data.as_mut(), rules.eol)?
            }
        };
        added |= before.is_none() && after.is_some();
        deleted |= before.is_some() && after.is_none();
        if !no_renames && added && deleted {
            return Err(ambiguous_rename());
        }
        output.change(
            patch::Format::Display {
                git: &git,
                store: &store,
                settings,
                output: presentation,
            },
            path,
            before,
            after,
            rules.binary_diff,
        )?;
    }
    output.finish()
}
