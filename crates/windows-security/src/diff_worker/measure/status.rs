//! Porcelain v1 at the repository root. Share replay's verified tree,
//! ignored-file selection and index-aware text conversion. Unlike replay,
//! status compares two separate pairs and never stages untracked files.
use super::*;

fn record(
    out: &mut patch::Patch,
    settings: &config::Settings,
    x: char,
    y: char,
    name: &str,
) -> io::Result<()> {
    let name = settings.quote(name);
    if name.contains(' ') && !name.starts_with('"') {
        writeln!(out, "{x}{y} \"{name}\"")
    } else {
        writeln!(out, "{x}{y} {name}")
    }
}

pub(in crate::diff_worker) fn run(
    root: &Path,
    settings: &config::Settings,
    entries: &[index::Entry],
    no_renames: bool,
) -> io::Result<Vec<u8>> {
    let mut budget = Budget(512 << 20);
    let git = root.join(".git");
    let store = objects(&git, settings.format)?;
    let base = match refs::head_tree(&git, &store, settings.format, &mut budget)? {
        Some(tree) => tree::flatten(&store, tree, &mut budget)?,
        None => BTreeMap::new(),
    };
    let mut attributes =
        attributes::Attributes::load(root, &mut Directories::default(), entries, &store, settings)?;
    let files = files::collect(root, entries, settings.ignore_case)?;
    let index: BTreeMap<_, _> = entries.iter().map(|e| (&e.path, e)).collect();
    let mut names = index::Names::default();
    for path in base.keys() {
        names.insert(path)?;
    }
    let mut output = patch::Patch::default();
    let mut buf = Vec::new();
    let mut added = false;
    let mut deleted = false;
    for path in base
        .keys()
        .chain(index.keys().copied())
        .collect::<std::collections::BTreeSet<_>>()
    {
        names.check_spelling(path)?;
        let entry = index.get(path);
        let staged = match (base.get(path), entry) {
            (None, Some(_)) => {
                added = true;
                'A'
            }
            (Some(_), None) => {
                deleted = true;
                'D'
            }
            (Some(old), Some(new)) if *old != (new.mode, new.id) => 'M',
            _ => ' ',
        };
        if added && deleted && !no_renames {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "possible rename, append --no-renames for separate additions and deletions",
            ));
        }
        let unstaged = if let Some(entry) = entry {
            let old = original(&store, entry.id, &mut buf)?;
            budget.consume(old.len())?;
            if files.contains_key(path) {
                let mut data = read(&root.join(path), MAX_FILE as u64)?;
                budget.consume(data.len())?;
                attributes::clean(&mut data, old, attributes.digest(path))?;
                if old == data { ' ' } else { 'M' }
            } else {
                'D'
            }
        } else {
            ' '
        };
        if staged != ' ' || unstaged != ' ' {
            record(&mut output, settings, staged, unstaged, path)?;
        }
    }
    for path in files.keys() {
        if !index.contains_key(path) {
            names.check_spelling(path)?;
            record(&mut output, settings, '?', '?', path)?;
        }
    }
    Ok(output.0)
}
