//! The descriptor-relative walk behind [`super::enumerate`].

mod collector;
pub(super) mod hook;
mod list;
mod marker;
mod root;
mod rules;
mod walk;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use super::{EnumerateError, Enumeration, Limits, Manifest};

pub(super) fn enumerate(
    path: &Path,
    limits: &Limits,
    cancel: &AtomicBool,
) -> Result<Enumeration, EnumerateError> {
    let root = root::open(path)?;
    let (entries, excluded) = walk::Walk::new(limits, cancel).run(&root.directory.fd)?;
    Ok(Enumeration {
        root: root.identity,
        repo: None,
        manifest: Arc::new(Manifest::from_entries(entries)),
        excluded,
    })
}
