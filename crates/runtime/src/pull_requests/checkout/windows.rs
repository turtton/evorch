//! A single checkout observation retains every admitted candidate until
//! the last HEAD or lane evidence read. Git reports names, never authority.
use super::{CheckoutMiss, MAX_CHECKOUT_CANDIDATES};
use crate::windows_paths::{below, local, pin_under};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
use windows_security::{identity, installation::Directory};

#[derive(Default)]
pub(crate) struct Observation {
    roots: BTreeMap<PathBuf, Directory>,
    candidates: BTreeMap<(u64, u64), Directory>,
}

impl Observation {
    pub(crate) fn authorized(&mut self, path: &Path, dirs: &[PathBuf]) -> Option<PathBuf> {
        let (base, selected) = pin_under(path, dirs).ok()?;
        let canonical = selected.path().to_owned();
        self.roots.insert(base.path().to_owned(), base);
        self.roots.insert(canonical.clone(), selected);
        Some(canonical)
    }

    pub(super) fn root(&mut self, path: &Path) -> Result<Option<PathBuf>, CheckoutMiss> {
        if local(path).is_err() {
            return Ok(None);
        }
        let dir = match Directory::pin(path) {
            Ok(value) => value,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(CheckoutMiss::ReadFailed),
        };
        let key = dir.path().to_owned();
        if !self.roots.contains_key(&key) {
            if self.roots.len() >= MAX_CHECKOUT_CANDIDATES {
                return Err(CheckoutMiss::TooManyCandidates);
            }
            self.roots.insert(key.clone(), dir);
        }
        Ok(Some(key))
    }

    fn remember(&mut self, dir: Directory) -> Result<PathBuf, CheckoutMiss> {
        let id = identity(dir.handle()).map_err(|_| CheckoutMiss::ReadFailed)?;
        if let Some(known) = self.candidates.get(&id) {
            return Ok(known.path().to_owned());
        }
        if self.candidates.len() >= MAX_CHECKOUT_CANDIDATES {
            return Err(CheckoutMiss::TooManyCandidates);
        }
        let path = dir.path().to_owned();
        self.candidates.insert(id, dir);
        Ok(path)
    }

    /// A project can start in a subdirectory. Only an actual ancestor of
    /// this particular Git invocation can be its reported top level.
    pub(super) fn top(
        &mut self,
        root: &Path,
        path: &Path,
    ) -> Result<Option<PathBuf>, CheckoutMiss> {
        let fail = |_| CheckoutMiss::ReadFailed;
        local(path).map_err(fail)?;
        if !below(path, root) {
            return Err(CheckoutMiss::ReadFailed);
        }
        let query = self.roots.get(root).ok_or(CheckoutMiss::ReadFailed)?;
        let top = Directory::pin(path).map_err(fail)?;
        if top.relative_directory(query).map_err(fail)?.is_none() {
            return Err(CheckoutMiss::ReadFailed);
        }
        self.remember(top).map(Some)
    }

    pub(super) fn linked(
        &mut self,
        root: &Path,
        path: &Path,
    ) -> Result<Option<PathBuf>, CheckoutMiss> {
        let fail = |_| CheckoutMiss::ReadFailed;
        local(path).map_err(fail)?;
        if !below(root, path) {
            return Ok(None);
        }
        let base = self.roots.get(root).ok_or(CheckoutMiss::ReadFailed)?;
        let linked = Directory::pin(path).map_err(fail)?;
        if base.relative_directory(&linked).map_err(fail)?.is_none() {
            return Err(CheckoutMiss::ReadFailed);
        }
        self.remember(linked).map(Some)
    }
}
