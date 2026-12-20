//! The file system requests of `apply_patch`, made through directories opened
//! from the regions of the call.
//!
//! The patch engine names entries by canonical absolute paths. Looking at an
//! entry (a link on the way, a missing name) selects the region that covers it
//! and opens its directory from that region's root one `openat` at a time
//! without following a link. Reading, writing and removing a file is stricter:
//! for each path the patch names, the executor fixed two targets before the
//! tool started, the entry that is unlinked or replaced and the file its
//! contents are read from and written to. After resolving a path the engine
//! asks [`PatchFs::confirms`] whether it ended at the very location fixed for
//! that path and that role; only then is the location bound to that
//! selection, and every later read, write, removal and directory creation at
//! the location opens through it. A link that was retargeted after the check,
//! also to a file another path of the patch has approved, is refused before
//! anything is read there, and a path that does not exist yet is refused
//! while planning, before any directory or file is created. A name that was
//! swapped for a link or a different kind of entry is refused by the open.
//! Only the answer to "what is this entry" is given for locations outside
//! every region: the engine needs it to find where a path leads, and it
//! reveals no contents.

use std::collections::BTreeMap;
use std::fs::Permissions;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use apply_patch::{FileContents, PatchFs, Probe, TargetRole};
use sandbox::PathAccess;
use sandbox::pinned::{
    ChildKind, ResolvedRegions, TargetKind, TargetSelection, create_temp_file, remove_child_file,
    rename_child, stat_child,
};

use crate::file_scope::{
    PatchSelection, before_leaf, open_entry_creating_selected, open_entry_selected, open_selected,
};

/// What the executor selected for one path of the patch. A path selected twice
/// differently is `Conflict`: neither selection is taken over the other.
#[derive(Debug, Clone, Default)]
enum Fixed {
    #[default]
    Missing,
    One(TargetSelection),
    Conflict,
}

impl Fixed {
    fn add(&mut self, selection: TargetSelection) {
        *self = match std::mem::take(self) {
            Self::Missing => Self::One(selection),
            Self::One(fixed) if fixed == selection => Self::One(fixed),
            Self::One(_) | Self::Conflict => Self::Conflict,
        };
    }
}

#[derive(Debug, Default)]
struct Fixes {
    entry: Fixed,
    content: Fixed,
}

#[derive(Debug)]
pub(crate) struct PinnedPatchFs {
    regions: ResolvedRegions,
    /// By the path the patch names, as [`apply_patch::PatchTarget::resolved`].
    fixed: BTreeMap<PathBuf, Fixes>,
    /// The selection every access at a location goes through: the one the
    /// last [`PatchFs::confirms`] that said yes for it was made with.
    bound: BTreeMap<PathBuf, TargetSelection>,
}

impl PinnedPatchFs {
    /// `selections` holds, for each path the patch names, the entry and
    /// content selections the executor made.
    pub(crate) fn new(regions: ResolvedRegions, selections: Vec<PatchSelection>) -> Self {
        let mut fixed: BTreeMap<PathBuf, Fixes> = BTreeMap::new();
        for (input, entry, selection) in selections {
            let fixes = fixed.entry(input).or_default();
            if entry {
                fixes.entry.add(selection);
            } else {
                fixes.content.add(selection);
            }
        }
        Self {
            regions,
            fixed,
            bound: BTreeMap::new(),
        }
    }

    fn entry(&self, location: &Path) -> io::Result<TargetSelection> {
        self.regions.select_entry(location).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not an absolute path", location.display()),
            )
        })
    }

    /// The selection a confirmed location is accessed through.
    fn bound(&self, location: &Path) -> io::Result<&TargetSelection> {
        self.bound
            .get(location)
            .ok_or_else(|| not_approved(location))
    }

    fn changeable(&self, location: &Path) -> io::Result<&TargetSelection> {
        let selection = self.bound(location)?;
        if selection.access() == Some(PathAccess::ReadWrite) {
            Ok(selection)
        } else {
            Err(outside(location, "changed"))
        }
    }
}

fn not_approved(location: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "{} was not approved by this run's file boundary for this call, so it was not accessed. Specify the path again with every symbolic link already resolved",
            location.display()
        ),
    )
}
fn outside(location: &Path, what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "{} is outside what the sandbox boundary lets file tools {what}",
            location.display()
        ),
    )
}

impl PatchFs for PinnedPatchFs {
    fn confirms(&mut self, input: &Path, role: TargetRole, location: &Path) -> bool {
        let Some(fixes) = self.fixed.get(input) else {
            return false;
        };
        let Fixed::One(selection) = (match role {
            TargetRole::Entry => &fixes.entry,
            TargetRole::Content => &fixes.content,
        }) else {
            return false;
        };
        if selection.location() != location {
            return false;
        }
        match self.bound.get(location) {
            Some(bound) => bound == selection,
            None => {
                self.bound.insert(location.to_path_buf(), selection.clone());
                true
            }
        }
    }

    fn probe(&mut self, entry: &Path) -> io::Result<Probe> {
        let selection = self.entry(entry)?;
        let held = match open_entry_selected(&selection) {
            Ok(held) => held,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Probe::Absent),
            Err(error) => return Err(error),
        };
        before_leaf(entry);
        let stat = match stat_child(held.parent(), held.name()) {
            Ok(stat) => stat,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Probe::Absent),
            Err(error) => return Err(error),
        };
        Ok(match stat.kind {
            #[cfg(unix)]
            ChildKind::Symlink => Probe::Link(sandbox::pinned::read_child_link(
                held.parent(),
                held.name(),
            )?),
            // The Windows pinned walk rejects all reparse points.
            #[cfg(windows)]
            ChildKind::Symlink => return Err(not_approved(entry)),
            ChildKind::Directory => Probe::Directory,
            ChildKind::File => Probe::File,
            ChildKind::Other => Probe::Other,
        })
    }

    fn read_file(&mut self, entry: &Path) -> io::Result<FileContents> {
        let selection = self.bound(entry)?;
        if selection.access().is_none() {
            return Err(outside(entry, "read"));
        }
        let opened = open_selected(selection)?;
        match opened.kind() {
            TargetKind::File => {}
            TargetKind::Directory => return Err(apply_patch_directory()),
            TargetKind::Other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "path is not a regular file",
                ));
            }
        }
        let mut file = opened.into_file();
        let mode = file.metadata()?.permissions();
        let mut content = String::new();
        file.read_to_string(&mut content)?;
        Ok(FileContents { content, mode })
    }

    fn within_allowed_area(&mut self, location: &Path) -> bool {
        self.regions
            .select(location)
            .is_some_and(|selection| selection.access().is_some())
    }

    fn create_parent_dirs(&mut self, entry: &Path) -> io::Result<()> {
        let selection = self.changeable(entry)?;
        open_entry_creating_selected(selection).map(drop)
    }

    fn write_file(
        &mut self,
        entry: &Path,
        content: &str,
        mode: Option<Permissions>,
    ) -> io::Result<()> {
        let selection = self.changeable(entry)?;
        let held = open_entry_selected(selection)?;
        let (mut file, temp) = create_temp_file(held.parent())?;
        let written = (|| {
            file.write_all(content.as_bytes())?;
            file.flush()?;
            if let Some(mode) = mode {
                file.set_permissions(mode)?;
            }
            drop(file);
            rename_child(held.parent(), &temp, held.name())
        })();
        if written.is_err() {
            let _ = remove_child_file(held.parent(), &temp);
        }
        written
    }

    fn remove_file(&mut self, entry: &Path) -> io::Result<()> {
        let selection = self.changeable(entry)?;
        let held = open_entry_selected(selection)?;
        before_leaf(entry);
        remove_child_file(held.parent(), held.name())
    }
}

fn apply_patch_directory() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "path is a directory")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use sandbox::SandboxBoundary;
    use std::os::unix::fs::symlink;

    struct Layout {
        _dir: tempfile::TempDir,
        root: PathBuf,
        regions: ResolvedRegions,
    }

    /// `link` leads to `file`; `other` is a second file.
    fn layout() -> Layout {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("file"), "text").unwrap();
        std::fs::write(root.join("other"), "text").unwrap();
        symlink(root.join("file"), root.join("link")).unwrap();
        let regions = ResolvedRegions::resolve(
            &SandboxBoundary::new(root.clone())
                .without_tool_caches()
                .regions(),
        );
        Layout {
            _dir: dir,
            root,
            regions,
        }
    }

    impl Layout {
        fn select(&self, name: &str) -> TargetSelection {
            self.regions.select(&self.root.join(name)).unwrap()
        }

        /// What the executor fixes for the path `link`: its own entry and the file it leads to.
        fn fs(&self, targets: &[(&str, bool, &str)]) -> PinnedPatchFs {
            PinnedPatchFs::new(
                self.regions.clone(),
                targets
                    .iter()
                    .map(|(input, entry, location)| {
                        (self.root.join(input), *entry, self.select(location))
                    })
                    .collect(),
            )
        }
    }

    // Given: a path whose entry is a link and whose content is the file it leads to
    // When: the engine asks for each role at the location of the other, or at another path's file
    // Then: only the fixed location of the role is confirmed, and nothing else is accessible
    #[test]
    fn a_location_is_confirmed_only_for_the_path_and_role_it_was_fixed_for() {
        let layout = layout();
        let mut fs = layout.fs(&[
            ("link", true, "link"),
            ("link", false, "file"),
            ("second", true, "other"),
            ("second", false, "other"),
        ]);
        let at = |name: &str| layout.root.join(name);

        assert!(!fs.confirms(&at("link"), TargetRole::Entry, &at("file")));
        assert!(!fs.confirms(&at("link"), TargetRole::Content, &at("link")));
        assert!(!fs.confirms(&at("link"), TargetRole::Content, &at("other")));
        assert!(!fs.confirms(&at("second"), TargetRole::Content, &at("file")));
        assert!(!fs.confirms(&at("unlisted"), TargetRole::Content, &at("file")));
        assert!(fs.read_file(&at("file")).is_err());
        assert!(fs.remove_file(&at("link")).is_err());

        assert!(fs.confirms(&at("link"), TargetRole::Content, &at("file")));
        assert_eq!(fs.read_file(&at("file")).unwrap().content, "text");
        assert!(fs.read_file(&at("other")).is_err());
        assert!(fs.confirms(&at("link"), TargetRole::Entry, &at("link")));
        fs.remove_file(&at("link")).unwrap();
        assert!(!at("link").exists() && std::fs::symlink_metadata(at("link")).is_err());
        assert!(at("file").exists(), "the link was unlinked, not followed");
    }

    // Given: a path the executor selected twice with different results
    // When: the engine asks for it
    // Then: neither selection is taken: the answer is no
    #[test]
    fn conflicting_selections_for_one_path_confirm_nothing() {
        let layout = layout();
        let mut fs = layout.fs(&[
            ("link", false, "file"),
            ("link", false, "other"),
            ("link", true, "link"),
            ("link", true, "link"),
        ]);
        let at = |name: &str| layout.root.join(name);

        assert!(!fs.confirms(&at("link"), TargetRole::Content, &at("file")));
        assert!(!fs.confirms(&at("link"), TargetRole::Content, &at("other")));
        assert!(fs.confirms(&at("link"), TargetRole::Entry, &at("link")));
    }
}
