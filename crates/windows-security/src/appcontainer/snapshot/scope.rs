//! Import and verify only what the selected command can read. The lists
//! come from handles under the original authorized project root.
use super::*;
use std::ffi::OsStr;

mod search;
pub(in crate::appcontainer) use search::SearchRoots;

pub(in crate::appcontainer) enum Scope<'a> {
    Full,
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
    /// Project-relative paths to the working directory and the filter.
    /// The nearest repository is resolved again inside the staged tree.
    Git {
        cwd: &'a Path,
        target: PathBuf,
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
fn optional(dir: &File, names: &[OsString], name: &OsStr) -> io::Result<bool> {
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
        let mut listing = names(dir, *remaining, check)?;
        *remaining -= listing.len();
        let (cwd, attributes, target) = match self {
            Self::Full => return Ok(listing),
            Self::EmptyTarget => unreachable!(),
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
            Self::Git { cwd, target } => (*cwd, Some(OsStr::new(".gitattributes")), first(target)?),
            Self::GitMetadata(cwd) => (*cwd, None, None),
        };
        let mut selected = Vec::new();
        if let Some(name) = first(cwd)? {
            if !exact(&listing, name) || name.eq_ignore_ascii_case(".git") {
                return Err(denied());
            }
            selected.push(name.to_owned());
        }
        // Keep all repository markers for nearest-ancestor discovery.
        // A filtered diff also needs the worktree's attribute rules.
        for name in [Some(OsStr::new(".git")), attributes, target]
            .into_iter()
            .flatten()
        {
            check()?;
            if optional(dir, &listing, name)? {
                selected.push(name.to_owned());
            }
        }
        selected.sort_unstable();
        selected.dedup();
        Ok(selected)
    }

    pub(super) fn child(&self, name: &OsStr) -> io::Result<Scope<'_>> {
        let part = Path::new(name);
        match self {
            Self::Worktree(Some(_)) if name == "target" => Ok(Scope::EmptyTarget),
            Self::Full | Self::Worktree(_) => Ok(Scope::Full),
            Self::EmptyTarget => Err(denied()),
            Self::Search { cwd, roots, whole } => search::child(cwd, roots, *whole, name),
            Self::GitMetadata(cwd) => {
                if name == ".git" {
                    return Ok(Scope::Full);
                }
                // At the cwd still check for a nested repository marker.
                Ok(Scope::GitMetadata(
                    cwd.strip_prefix(part).map_err(|_| denied())?,
                ))
            }
            Self::Git { cwd, target } => {
                if name == ".git" || name == ".gitattributes" || part == target {
                    return Ok(Scope::Full);
                }
                let cwd = cwd.strip_prefix(part).unwrap_or(Path::new(""));
                let target = target
                    .strip_prefix(part)
                    .unwrap_or(Path::new(""))
                    .to_owned();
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
            Scope::Full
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
