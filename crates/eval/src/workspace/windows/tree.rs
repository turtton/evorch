//! Verify tree shape and size before writing any tracked path. Apply a
//! recorded patch to a disposable index first, never directly to disk.
use super::*;
use std::collections::BTreeMap;
use storage::thread_start::MAX_THREAD_START_BYTES;

fn validate_path(name: &str) -> io::Result<()> {
    let mut depth = 0;
    for part in name.split('/') {
        relative::check_long_name(part)?;
        depth += 1;
        if part.contains('\\')
            || part.eq_ignore_ascii_case(".git")
            || depth > SnapshotLimits::default().depth
        {
            return Err(invalid("unsupported Git path in the recorded start"));
        }
    }
    Ok(())
}

pub(super) fn validate_snapshot(snapshot: &ThreadStartSnapshot) -> io::Result<()> {
    if snapshot.content_bytes() > MAX_THREAD_START_BYTES
        || snapshot.untracked.len() > SnapshotLimits::default().entries
    {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    if let Some(name) = snapshot.head_ref.as_deref() {
        let branch = name
            .strip_prefix("refs/heads/")
            .filter(|s| !s.starts_with('-'))
            .ok_or_else(|| invalid("invalid recorded branch"))?;
        validate_path(branch)?;
    }
    if !snapshot.repo_prefix.is_empty() {
        validate_path(
            snapshot
                .repo_prefix
                .strip_suffix('/')
                .ok_or_else(|| invalid("invalid recorded prefix"))?,
        )?;
    }
    for entry in &snapshot.untracked {
        validate_path(&entry.path)?;
    }
    Ok(())
}

// Count reachable objects rather than trusting compressed file sizes. Never
// follow annotated tags or replacement refs supplied by a source checkout.
pub(super) fn bound_history(git: &Git, path: &Path, head: &str) -> Result<(), PrepareError> {
    let ids = git.run(
        path,
        &["rev-list", "--objects", "--no-object-names", head, "--"],
    )?;
    let ids_text = std::str::from_utf8(&ids).map_err(|_| invalid("invalid Git object IDs"))?;
    if !ids_text.lines().all(|id| oid(id, head.len())) || ids_text.lines().next() != Some(head) {
        return Err(invalid("the recorded commit was not the history root").into());
    }
    let sizes = git.input(path, &["cat-file", "--batch-check"], &ids, None)?;
    let mut remaining = SnapshotLimits::default().bytes;
    let mut expected = ids_text.lines();
    for record in std::str::from_utf8(&sizes)
        .map_err(|_| invalid("invalid object information"))?
        .lines()
    {
        let mut fields = record.split(' ');
        if fields.next() != expected.next()
            || !matches!(fields.next(), Some("commit" | "tree" | "blob"))
        {
            return Err(invalid("incomplete or unsupported Git history").into());
        }
        let size = fields
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|s| *s <= 64 << 20)
            .ok_or_else(|| io::Error::from(io::ErrorKind::FileTooLarge))?;
        remaining = remaining
            .checked_sub(size)
            .ok_or_else(|| io::Error::from(io::ErrorKind::FileTooLarge))?;
        if fields.next().is_some() {
            return Err(invalid("unexpected object fields").into());
        }
    }
    if expected.next().is_some() {
        return Err(invalid("incomplete Git object information").into());
    }
    Ok(())
}

// ls-tree -t supplies explicit tracked directories. Untracked files
// can add implicit ones. A shared directory must use the exact spelling
// already admitted, and no file can ever be a directory or another leaf.
#[derive(Default)]
struct Layout<'a> {
    names: BTreeMap<String, (&'a str, bool)>,
    remaining: SnapshotLimits,
}

impl<'a> Layout<'a> {
    fn add(&mut self, name: &'a str, directory: bool, bytes: u64) -> io::Result<()> {
        use std::collections::btree_map::Entry;
        match self.names.entry(name.to_uppercase()) {
            Entry::Occupied(previous) if directory && previous.get() == &(name, true) => {
                return Ok(());
            }
            Entry::Occupied(_) => return Err(invalid("Windows Git tree paths alias each other")),
            Entry::Vacant(slot) => {
                slot.insert((name, directory));
            }
        }
        self.remaining.entries = self
            .remaining
            .entries
            .checked_sub(1)
            .ok_or(io::ErrorKind::FileTooLarge)?;
        self.remaining.bytes = self
            .remaining
            .bytes
            .checked_sub(bytes)
            .ok_or(io::ErrorKind::FileTooLarge)?;
        Ok(())
    }
}

pub(super) fn prepare_checkout(
    git: &Git,
    dir: &Path,
    tree: &str,
    untracked: &[UntrackedEntry],
    project: &str,
) -> Result<(), PrepareError> {
    let list = git.run(dir, &["ls-tree", "-rztl", tree, "--"])?;
    let mut layout = Layout::default();
    for row in list.split(|c| *c == 0).filter(|r| !r.is_empty()) {
        let (info, name) = std::str::from_utf8(row)
            .ok()
            .and_then(|s| s.split_once('\t'))
            .ok_or_else(|| invalid("unsupported Git tree entry"))?;
        git.check()?;
        validate_path(name)?;
        let mut fields = info.split_ascii_whitespace();
        let mode = fields.next();
        let kind = fields.next();
        if !fields.next().is_some_and(|id| oid(id, tree.len())) {
            return Err(invalid("invalid tree object ID").into());
        }
        match (mode, kind, fields.next()) {
            (Some("040000"), Some("tree"), Some("-")) => layout.add(name, true, 0)?,
            (Some("100644" | "100755"), Some("blob"), Some(bytes)) => {
                let size = bytes
                    .parse::<u64>()
                    .map_err(|_| invalid("invalid tree file length"))?;
                layout.add(name, false, size)?;
            }
            _ => {
                return Err(
                    invalid("tracked links and submodules cannot be checked out safely").into(),
                );
            }
        }
        if fields.next().is_some() {
            return Err(invalid("invalid tree entry fields").into());
        }
    }
    for item in untracked {
        git.check()?;
        for (end, _) in item.path.match_indices('/') {
            layout.add(&item.path[..end], true, 0)?;
        }
        layout.add(&item.path, false, item.content.len() as u64)?;
    }
    // An elevated Git process can create Administrators-owned directories.
    // Reserve the recorded project path with the user's private descriptor
    // before checkout. A patch can introduce the project, so do this again
    // for the checked replacement tree. Never invent a missing directory.
    let mut path = dir.to_owned();
    let mut parents = Vec::new();
    for (end, _) in project.match_indices('/') {
        let prefix = &project[..end];
        if layout.names.get(&prefix.to_uppercase()) != Some(&(prefix, true)) {
            break;
        }
        git.check()?;
        path.push(prefix.rsplit('/').next().unwrap());
        windows_security::ensure_private(&path)?;
        parents.push(windows_security::open_private(&path)?);
    }
    Ok(())
}

impl Preparation<'_> {
    fn index(&self, name: &str) -> io::Result<PathBuf> {
        let git = Directory::pin(&self.toplevel.join(".git"))?;
        let mut source = relative::open_source(git.handle(), Path::new("index"))?;
        let path = self.scratch.dir.dos_path()?.join(name);
        let mut copy = File::create_new(&path)?;
        if source.metadata()?.len() > 64 << 20 {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        io::copy(&mut source, &mut copy)?;
        Ok(path)
    }

    fn write_tree(&self, index: &Path) -> Result<String, PrepareError> {
        let value = self
            .git
            .input(&self.toplevel, &["write-tree"], &[], Some(index))?;
        let tree = std::str::from_utf8(&value)
            .ok()
            .map(str::trim_end)
            .filter(|s| oid(s, if self.object_format == "sha1" { 40 } else { 64 }))
            .ok_or_else(|| invalid("invalid scratch Git tree"))?;
        Ok(tree.to_owned())
    }

    pub(in crate::workspace) fn apply(&self, input: &[u8]) -> Result<(), PrepareError> {
        let patch = self.index("patch.index")?;
        self.git
            .input(
                &self.toplevel,
                &["apply", "--cached", "--binary", "--whitespace=nowarn", "-"],
                input,
                Some(&patch),
            )
            .map_err(PrepareError::Apply)?;
        let tree = self.write_tree(&patch)?;
        prepare_checkout(
            &self.git,
            &self.toplevel,
            &tree,
            &self.snapshot.untracked,
            &self.snapshot.repo_prefix,
        )?;
        // Materialize only the checked tree. The primary index stays at HEAD.
        let checkout = self.index("restore.index")?;
        self.git.input(
            &self.toplevel,
            &["read-tree", "--reset", "-u", &tree],
            &[],
            Some(&checkout),
        )?;
        Ok(())
    }

    pub(in crate::workspace) fn start_tree(&self) -> Result<String, PrepareError> {
        let index = self.index("start.index")?;
        self.git.input(
            &self.toplevel,
            &["add", "--all", "--", ":/"],
            &[],
            Some(&index),
        )?;
        self.write_tree(&index)
    }
}
