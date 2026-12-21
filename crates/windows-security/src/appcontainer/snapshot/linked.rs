//! Turn one explicitly authorized linked checkout into a private, ordinary
//! checkout for the read-only worker. No path from a gitfile is opened
//! before it has been reduced to components below an authorized directory.
use super::*;
use std::ffi::OsStr;

const MAX_RECORD: u64 = 4 * 1024;

/// Keep the marker, backlink, commondir and both directory chains pinned
/// through verification. None of these handles is inherited by the worker.
pub(in crate::appcontainer) struct Linked {
    pub root: PathBuf,
    pub id: Object,
    workspace_id: Object,
    pub cwd: PathBuf,
    pub remaining: Limits,
    branch_status: bool,
    pub(super) marker: File,
    common: File,
    admin: File,
    pins: Vec<File>,
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "isolated Git requires a local checkout with an authorized .git directory and matching worktree records",
    )
}

fn record(mut file: &File, remaining: &mut Limits) -> io::Result<String> {
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX_RECORD {
        return Err(unsupported());
    }
    remaining.bytes = remaining
        .bytes
        .checked_sub(meta.len())
        .ok_or_else(capacity)?;
    let mut bytes = vec![0; meta.len() as usize];
    file.read_exact(&mut bytes)?;
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    let value = String::from_utf8(bytes).map_err(|_| unsupported())?;
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(unsupported());
    }
    Ok(value)
}

// Git for Windows writes absolute drive paths using forward slashes.
// Compare exact components. A short name must never stand for a long one.
fn drive(path: &Path) -> io::Result<PathBuf> {
    crate::installation::local_name(path)?;
    let text = path.to_str().ok_or_else(unsupported)?;
    Ok(text
        .strip_prefix(r"\\?\")
        .unwrap_or(text)
        .replace('/', r"\")
        .into())
}

fn read_drive(text: &str) -> io::Result<PathBuf> {
    if text.starts_with(['/', '\\']) {
        return Err(unsupported());
    }
    drive(Path::new(text))
}

fn exact_child(
    parent: &File,
    name: &OsStr,
    limits: &mut Limits,
    check: Check<'_>,
) -> io::Result<File> {
    let path = Path::new(name);
    let listing = names(parent, limits.entries, check)?;
    limits.entries -= listing.len();
    if !scope::optional(parent, &listing, name)? {
        return Err(unsupported());
    }
    relative::open_source(parent, path)
}

fn pin_path(
    pins: &mut Vec<File>,
    from: &File,
    relative: &Path,
    limits: &mut Limits,
    check: Check<'_>,
) -> io::Result<File> {
    let mut parent = from.try_clone()?;
    for (n, part) in relative.components().enumerate() {
        let Component::Normal(name) = part else {
            return Err(unsupported());
        };
        if n >= limits.depth {
            return Err(capacity());
        }
        let child = exact_child(&parent, name, limits, check)?;
        if !child.metadata()?.is_dir() {
            return Err(unsupported());
        }
        pins.push(parent);
        parent = child;
    }
    Ok(parent)
}

/// Only a linked checkout selected as the project itself can reach this
/// path. Never canonicalize or open the candidate before authorization.
fn external_common(
    pins: &mut Vec<File>,
    path: &Path,
    remaining: &mut Limits,
    preparation: &mut (impl crate::appcontainer::Preparation + ?Sized),
) -> io::Result<File> {
    let depth = path.components().count();
    if depth > remaining.depth {
        return Err(capacity());
    }
    remaining.entries = remaining.entries.checked_sub(depth).ok_or_else(capacity)?;
    preparation.check()?;
    let expected = preparation.pin_git_common(path)?;
    preparation.check()?;
    let chain = relative::pin_directory(path)?;
    let dir = chain.last().ok_or_else(denied)?;
    if identity(dir)? != expected
        || drive(&path.canonicalize()?)? != path
        || !relative::local_ntfs(path, dir)?
    {
        return Err(denied());
    }
    let parent = chain.iter().rev().nth(1).ok_or_else(denied)?;
    let file = relative::open_source(parent, Path::new(".git"))?;
    if identity(&file)? != expected || !file.metadata()?.is_dir() {
        return Err(denied());
    }
    pins.extend(chain);
    Ok(file)
}

impl Linked {
    /// The destination may be neither an ancestor nor a descendant of
    /// either repository, even when the roots are on different drives.
    pub(super) fn exclude_stage(&self, parents: &[File], id: Object) -> io::Result<()> {
        excludes(&self.pins, id)?;
        excludes(parents, identity(&self.common)?)?;
        excludes(parents, self.workspace_id)
    }

    pub(in crate::appcontainer) fn find(
        source: &Path,
        expected: Object,
        cwd: &Path,
        branch_status: bool,
        preparation: &mut (impl crate::appcontainer::Preparation + ?Sized),
    ) -> io::Result<Option<Self>> {
        let mut remaining = Limits::default();
        if cwd.components().count() > remaining.depth {
            return Err(capacity());
        }
        let mut pins = relative::pin_directory(source)?;
        let workspace = pins.last().ok_or_else(denied)?.try_clone()?;
        if identity(&workspace)? != expected || !relative::local_ntfs(source, &workspace)? {
            return Err(denied());
        }
        // Resolve the nearest marker, never searching above the project.
        // A directory uses the existing snapshot and worker unchanged.
        let spine = relative::pin_descendants(workspace.try_clone()?, cwd)?;
        for (prefix, dir) in cwd.ancestors().zip(spine.iter().rev()) {
            preparation.check()?;
            let marker = match relative::open_source(dir, Path::new(".git")) {
                Ok(marker) if marker.metadata()?.is_dir() => return Ok(None),
                Ok(marker) => marker,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let link = record(&marker, &mut remaining)?;
            let admin_path = read_drive(link.strip_prefix("gitdir: ").ok_or_else(unsupported)?)?;
            let id_name = admin_path.file_name().ok_or_else(unsupported)?;
            let worktrees = admin_path.parent().ok_or_else(unsupported)?;
            let common_path = worktrees.parent().ok_or_else(unsupported)?;
            if worktrees.file_name() != Some(OsStr::new("worktrees"))
                || common_path.file_name() != Some(OsStr::new(".git"))
            {
                return Err(unsupported());
            }
            let canonical = drive(&source.canonicalize()?)?;
            let root = canonical.join(prefix);
            // Do not copy a primary checkout inside this secondary or stage
            // a secondary stored inside repository administration data.
            if common_path.starts_with(&root)
                || prefix.iter().any(|n| n.eq_ignore_ascii_case(".git"))
                || common_path
                    .parent()
                    .ok_or_else(unsupported)?
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(".git"))
            {
                return Err(unsupported());
            }
            let check = &mut || preparation.check();
            let target = pin_path(&mut pins, &workspace, prefix, &mut remaining, check)?;
            let id = identity(&target)?;
            if id != identity(dir)? {
                return Err(denied());
            }
            pins.push(target);
            let common = if let Ok(relative) = common_path.strip_prefix(&canonical) {
                pin_path(&mut pins, &workspace, relative, &mut remaining, check)?
            } else if prefix.as_os_str().is_empty() {
                external_common(&mut pins, common_path, &mut remaining, preparation)?
            } else {
                return Err(unsupported());
            };
            let check = &mut || preparation.check();
            let subdir = Path::new("worktrees").join(id_name);
            let admin = pin_path(&mut pins, &common, &subdir, &mut remaining, check)?;
            let gitdir = exact_child(&admin, OsStr::new("gitdir"), &mut remaining, check)?;
            let commondir = exact_child(&admin, OsStr::new("commondir"), &mut remaining, check)?;
            if read_drive(&record(&gitdir, &mut remaining)?)? != root.join(".git")
                || record(&commondir, &mut remaining)? != "../.."
            {
                return Err(unsupported());
            }
            pins.extend([gitdir, commondir]);
            pins.extend(spine);
            return Ok(Some(Self {
                root,
                id,
                workspace_id: expected,
                cwd: cwd.strip_prefix(prefix).map_err(|_| denied())?.to_owned(),
                remaining,
                branch_status,
                marker,
                common,
                admin,
                pins,
            }));
        }
        Ok(None)
    }

    /// Preserve common objects and refs, but never copy the primary's
    /// index, HEAD, other worktrees, hooks, or host path records.
    pub(super) fn project(
        &self,
        import: &mut Import<'_>,
        destination: &File,
        depth: usize,
        check: Check<'_>,
    ) -> io::Result<Metadata> {
        let git = import
            .objects
            .create(destination, Path::new(".git"), true)?;
        let mut copy = |from, scope| import.copy_dir(from, &git, depth + 1, None, &scope, check);
        Ok(Metadata {
            common: copy(
                &self.common,
                Scope::CommonGit {
                    branch_status: self.branch_status,
                },
            )?,
            own: copy(&self.admin, Scope::WorktreeGit)?,
        })
    }

    pub(super) fn verify(
        &self,
        copied: &Metadata,
        remaining: &mut usize,
        check: Check<'_>,
    ) -> io::Result<()> {
        verify(
            &self.common,
            &copied.common,
            &Scope::CommonGit {
                branch_status: self.branch_status,
            },
            remaining,
            check,
        )?;
        verify(
            &self.admin,
            &copied.own,
            &Scope::WorktreeGit,
            remaining,
            check,
        )
    }
}

pub(super) struct Metadata {
    common: Vec<Item>,
    own: Vec<Item>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn git_records_accept_only_single_local_drive_paths() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("pointer");
        for ending in ["", "\n", "\r\n"] {
            fs::write(&path, format!("C:/main 追加/.git/worktrees/a{ending}")).unwrap();
            let raw = record(&File::open(&path).unwrap(), &mut Limits::default()).unwrap();
            assert_eq!(
                read_drive(&raw).unwrap(),
                Path::new(r"C:\main 追加\.git\worktrees\a")
            );
        }
        for bad in [
            "gitdir: detached",
            r"C:\work\..\main",
            r"C:work",
            r"\\server\share\repo",
            r"\\?\C:\main",
            "C:/repo:stream",
            "C:/work./file",
            "C:/main\nC:/other",
            "C:/main\n\n",
            "C:/main\0",
        ] {
            fs::write(&path, bad).unwrap();
            assert!(
                record(&File::open(&path).unwrap(), &mut Limits::default())
                    .and_then(|r| read_drive(&r))
                    .is_err(),
                "{bad:?}"
            );
        }
        fs::write(&path, vec![b'x'; MAX_RECORD as usize + 1]).unwrap();
        assert!(record(&File::open(path).unwrap(), &mut Limits::default()).is_err());
    }

    #[test]
    fn a_linked_checkout_requires_both_records_under_the_authorized_root() {
        let temp = tempfile::tempdir().unwrap();
        let base = drive(&temp.path().canonicalize().unwrap()).unwrap();
        let root = base.join("work");
        let admin = base.join("primary/.git/worktrees/test");
        fs::create_dir_all(&admin).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        let pointer = root.join(".git");
        let backlink = admin.join("gitdir");
        let common = admin.join("commondir");
        let link = format!("gitdir: {}\n", admin.display());
        let back = format!("{}\n", pointer.display());
        fs::write(&pointer, &link).unwrap();
        fs::write(&backlink, &back).unwrap();
        fs::write(&common, "../..\n").unwrap();
        let id = |p: &Path| identity(&relative::open_root(p).unwrap()).unwrap();
        let find = || {
            Linked::find(&base, id(&base), Path::new("work/src"), false, &mut || {
                Ok(())
            })
        };
        let selected = find().unwrap().unwrap();
        assert_eq!(selected.root, root);
        assert_eq!(selected.cwd, Path::new("src"));
        assert_eq!(selected.id, id(&root));
        assert_eq!(identity(&selected.admin).unwrap(), id(&admin));
        for path in [&pointer, &backlink, &common] {
            assert!(fs::write(path, "replaced").is_err());
        }
        drop(selected);
        assert!(Linked::find(&root, id(&root), Path::new("src"), false, &mut || Ok(())).is_err());
        assert!(Linked::find(&base, id(&root), Path::new("work"), false, &mut || Ok(())).is_err());
        assert!(
            Linked::find(&base, id(&base), Path::new("work"), false, &mut || Err(
                io::ErrorKind::Interrupted.into()
            ))
            .is_err()
        );
        for (path, bad, good) in [
            (&pointer, "gitdir: detached\n", link.as_str()),
            (
                &pointer,
                "gitdir: C:/outside/.git/worktrees/test\n",
                link.as_str(),
            ),
            (&backlink, "C:/other/.git\n", back.as_str()),
            (&common, "../else\n", "../..\n"),
        ] {
            fs::write(path, bad).unwrap();
            assert!(find().is_err(), "{bad:?}");
            fs::write(path, good).unwrap();
        }
        fs::create_dir(root.join("src/.git")).unwrap();
        assert!(find().unwrap().is_none());
    }

    #[test]
    fn the_projection_checks_negative_membership_on_verification() {
        let temp = tempfile::tempdir().unwrap();
        let dir = relative::open_root(temp.path()).unwrap();
        for file in ["HEAD", "index", "commondir", "gitdir"] {
            fs::write(temp.path().join(file), "record").unwrap();
        }
        let select = || Scope::WorktreeGit.select(&dir, &mut 30, &mut || Ok(()));
        assert_eq!(select().unwrap(), ["HEAD", "index"]);
        for bad in [
            "index.lock",
            "config.worktree",
            "config",
            "HEAD.lock",
            "info",
            "objects",
            "packed-refs",
        ] {
            let name = temp.path().join(bad);
            fs::write(&name, "").unwrap();
            assert!(select().is_err(), "{bad}");
            fs::remove_file(name).unwrap();
        }
        fs::remove_file(temp.path().join("gitdir")).unwrap();
        assert!(select().is_err());
    }
}
