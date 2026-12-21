use super::*;
use crate::appcontainer::{ScratchOwner, stage::Roots};
use crate::job::suspended::at;

impl Area {
    pub(super) fn remove(&mut self) -> io::Result<()> {
        self.retire(None)
    }

    pub(super) fn retire(
        &mut self,
        expected: Option<(Roots, Option<&ScratchOwner>)>,
    ) -> io::Result<()> {
        use crate::relative::Removal;
        // A failed cleanup must never retry a lookup against a replacement.
        let Some(id) = self.id.take() else {
            return Ok(());
        };
        let parent = self.parents.last().ok_or_else(denied)?;
        let name = Path::new(self.path.file_name().ok_or_else(denied)?);
        let root = Removal::open(parent, name).map_err(at("open stage root"))?;
        crate::verify_private(root.file())?;
        if !root.file().metadata()?.is_dir() || identity(root.file())? != id {
            return Err(denied());
        }
        // Pin both children and verify their exact names and identities
        // before touching either tree. An interrupted preparation may
        // have created only part of the pair, always with strict ownership.
        let names = relative::enumerate_from_start(root.file(), 3)?;
        if names.len() > 2 || (expected.is_some() && names.len() != 2) {
            return Err(denied());
        }
        let mut children = Vec::new();
        for name in names {
            let (id, owner, label) = if name == "workspace" {
                (expected.map(|(ids, _)| ids.workspace), None, "workspace")
            } else if name == "scratch" {
                (
                    expected.map(|(ids, _)| ids.scratch),
                    expected.and_then(|(_, owner)| owner),
                    "scratch",
                )
            } else {
                return Err(denied());
            };
            let child = Removal::open(root.file(), Path::new(&name))
                .map_err(|e| io::Error::new(e.kind(), format!("open {label} directory: {e}")))?;
            if !child.file().metadata()?.is_dir()
                || (id.is_some() && Some(identity(child.file())?) != id)
            {
                return Err(denied());
            }
            children.push((child, label, owner));
        }
        let mut left = 2 * Limits::default().entries;
        for (child, label, owner) in children {
            clear(child.file(), 1, &mut left, label, owner)?;
            child
                .remove()
                .map_err(|e| io::Error::new(e.kind(), format!("remove {label} directory: {e}")))?;
        }
        root.remove().map_err(at("remove stage root"))
    }
}

fn clear(
    dir: &File,
    depth: usize,
    left: &mut usize,
    label: &str,
    owner: Option<&ScratchOwner>,
) -> io::Result<()> {
    if depth > Limits::default().depth + 1 {
        return Err(denied());
    }
    let entries = relative::enumerate_from_start(dir, *left + 1)?;
    *left = left.checked_sub(entries.len()).ok_or_else(denied)?;
    for name in entries {
        let entry = relative::Removal::for_removal(dir, Path::new(&name), owner)
            .map_err(|e| io::Error::new(e.kind(), format!("open {label} entry: {e}")))?;
        if entry.file().metadata()?.is_dir() {
            clear(entry.file(), depth + 1, left, label, owner)?;
        }
        entry
            .remove()
            .map_err(|e| io::Error::new(e.kind(), format!("remove {label} entry: {e}")))?;
    }
    Ok(())
}

impl Drop for Area {
    fn drop(&mut self) {
        // Unwinding is the only path that does not report an error to the
        // caller. Normal preparation failure and retirement use remove().
        if let Err(error) = self.remove() {
            eprintln!("could not retire isolated workspace: {error}");
        }
    }
}
