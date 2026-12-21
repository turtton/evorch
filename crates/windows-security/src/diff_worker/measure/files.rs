//! Select the equivalent of git add --all for a regular Windows worktree.
//! This traversal uses the index for tracking and executable bits.
use super::*;
use gix_ignore::{Search, glob::pattern::Case};

struct Selection<'a> {
    tracked: HashMap<&'a str, &'a index::Entry>,
    rule_store: Option<&'a gix_odb::Handle>,
    spelling: index::Names<'a>,
    rules: Search,
    case: Case,
    entries: Budget,
    rule_bytes: Budget,
    path_bytes: Budget,
    files: BTreeMap<String, u32>,
}

pub(super) fn collect(
    root: &Path,
    entries: &[index::Entry],
    ignore_case: bool,
    require_ignored_target: bool,
    rule_store: Option<&gix_odb::Handle>,
) -> io::Result<BTreeMap<String, u32>> {
    let mut selection = Selection {
        tracked: entries.iter().map(|e| (e.path.as_str(), e)).collect(),
        rule_store,
        spelling: index::Names::default(),
        rules: Search::default(),
        case: if ignore_case {
            Case::Fold
        } else {
            Case::Sensitive
        },
        entries: Budget(MAX_ENTRIES),
        rule_bytes: Budget(1 << 20),
        path_bytes: Budget(32 << 20),
        files: BTreeMap::new(),
    };
    for e in entries {
        for part in e.path.split('/') {
            crate::relative::check_long_name(part)?;
        }
        if e.path.rsplit('/').next().is_some_and(|leaf| {
            leaf.eq_ignore_ascii_case(".gitignore")
                && (e.stage != 0 || (e.skip_worktree && leaf != ".gitignore"))
        }) {
            return Err(unsupported());
        }
        selection.spelling.record(&e.path, e.stage != 0)?;
    }
    selection.add_rules(&root.join(".git/info/exclude"), None)?;
    selection.add_rules(&root.join(".gitignore"), Some(root))?;
    // Matching the contents (target/*) is insufficient. Only exclusion
    // of the directory itself prevents Git descending to find exceptions.
    if require_ignored_target && !selection.ignored("target", true) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the omitted target directory may contain visible untracked files",
        ));
    }
    selection.visit(root, root, "", false, 0)?;
    Ok(selection.files)
}

impl Selection<'_> {
    fn add_rules(&mut self, file: &Path, root: Option<&Path>) -> io::Result<()> {
        let data = if file.try_exists()? {
            read(file, 256 << 10)?
        } else if let (Some(root), Some(store)) = (root, self.rule_store) {
            // An untracked file can populate an otherwise sparse directory.
            // Only a skipped .gitignore can supply its absent rules. Apply
            // the same byte and line limits as for an on-disk rule file.
            let name = file
                .strip_prefix(root)
                .map_err(|_| unsupported())?
                .to_str()
                .ok_or_else(unsupported)?
                .replace('\\', "/");
            let Some(entry) = self.tracked.get(name.as_str()).filter(|e| e.skip_worktree) else {
                return Ok(());
            };
            let mut buf = Vec::new();
            let data = original(store, entry.id, &mut buf)?;
            if data.len() > 256 << 10 {
                return Err(unsupported());
            }
            data.to_vec()
        } else {
            return Ok(());
        };
        self.rule_bytes.consume(data.len())?;
        if data.contains(&0) || data.split(|b| *b == b'\n').any(|line| line.len() > 4096) {
            return Err(unsupported());
        }
        // Parse only the bytes already read from the immutable copy. Git
        // wildmatch classes, negation and escaped spaces differ from globs.
        self.rules
            .add_patterns_buffer(&data, file, root, Default::default())
    }

    fn ignored(&self, path: &str, directory: bool) -> bool {
        self.rules
            .pattern_matching_relative_path(path.into(), Some(directory), self.case)
            .is_some_and(|m| !m.pattern.is_negative())
    }

    fn visit(
        &mut self,
        root: &Path,
        dir: &Path,
        prefix: &str,
        excluded: bool,
        depth: usize,
    ) -> io::Result<()> {
        let parent_rules = self.rules.patterns.len();
        if depth > 0 && !excluded {
            self.add_rules(&dir.join(".gitignore"), Some(root))?;
        }
        let mut names = HashSet::new();
        for item in fs::read_dir(dir)? {
            let item = item?;
            let leaf = item.file_name().into_string().map_err(|_| unsupported())?;
            if depth == 0 && leaf == ".git" {
                continue;
            }
            self.entries.consume(1)?;
            crate::relative::check_long_name(&leaf)?;
            let path = format!("{prefix}{leaf}");
            self.path_bytes.consume(path.len())?;
            if depth >= MAX_DEPTH
                || leaf.eq_ignore_ascii_case(".git")
                || (leaf.eq_ignore_ascii_case(attributes::NAME)
                    && (leaf != attributes::NAME || !self.tracked.contains_key(path.as_str())))
                || (leaf.eq_ignore_ascii_case(".gitignore") && leaf != ".gitignore")
                || !names.insert(leaf.to_uppercase())
            {
                return Err(unsupported());
            }
            let kind = item.file_type()?;
            self.spelling.check_layout(&path, Some(kind.is_dir()))?;
            let ignored = excluded || self.ignored(&path, kind.is_dir());
            if kind.is_dir() {
                // An excluded parent can still contain tracked files.
                self.visit(root, &item.path(), &format!("{path}/"), ignored, depth + 1)?;
            } else if kind.is_file() {
                let mode = self.tracked.get(path.as_str()).map(|entry| entry.mode);
                if !ignored || mode.is_some() {
                    self.files.insert(path, mode.unwrap_or(0o100644));
                }
            } else {
                return Err(unsupported());
            }
        }
        self.rules.patterns.truncate(parent_rules);
        Ok(())
    }
}
