//! Import and verify only what the selected command can read. The lists
//! come from handles under the original authorized project root.
use super::*;
use std::ffi::OsStr;

mod search;
pub(in crate::appcontainer) use search::SearchRoots;

pub(in crate::appcontainer) enum Scope<'a> {
    Full,
    /// Reuse the ordinary worktree selection, substituting a projected
    /// directory for the original .git record only at this checkout root.
    Linked {
        marker: &'a File,
        inner: &'a Scope<'a>,
    },
    CommonGit {
        branch_status: bool,
    },
    WorktreeGit,
    /// The root of an unfiltered diff or status query. Only its second, prelaunch
    /// attempt can have a pin. Its children are normally full snapshots.
    Worktree(Option<&'a File>),
    EmptyTarget,
    Search {
        cwd: &'a Path,
        roots: &'a SearchRoots,
        whole: bool,
    },
    /// Queries that need the repository and cwd but no worktree contents.
    GitMetadata(&'a Path),
    /// Metadata and filtered queries never import repositories in .git/modules.
    GitDirectory,
    /// Project-relative paths to the working directory and the filter.
    /// The nearest repository is resolved again inside the staged tree.
    Git {
        /// None off the path to cwd. Only its ancestors and cwd itself
        /// participate in nearest-repository discovery.
        cwd: Option<&'a Path>,
        /// None once the whole selected directory is in scope. An empty
        /// path means that only the path to cwd remains to be copied.
        target: Option<PathBuf>,
    },
}

fn first(path: &Path) -> io::Result<Option<&OsStr>> {
    match path.components().next() {
        Some(Component::Normal(name)) => Ok(Some(name)),
        None => Ok(None),
        _ => Err(denied()),
    }
}

fn exact(names: &[OsString], name: &OsStr) -> bool {
    names.binary_search_by(|s| s.as_os_str().cmp(name)).is_ok()
}

/// An absent tracked file can be a deletion. A different spelling that
/// opens, including an NTFS short name, must never be reported as deleted.
pub(super) fn optional(dir: &File, names: &[OsString], name: &OsStr) -> io::Result<bool> {
    if names
        .iter()
        .any(|part| part != name && part.eq_ignore_ascii_case(name))
    {
        return Err(denied());
    }
    if exact(names, name) {
        return Ok(true);
    }
    match relative::open_source(dir, Path::new(name)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
        Ok(_) => Err(denied()),
    }
}

impl Scope<'_> {
    /// Charge every enumerated name against the same cumulative budget
    /// even if the command only needs one entry in a large directory.
    pub(super) fn select(
        &self,
        dir: &File,
        remaining: &mut usize,
        check: Check<'_>,
    ) -> io::Result<Vec<OsString>> {
        if matches!(self, Self::EmptyTarget) {
            check()?;
            return Ok(Vec::new());
        }
        if let Self::Linked { marker, inner } = self {
            let mut listing = inner.select(dir, remaining, check)?;
            let index = listing
                .iter()
                .position(|name| name == ".git")
                .ok_or_else(denied)?;
            listing.remove(index);
            if listing.iter().any(|name| name.eq_ignore_ascii_case(".git"))
                || identity(&relative::open_source(dir, Path::new(".git"))?)? != identity(marker)?
            {
                return Err(denied());
            }
            return Ok(listing);
        }
        let mut listing = names(dir, *remaining, check)?;
        *remaining -= listing.len();
        let (cwd, attributes, target) = match self {
            Self::Full => return Ok(listing),
            Self::GitDirectory => {
                if optional(dir, &listing, OsStr::new("shallow.lock"))? {
                    return Err(denied());
                }
                if optional(dir, &listing, OsStr::new("modules"))? {
                    check()?;
                    let modules = relative::open_source(dir, Path::new("modules"))?;
                    if !modules.metadata()?.is_dir() {
                        return Err(denied());
                    }
                    listing.retain(|name| name != "modules");
                }
                return Ok(listing);
            }
            Self::CommonGit { .. } | Self::WorktreeGit => {
                return self.metadata(dir, &listing, check);
            }
            Self::EmptyTarget | Self::Linked { .. } => unreachable!(),
            Self::Worktree(pin) => {
                // Finish every other entry first, including the entire
                // repository. Copy and verification use identical ordering.
                if let Ok(index) =
                    listing.binary_search_by(|n| n.as_os_str().cmp(OsStr::new("target")))
                {
                    if let Some(pin) = pin {
                        let target = relative::open_source(dir, Path::new("target"))?;
                        if identity(&target)? != identity(pin)?
                            || !target.metadata()?.is_dir()
                            || !optional(dir, &listing, OsStr::new("target"))?
                        {
                            return Err(denied());
                        }
                    }
                    let last = listing.len() - 1;
                    listing[index..=last].rotate_left(1);
                } else if pin.is_some() {
                    return Err(denied());
                }
                return Ok(listing);
            }
            Self::Search { cwd, roots, whole } => {
                return Self::select_operands(listing, cwd, roots, *whole, check);
            }
            Self::Git { cwd, target } => {
                // Never import a nested checkout on the way to the operand
                // or anywhere within it. Verification repeats this check.
                if cwd.is_none() && optional(dir, &listing, OsStr::new(".git"))? {
                    return Err(denied());
                }
                let Some(target) = target else {
                    return Ok(listing);
                };
                (
                    cwd.unwrap_or(Path::new("")),
                    Some(OsStr::new(".gitattributes")),
                    first(target)?,
                )
            }
            Self::GitMetadata(cwd) => (*cwd, None, None),
        };
        let mut selected = Vec::new();
        if let Some(name) = first(cwd)? {
            if !exact(&listing, name) || name.eq_ignore_ascii_case(".git") {
                return Err(denied());
            }
            selected.push(name.to_owned());
        }
        // Only cwd and its ancestors need repository discovery. A
        // filtered diff also needs each directory's attribute rules.
        let marker = (!matches!(self, Self::Git { cwd: None, .. })).then_some(OsStr::new(".git"));
        for name in [marker, attributes, target].into_iter().flatten() {
            check()?;
            if optional(dir, &listing, name)? {
                selected.push(name.to_owned());
            }
        }
        selected.sort_unstable();
        selected.dedup();
        Ok(selected)
    }

    /// Select both halves on copy and again on verification. Refuse
    /// layouts that would change the meaning of the projection. The
    /// worker also examines info, objects, config and all of the refs.
    fn metadata(
        &self,
        dir: &File,
        listing: &[OsString],
        check: Check<'_>,
    ) -> io::Result<Vec<OsString>> {
        let mut has = |name: &str| {
            check()?;
            optional(dir, listing, OsStr::new(name))
        };
        for name in [
            "index.lock",
            "HEAD.lock",
            "config.worktree",
            "config.lock",
            "packed-refs.lock",
            "shallow.lock",
        ] {
            if has(name)? {
                return Err(denied());
            }
        }
        // An extra loose origin/name in the common directory can make
        // Git print remotes/origin/name. It would be invisible in this
        // projection. Verify absence on copy and on the second pass.
        if matches!(
            self,
            Self::CommonGit {
                branch_status: true
            }
        ) && has("origin")?
        {
            return Err(denied());
        }
        let (required, extra): (&[&str], &[&str]) = if matches!(self, Self::CommonGit { .. }) {
            if has("commondir")? || has("gitdir")? || !has("worktrees")? {
                return Err(denied());
            }
            (
                &["objects", "refs"],
                &["config", "info", "packed-refs", "shallow"],
            )
        } else {
            if !has("commondir")? || !has("gitdir")? {
                return Err(denied());
            }
            for name in ["config", "info", "objects", "packed-refs", "shallow"] {
                if has(name)? {
                    return Err(denied());
                }
            }
            (&["HEAD", "index"], &[])
        };
        let mut selected = Vec::new();
        for name in required {
            if !has(name)? {
                return Err(denied());
            }
            selected.push(OsString::from(name));
        }
        for name in extra {
            if has(name)? {
                selected.push(OsString::from(name));
            }
        }
        Ok(selected)
    }

    pub(super) fn can_retry_target(&self) -> bool {
        match self {
            Self::Worktree(None) => true,
            Self::Linked { inner, .. } => inner.can_retry_target(),
            _ => false,
        }
    }

    pub(super) fn child(&self, name: &OsStr) -> io::Result<Scope<'_>> {
        let part = Path::new(name);
        match self {
            Self::Worktree(Some(_)) if name == "target" => Ok(Scope::EmptyTarget),
            Self::Full | Self::Worktree(_) | Self::GitDirectory => Ok(Scope::Full),
            Self::CommonGit { .. } if self.requires_directory(name) => Ok(Scope::Full),
            Self::CommonGit { .. } | Self::WorktreeGit => Err(denied()),
            Self::Linked { inner, .. } => inner.child(name),
            Self::EmptyTarget => Err(denied()),
            Self::Search { cwd, roots, whole } => search::child(cwd, roots, *whole, name),
            Self::GitMetadata(cwd) => {
                if name == ".git" {
                    return Ok(Scope::GitDirectory);
                }
                // At the cwd still check for a nested repository marker.
                Ok(Scope::GitMetadata(
                    cwd.strip_prefix(part).map_err(|_| denied())?,
                ))
            }
            Self::Git { cwd, target } => {
                if name == ".git" {
                    return if cwd.is_some() {
                        Ok(Scope::GitDirectory)
                    } else {
                        Err(denied())
                    };
                }
                if name == ".gitattributes" {
                    return Err(denied());
                }
                let cwd = cwd.and_then(|path| path.strip_prefix(part).ok());
                let target = target
                    .as_ref()
                    .filter(|path| part != path.as_path())
                    .map(|path| path.strip_prefix(part).unwrap_or(Path::new("")).to_owned());
                Ok(Scope::Git { cwd, target })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appcontainer::Invocation;
    use std::fs;

    #[test]
    fn metadata_excludes_only_the_exact_modules_directory() {
        let root = tempfile::tempdir().unwrap();
        let dir = relative::open_root(root.path()).unwrap();
        let select = || Scope::GitDirectory.select(&dir, &mut 12, &mut || Ok(()));
        for name in ["objects", "index.lock", "other"] {
            fs::write(root.path().join(name), b"x").unwrap();
        }
        let modules = root.path().join("modules");
        fs::create_dir(&modules).unwrap();
        assert_eq!(
            select().unwrap(),
            ["index.lock", "objects", "other"].map(OsString::from)
        );
        fs::remove_dir(&modules).unwrap();
        fs::write(&modules, b"file").unwrap();
        assert!(select().is_err());
        fs::remove_file(&modules).unwrap();
        fs::create_dir(root.path().join("Modules")).unwrap();
        assert!(select().is_err());
    }

    #[test]
    fn filtered_git_never_descends_into_a_nested_repository_off_the_cwd_path() {
        let project = tempfile::tempdir().unwrap();
        let dir = project.path().join("src");
        fs::create_dir_all(dir.join("nested")).unwrap();
        let root = relative::open_root(project.path()).unwrap();
        let src = relative::open_directory(&root, Path::new("src")).unwrap();
        let nested = relative::open_directory(&src, Path::new("nested")).unwrap();
        let marker = dir.join("nested/.git");
        let select = |cwd: &str, target: &str| {
            let plan = Invocation::git_diff(Some(target.into()));
            let scope = plan.layout(Path::new(cwd)).unwrap().unwrap().scope;
            let first = scope.child(OsStr::new("src")).unwrap();
            let child = first.child(OsStr::new("nested")).unwrap();
            child.select(&nested, &mut 12, &mut || Ok(()))
        };
        // From a directory to an individual file, the rule applies on
        // the path to the target and inside a fully selected subtree.
        for target in ["src", "src/nested", "src/nested/file"] {
            assert!(select("", target).unwrap().is_empty());
        }
        fs::write(&marker, b"gitdir: other").unwrap();
        for target in ["src", "src/nested", "src/nested/file"] {
            assert!(select("", target).is_err());
        }
        assert_eq!(
            select("src/nested", "file").unwrap(),
            [OsString::from(".git")]
        );
        fs::remove_file(&marker).unwrap();
        fs::create_dir(&marker).unwrap();
        assert!(select("", "src").is_err());
        assert_eq!(
            select("src/nested", "..").unwrap(),
            [OsString::from(".git")]
        );
    }

    #[test]
    fn filtered_selection_checks_the_cwd_and_filter_independently() {
        let project = tempfile::tempdir().unwrap();
        for p in [".git", "work", "src", "target"] {
            fs::create_dir(project.path().join(p)).unwrap();
        }
        fs::write(project.path().join(".gitattributes"), "").unwrap();
        fs::write(project.path().join("src/data"), "file").unwrap();
        fs::write(project.path().join("src/ignored"), "sibling").unwrap();
        let root = relative::open_root(project.path()).unwrap();
        let plan = Invocation::git_diff(Some("../src/data".into()));
        let selection = plan.layout(Path::new("work")).unwrap().unwrap().scope;
        let mut left = 12;
        let names = selection.select(&root, &mut left, &mut || Ok(())).unwrap();
        assert_eq!(
            names,
            [".git", ".gitattributes", "src", "work"].map(OsString::from)
        );
        assert_eq!(left, 7);
        assert!(matches!(
            selection.child(OsStr::new(".git")).unwrap(),
            Scope::GitDirectory
        ));
        let src = relative::open_directory(&root, Path::new("src")).unwrap();
        let subset = selection.child(OsStr::new("src")).unwrap();
        assert_eq!(
            subset.select(&src, &mut left, &mut || Ok(())).unwrap(),
            [OsString::from("data")]
        );
        assert_eq!(left, 5);
        fs::remove_file(project.path().join("src/data")).unwrap();
        assert!(
            subset
                .select(&src, &mut left, &mut || Ok(()))
                .unwrap()
                .is_empty()
        );
        fs::write(project.path().join("src/DATA"), "other").unwrap();
        assert!(subset.select(&src, &mut left, &mut || Ok(())).is_err());
        assert!(matches!(
            Invocation::git_diff(Some("..".into()))
                .layout(Path::new("work"))
                .unwrap()
                .unwrap()
                .scope,
            Scope::Full
        ));
        assert!(
            Invocation::git_diff(Some("../../other".into()))
                .layout(Path::new("work"))
                .is_err()
        );
    }
}
