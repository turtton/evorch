//! Git's first comparison is always HEAD to index. Keep that pair
//! independent from the status of any file currently on disk.
use super::*;

#[derive(Default)]
pub(super) struct Pair<'a> {
    previous: Option<(u32, ObjectId)>,
    pub(super) entry: Option<&'a index::Entry>,
}

impl Pair<'_> {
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
) -> io::Result<tree::Base> {
    match refs::head_tree(git, store, hash, budget)? {
        Some(tree) => tree::flatten(store, tree, budget),
        None => Ok(BTreeMap::new()),
    }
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
                entry: None,
            },
        );
    }
    let mut added = false;
    for entry in entries {
        names.check_spelling(&entry.path)?;
        if !selected(filter, &entry.path) {
            continue;
        }
        let pair = pairs.entry(&entry.path).or_default();
        added |= pair.previous.is_none();
        pair.entry = Some(entry);
    }
    if !no_renames && added && pairs.values().any(|pair| pair.entry.is_none()) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "possible rename, use --no-renames for separate additions and deletions",
        ));
    }
    Ok(pairs)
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

pub(in crate::diff_worker) fn run(
    root: &Path,
    settings: &config::Settings,
    entries: &[index::Entry],
    filter: Option<&str>,
    no_renames: bool,
) -> io::Result<Vec<u8>> {
    let git = root.join(".git");
    let store = objects(&git, settings.format)?;
    let mut budget = Budget(512 << 20);
    let base = head(&git, &store, settings.format, &mut budget)?;
    let pairs = compare(
        &base,
        entries,
        &mut index::Names::default(),
        filter,
        no_renames,
    )?;
    attributes::Attributes::load(root, &mut Directories::default(), entries, &store, settings)?;
    let mut checked = HashSet::new();
    let mut output = patch::Patch::default();
    let mut old = Vec::new();
    let mut new = Vec::new();
    for (path, pair) in pairs {
        if pair.code() == ' ' {
            continue;
        }
        check_parents(root, path, &mut checked)?;
        let before = version(&store, pair.previous, &mut old, &mut budget)?;
        let after = version(
            &store,
            pair.entry.map(|e| (e.mode, e.id)),
            &mut new,
            &mut budget,
        )?;
        output.change(
            patch::Format::Display(&store, settings),
            path,
            before,
            after,
        )?;
    }
    Ok(output.0)
}
