//! Git's first comparison is always HEAD to index. Keep that pair
//! independent from the status of any file currently on disk.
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

pub(super) fn head(
    git: &Path,
    store: &gix_odb::Handle,
    hash: Kind,
    budget: &mut Budget,
    coverage: Coverage,
    links: tree::Gitlinks,
) -> io::Result<Option<tree::Base>> {
    let base = refs::head_tree(git, store, hash, budget)?
        .map(|tree| tree::flatten(store, tree, budget, links))
        .transpose()?;
    if let Some(base) = &base {
        coverage.check(base.keys().map(String::as_str))?;
    }
    Ok(base)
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
// index and HEAD validators already rule out nested tracked attributes.
// Check for untracked overrides without loading any working-file contents.
fn check_parents(root: &Path, path: &str, checked: &mut HashSet<PathBuf>) -> io::Result<()> {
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
        if dir.join(".gitattributes").try_exists()? {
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
fn check_cached_names(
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
    let links = if matches!(source, Source::IndexIgnoringSubmodules { .. }) {
        tree::Gitlinks::Opaque
    } else {
        tree::Gitlinks::Reject
    };
    let head = head(&git, &store, settings.format, &mut budget, coverage, links)?;
    let (base, cached, no_renames) = match source {
        Source::Index { no_renames } | Source::IndexIgnoringSubmodules { no_renames } => {
            (head.unwrap_or_default(), true, no_renames)
        }
        Source::Head { no_renames } => (
            head.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HEAD has no commit"))?,
            false,
            no_renames,
        ),
        Source::Worktree { .. } => return Err(unsupported()),
    };
    if source.names_from_index(presentation) {
        check_cached_names(&base, entries, links)?;
    }
    // With HEAD, only the effective working versions determine ambiguous
    // pairs. An indexed addition may have disappeared in the meantime.
    let pairs = compare(
        &base,
        entries,
        &mut index::Names::default(),
        filter,
        !cached || no_renames,
    )?;
    if source.names_from_index(presentation) {
        // The index checksum and all tree hashes have been verified. Git
        // compares modes and IDs here, even if a promised blob is absent.
        // No checkout, attribute driver or working conflict can affect it.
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
        return Ok(output.0);
    }
    let mut directories = Directories::default();
    let mut attributes =
        attributes::Attributes::load(root, &mut directories, entries, &store, settings)?;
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
        check_parents(root, path, &mut checked)?;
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
                working_version(indexed, data.as_mut(), &mut attributes, path)?
            }
        };
        added |= before.is_none() && after.is_some();
        deleted |= before.is_some() && after.is_none();
        if !no_renames && added && deleted {
            return Err(ambiguous_rename());
        }
        output.change(
            patch::Format::Display(&store, settings, presentation),
            path,
            before,
            after,
        )?;
    }
    Ok(output.0)
}
