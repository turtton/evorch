//! HOME mirrors and cache aliases as links under the private HOME (ADR 0052, step 7).
//!
//! Seatbelt cannot remap a path, so where bubblewrap binds an allowed directory or
//! a tool cache at a path below its `/tmp/home`, the Seatbelt sandbox puts a
//! symbolic link at the same place below `<scratch>/home` that points at the host
//! path. A link grants nothing: whatever is reached through it is decided by the
//! rule of the host path it points at.
//!
//! One link stands for a whole subtree, so a layout where part of an alias has
//! another source (an explicit mirror inside a cache alias, say) cannot be
//! expressed and is refused before launch.

use std::path::{Path, PathBuf};

use crate::boundary::{BoundaryMount, SANDBOX_HOME};
use crate::error::SandboxError;

/// One link below the private HOME: `relative` names it, `target` is the host path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HomeLink {
    pub relative: PathBuf,
    pub target: PathBuf,
}

/// The links that stand for the HOME aliases of `mounts`, in path order.
///
/// An alias whose source does not `exist` is left out where bubblewrap leaves
/// its mount out (a missing cache or optional mirror). An alias below a link
/// that already reaches the same host path needs no link of its own; one that
/// would reach a different host path is an overlay and is refused.
pub(crate) fn plan_links(
    mounts: &[BoundaryMount],
    exists: impl Fn(&Path) -> bool,
) -> Result<Vec<HomeLink>, SandboxError> {
    let mut wanted: Vec<HomeLink> = mounts
        .iter()
        .filter(|mount| mount.sandbox != mount.host)
        .filter(|mount| !((mount.cache || mount.optional) && !exists(&mount.host)))
        .filter_map(|mount| {
            let relative = mount.sandbox.strip_prefix(SANDBOX_HOME).ok()?;
            (!relative.as_os_str().is_empty()).then(|| HomeLink {
                relative: relative.to_owned(),
                target: mount.host.clone(),
            })
        })
        .collect();
    // Path order puts every alias after the aliases above it.
    wanted.sort_by(|a, b| a.relative.cmp(&b.relative));
    let mut links: Vec<HomeLink> = Vec::new();
    for alias in wanted {
        let covering = links
            .iter()
            .find(|link| alias.relative.starts_with(&link.relative));
        match covering {
            None => links.push(alias),
            Some(link) => {
                let below = alias
                    .relative
                    .strip_prefix(&link.relative)
                    .expect("covered");
                if alias.target != link.target.join(below) {
                    return Err(overlay(link, &alias));
                }
            }
        }
    }
    Ok(links)
}

fn overlay(outer: &HomeLink, inner: &HomeLink) -> SandboxError {
    SandboxError::InvalidSpec {
        detail: format!(
            "the HOME alias ~/{} ({}) lies inside the HOME alias ~/{} ({}) but has another \
             source; the macOS sandbox puts one link in HOME per alias and cannot overlay a \
             subtree. Declare only one of the two directories, or the outer one in full",
            inner.relative.display(),
            inner.target.display(),
            outer.relative.display(),
            outer.target.display(),
        ),
    }
}

/// The paths a profile must protect from writes, below the canonical `home`:
/// each link and each directory between `home` and a link. A command cannot
/// move, delete or replace them, and can still create entries next to them.
pub(crate) fn protected_paths(home: &Path, links: &[HomeLink]) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = links
        .iter()
        .flat_map(|link| {
            link.relative
                .ancestors()
                .filter(|relative| !relative.as_os_str().is_empty())
                .map(|relative| home.join(relative))
                .collect::<Vec<_>>()
        })
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// Puts `links` below `home`, opening every directory from `home` down one
/// component at a time without following a link, and creating the missing
/// ones. An existing link at a link's place is replaced; any other entry there,
/// or anything but a directory on the way, fails the wrap and nothing is
/// changed through it. `opened` sees each directory right after it is opened.
#[cfg(target_os = "macos")]
pub(crate) fn apply_links(
    home: &Path,
    links: &[HomeLink],
    opened: &mut dyn FnMut(&Path),
) -> Result<(), SandboxError> {
    use rustix::fs::{
        AtFlags, Mode, OFlags, mkdirat, open, openat, readlinkat, symlinkat, unlinkat,
    };
    use rustix::io::Errno;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let failed = |path: &Path, detail: String| SandboxError::InvalidSpec {
        detail: format!("HOME link {}: {detail}", path.display()),
    };
    for link in links {
        let path = home.join(&link.relative);
        let mut fd = open(home, flags, Mode::empty())
            .map_err(|error| failed(home, format!("HOME cannot be opened: {error}")))?;
        opened(home);
        let mut at = home.to_path_buf();
        let mut parts: Vec<_> = link.relative.components().collect();
        let Some(std::path::Component::Normal(name)) = parts.pop() else {
            return Err(failed(&path, "not a plain relative path".to_owned()));
        };
        for part in parts {
            let std::path::Component::Normal(part) = part else {
                return Err(failed(&path, "not a plain relative path".to_owned()));
            };
            at.push(part);
            fd = match openat(&fd, part, flags, Mode::empty()) {
                Err(Errno::NOENT) => {
                    match mkdirat(&fd, part, Mode::RWXU) {
                        Ok(()) | Err(Errno::EXIST) => {}
                        Err(error) => return Err(failed(&at, error.to_string())),
                    }
                    openat(&fd, part, flags, Mode::empty())
                }
                result => result,
            }
            .map_err(|error| failed(&at, format!("not a directory of HOME ({error})")))?;
            opened(&at);
        }
        match readlinkat(&fd, name, Vec::new()) {
            Ok(target) if target.as_bytes() == link.target.as_os_str().as_encoded_bytes() => {
                continue;
            }
            Ok(_) => unlinkat(&fd, name, AtFlags::empty())
                .map_err(|error| failed(&path, error.to_string()))?,
            Err(Errno::NOENT) => {}
            Err(Errno::INVAL) => {
                return Err(failed(
                    &path,
                    "an entry that is not a link is in the place of the link".to_owned(),
                ));
            }
            Err(error) => return Err(failed(&path, error.to_string())),
        }
        symlinkat(&link.target, &fd, name).map_err(|error| failed(&path, error.to_string()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
