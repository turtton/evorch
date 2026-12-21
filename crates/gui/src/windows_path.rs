//! Native path syntax accepted by the desktop's local preview. This is
//! a lexical check, independent of the machine's mounted drives.
use std::path::{Component, Path, Prefix};

/// Compare ordinary and verbatim drive paths without changing the roots
/// supplied by Core for indexing, stale-result checks and revocation.
pub(crate) fn comparable(path: &Path) -> &Path {
    if matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::VerbatimDisk(_)))
        && let Some(drive) = path.to_str().and_then(|p| p.strip_prefix(r"\\?\"))
        && Path::new(drive).is_absolute()
    {
        return Path::new(drive);
    }
    path
}

pub(crate) fn local_path(path: &Path) -> bool {
    let mut components = path.components().peekable();
    let mut verbatim = false;
    if let Some(Component::Prefix(prefix)) = components.peek().copied() {
        match prefix.kind() {
            Prefix::Disk(_) => {}
            Prefix::VerbatimDisk(_) => verbatim = true,
            _ => return false,
        }
        components.next();
        if components.next() != Some(Component::RootDir) {
            return false;
        }
    }
    components.all(|component| match component {
        Component::Normal(name) => name.to_str().is_some_and(ordinary_name),
        Component::CurDir | Component::ParentDir => !verbatim,
        _ => false,
    })
}

pub(crate) fn ordinary_name(name: &str) -> bool {
    if name.ends_with([' ', '.'])
        || name
            .chars()
            .any(|c| c.is_control() || "/\\:<>\"|?*".contains(c))
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let number = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    !matches!(
        stem.as_str(),
        "CON" | "AUX" | "PRN" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !number.is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n))
}
