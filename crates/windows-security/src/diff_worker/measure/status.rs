//! Short status and porcelain v1. Share replay's verified tree,
//! ignored-file selection and index-aware text conversion. Unlike replay,
//! status compares two separate pairs and never stages untracked files.
use super::*;
use crate::git_status::{Options, Untracked};
use std::borrow::Cow;

// Sort and group root-relative paths first. Only short output is relative
// to the shell cwd. A directory containing cwd can itself collapse.
fn relative<'a>(cwd: &str, path: &'a str) -> Cow<'a, str> {
    if cwd == "." {
        return Cow::Borrowed(path);
    }
    let mut suffix = path;
    let mut parents = 0;
    for component in cwd.split('/') {
        if parents == 0
            && let Some(rest) = suffix.strip_prefix(component)
            && (rest.is_empty() || rest.starts_with('/'))
        {
            suffix = rest.strip_prefix('/').unwrap_or(rest);
        } else {
            parents += 1;
        }
    }
    if parents == 0 {
        return Cow::Borrowed(if suffix.is_empty() { "./" } else { suffix });
    }
    Cow::Owned("../".repeat(parents) + suffix)
}

// Index names are sorted. A missing tracked file still keeps its parent
// expanded, whereas an entirely untracked subtree appears just once.
fn collapsed<'a>(entries: &[index::Entry], path: &'a str) -> Option<&'a str> {
    for (slash, _) in path.match_indices('/') {
        if entries
            .binary_search_by(|e| e.path.as_str().cmp(&path[..slash]))
            .is_ok()
        {
            // A directory now occupies an indexed file's path. Normal
            // status shows the deletion. -uall also shows its contents.
            return None;
        }
        let prefix = &path[..=slash];
        let i = entries.partition_point(|e| e.path.as_str() < prefix);
        if !entries.get(i).is_some_and(|e| e.path.starts_with(prefix)) {
            return Some(prefix);
        }
    }
    Some(path)
}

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
    options: Options,
    cwd: &str,
    coverage: Coverage,
) -> io::Result<Vec<u8>> {
    let cwd = if options.short { cwd } else { "." };
    let mut budget = Budget(512 << 20);
    let git = root.join(".git");
    let store = objects(&git, settings.format)?;
    let head = staged::head(
        &git,
        &store,
        settings,
        &mut budget,
        coverage,
        tree::Gitlinks::Reject,
    )?;
    let mut output = patch::Patch::default();
    if options.branch {
        match head.branch {
            Some(name) if head.base.is_none() => writeln!(output, "## No commits yet on {name}")?,
            Some(name) => writeln!(output, "## {name}")?,
            None => writeln!(output, "## HEAD (no branch)")?,
        }
    }
    let base = head.base.unwrap_or_default();
    let mut attributes = attributes::Attributes::load(
        root,
        &mut Directories::default(),
        entries,
        &store,
        settings,
        attributes::Usage::Report(None),
    )?;
    let require_ignored_target =
        coverage == Coverage::OmittedTarget && options.untracked != Untracked::No;
    let rule_store =
        (settings.worktree_config && options.untracked != Untracked::No).then_some(&store);
    let files = files::collect(
        root,
        entries,
        settings.ignore_case,
        require_ignored_target,
        rule_store,
    )?;
    let mut names = index::Names::default();
    let pairs = staged::compare(&base, entries, &mut names, None, options.no_renames)?;
    let mut buf = Vec::new();
    for (&path, pair) in &pairs {
        if pair.conflict != 0 {
            let (x, y) = match pair.conflict {
                1 => ('D', 'D'),
                2 => ('A', 'U'),
                3 => ('U', 'D'),
                4 => ('U', 'A'),
                5 => ('D', 'U'),
                6 => ('A', 'A'),
                7 => ('U', 'U'),
                _ => return Err(unsupported()),
            };
            record(&mut output, settings, x, y, &relative(cwd, path))?;
            continue;
        }
        let staged = pair.code();
        // A skipped path's absence has already been verified. Keep the
        // staged column but never report a working deletion for it.
        let unstaged = if let Some(entry) = pair.entry.filter(|e| !e.skip_worktree) {
            let old = original(&store, entry.id, &mut buf)?;
            budget.consume(old.len())?;
            if files.contains_key(path) {
                let mut data = read(&root.join(path), MAX_FILE as u64)?;
                budget.consume(data.len())?;
                // Git status notices a size change even when LF conversion
                // produces the same blob. Never trust the stat cache to
                // certify a clean file. Tree-only entries lack this field.
                let resized = entry.stat_size != 0 && entry.stat_size as usize != data.len();
                attributes::clean(&mut data, old, attributes.for_path(path).eol)?;
                if resized || old != data { 'M' } else { ' ' }
            } else {
                'D'
            }
        } else {
            ' '
        };
        if staged != ' ' || unstaged != ' ' {
            record(
                &mut output,
                settings,
                staged,
                unstaged,
                &relative(cwd, path),
            )?;
        }
    }
    let mut last = None;
    for path in files.keys() {
        if pairs.get(path.as_str()).is_some_and(staged::Pair::tracked) {
            continue;
        }
        names.check_spelling(path)?;
        let name = match options.untracked {
            Untracked::Normal => collapsed(entries, path),
            Untracked::All => Some(path.as_str()),
            Untracked::No => None,
        };
        if let Some(name) = name
            && last != Some(name)
        {
            record(&mut output, settings, '?', '?', &relative(cwd, name))?;
            last = Some(name);
        }
    }
    output.finish()
}
