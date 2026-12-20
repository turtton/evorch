//! Read only explicitly staged worktree files, index and local objects.
//! No Git startup, global configuration, external drivers or hooks.
mod attributes;
mod config;
mod index;
mod measure;
mod patch;
mod repository;

use gix_hash::{Kind, ObjectId};
use gix_object::{FindExt, Kind::Blob};
use repository::{read, unsupported};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};

const MAX_FILE: usize = 16 << 20;

fn blob_id(kind: Kind, data: &[u8]) -> io::Result<ObjectId> {
    gix_object::compute_hash(kind, Blob, data).map_err(|_| unsupported())
}

// Only names enumerated in this immutable snapshot may be opened. Reject
// short names and case aliases, even when the filesystem resolves them.
#[derive(Default)]
struct Directories(HashMap<PathBuf, HashSet<OsString>>);

impl Directories {
    fn worktree(&mut self, root: &Path, path: &str) -> io::Result<Option<Vec<u8>>> {
        let mut current = root.to_owned();
        for part in path.split('/') {
            let names = match self.0.entry(current.clone()) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    let names = fs::read_dir(&current)?
                        .map(|item| item.map(|f| f.file_name()))
                        .collect::<io::Result<HashSet<_>>>()?;
                    if names.iter().any(|name| {
                        name.eq_ignore_ascii_case(".gitattributes")
                            && (current != root || name != ".gitattributes")
                    }) {
                        return Err(unsupported());
                    }
                    e.insert(names)
                }
            };
            current.push(part);
            if !names.contains(std::ffi::OsStr::new(part)) {
                return if current.try_exists()? {
                    Err(unsupported())
                } else {
                    Ok(None)
                };
            }
        }
        read(&current, MAX_FILE as u64).map(Some)
    }
}

fn original<'a>(
    store: &gix_odb::Handle,
    entry: &index::Entry<'_>,
    buffer: &'a mut Vec<u8>,
) -> io::Result<&'a [u8]> {
    let object = store.find(&entry.id, buffer).map_err(|_| unsupported())?;
    if object.kind != Blob
        || object.data.len() > MAX_FILE
        || gix_object::compute_hash(entry.id.kind(), Blob, object.data)
            .map_err(|_| unsupported())?
            != entry.id
    {
        return Err(unsupported());
    }
    Ok(object.data)
}

fn objects(git: &Path, hash: gix_hash::Kind) -> io::Result<gix_odb::Handle> {
    gix_odb::at_opts(
        git.join("objects"),
        hash,
        None,
        gix_odb::store::init::Options {
            alloc_limit_bytes: Some(MAX_FILE * 2),
            current_dir: Some(git.to_owned()),
            use_multi_pack_index: false,
            ..Default::default()
        },
    )
}

fn patch(root: &Path, filter: Option<&str>) -> io::Result<Vec<u8>> {
    let git = root.join(".git");
    let settings = repository::validate(&git)?;
    let index = git.join("index");
    if !index.try_exists()? {
        return Ok(Vec::new());
    }
    let data = read(&index, 64 << 20)?;
    let entries = index::parse(&data, settings.format)?;
    let store = objects(&git, settings.format)?;
    let mut directories = Directories::default();
    let mut attributes =
        attributes::Attributes::load(root, &mut directories, &entries, &store, &settings)?;
    let mut buf = Vec::new();
    let mut patch = patch::Patch::default();
    let mut remaining = 512usize << 20;
    for entry in entries {
        if let Some(path) = filter
            && path != "."
            && path != entry.path
            && !entry
                .path
                .strip_prefix(path)
                .is_some_and(|s| s.starts_with('/'))
        {
            continue;
        }
        let original = original(&store, &entry, &mut buf)?;
        let mut new = directories.worktree(root, entry.path)?;
        remaining = remaining
            .checked_sub(original.len() + new.as_ref().map_or(0, Vec::len))
            .ok_or(io::ErrorKind::FileTooLarge)?;
        if let Some(data) = &mut new {
            attributes::clean(data, original, attributes.digest(entry.path))?;
        }
        patch.append(&store, &settings, &entry, original, new)?;
    }
    Ok(patch.0)
}

/// Entry point for the separately packaged, resource-limited worker.
pub fn run() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let first = args.next().ok_or_else(unsupported)?;
    if first == "--measure-replay" {
        let root = PathBuf::from(args.next().ok_or_else(unsupported)?);
        let mut next = || {
            args.next()
                .and_then(|s| s.into_string().ok())
                .ok_or_else(unsupported)
        };
        let baseline = crate::measurement::Baseline::new(next()?, next()?)?;
        if !root.is_absolute() || args.next().is_some() {
            return Err(unsupported());
        }
        return io::stdout()
            .lock()
            .write_all(&measure::run(&root, baseline)?);
    }
    let root = PathBuf::from(first);
    let filter = args
        .next()
        .map(|s| s.into_string().map_err(|_| unsupported()))
        .transpose()?;
    if !root.is_absolute() || args.next().is_some() {
        return Err(unsupported());
    }
    let output = patch(&root, filter.as_deref())?;
    io::stdout().lock().write_all(&output)
}
