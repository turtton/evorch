//! A literal search operand selects either one file or a whole directory.
//! Keep the caller's argv separate: deduplication is for copying only.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub(in crate::appcontainer) struct SearchRoots {
    whole: bool,
    children: BTreeMap<OsString, Self>,
}

impl SearchRoots {
    pub(in crate::appcontainer) fn parse(paths: &[&str]) -> io::Result<Self> {
        let mut roots = Self::default();
        for &path in paths {
            if path == "." {
                roots.whole = true;
                continue;
            }
            if path == "-" {
                return Err(denied());
            }
            let path = path
                .strip_prefix("./")
                .or_else(|| path.strip_prefix(r".\"))
                .unwrap_or(path);
            let mut node = &mut roots;
            for (depth, part) in path.split(['/', '\\']).enumerate() {
                if depth >= Limits::default().depth {
                    return Err(denied());
                }
                relative::check_long_name(part)?;
                node = node.children.entry(part.into()).or_default();
            }
            node.whole = true;
        }
        Ok(roots)
    }
}

// Exact names only. Check ambiguous spellings in a single pass even when
// the command requests many files from one large directory.
fn select(
    listing: Vec<OsString>,
    required: Vec<OsString>,
    whole: bool,
    check: Check<'_>,
) -> io::Result<Vec<OsString>> {
    let mut folded = BTreeSet::new();
    for name in &required {
        check()?;
        if !exact(&listing, name) || !folded.insert(name.to_string_lossy().to_uppercase()) {
            return Err(denied());
        }
    }
    for name in &listing {
        check()?;
        if folded.contains(&name.to_string_lossy().to_uppercase()) && !exact(&required, name) {
            return Err(denied());
        }
    }
    Ok(if whole { listing } else { required })
}

impl<'a> Scope<'a> {
    pub(in crate::appcontainer) fn search(cwd: &'a Path, roots: &'a SearchRoots) -> Self {
        if cwd.as_os_str().is_empty() && roots.children.is_empty() {
            Self::Full
        } else {
            Self::Search {
                cwd,
                roots,
                whole: false,
            }
        }
    }

    pub(in crate::appcontainer::snapshot) fn requires_directory(&self, name: &OsStr) -> bool {
        match self {
            Self::Linked { inner, .. } => inner.requires_directory(name),
            Self::CommonGit { .. } => name == "objects" || name == "refs" || name == "info",
            Self::GitMetadata(_) => true,
            Self::Search { cwd, roots, .. } => {
                !cwd.as_os_str().is_empty()
                    || roots
                        .children
                        .get(name)
                        .is_some_and(|node| !node.children.is_empty())
            }
            _ => false,
        }
    }

    pub(super) fn select_operands(
        listing: Vec<OsString>,
        cwd: &Path,
        roots: &SearchRoots,
        whole: bool,
        check: Check<'_>,
    ) -> io::Result<Vec<OsString>> {
        if let Some(name) = first(cwd)? {
            return select(listing, vec![name.to_owned()], false, check);
        }
        let required = roots.children.keys().cloned().collect();
        select(listing, required, whole || roots.whole, check)
    }
}

pub(super) fn child<'a>(
    cwd: &'a Path,
    roots: &'a SearchRoots,
    whole: bool,
    name: &OsStr,
) -> io::Result<Scope<'a>> {
    if !cwd.as_os_str().is_empty() {
        let cwd = cwd.strip_prefix(name).map_err(|_| denied())?;
        return Ok(Scope::search(cwd, roots));
    }
    // A selected ancestor contributes the full directory, but an explicitly
    // named descendant must still exist with its exact spelling.
    let whole = whole || roots.whole;
    match roots.children.get(name) {
        Some(node) if !node.children.is_empty() => Ok(Scope::Search {
            cwd,
            roots: node,
            whole,
        }),
        Some(_) => Ok(Scope::Full),
        None if whole => Ok(Scope::Full),
        None => Err(denied()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_literal_search_rejects_wrong_or_ambiguous_spellings_and_deep_paths() {
        for names in [vec!["Data"], vec!["DATA", "data"], vec!["dAtA", "data"]] {
            let mut listing: Vec<_> = names.into_iter().map(OsString::from).collect();
            listing.sort();
            assert!(select(listing, vec!["data".into()], false, &mut || Ok(())).is_err());
        }
        let deep = format!("{}file", "a/".repeat(64));
        assert!(SearchRoots::parse(&[&deep]).is_err());
        for name in [r"foo\LONGPA~1", r"dir\..\other", "src//lib", "NUL", "-"] {
            assert!(SearchRoots::parse(&[name]).is_err(), "{name}");
        }
    }
}
