//! Only trust guidance read through a local, single-link config file.
//! Hold the parent chain and exclude writers and renames during the read.
//! The loaded configuration keeps a stamp, never a lock that prevents saves.
use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};
use windows_security::{
    FileTimes, file_times, identity,
    installation::{Directory, local_name, same_name},
    relative,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReadId {
    object: (u64, u64),
    bytes: u64,
    times: FileTimes,
}

fn stamp(file: &File) -> Option<ReadId> {
    Some(ReadId {
        object: identity(file).ok()?,
        bytes: file.metadata().ok()?.len(),
        times: file_times(file).ok()?,
    })
}

struct Source {
    _parent: Directory,
    file: File,
    real: PathBuf,
}

fn source(path: &Path) -> Option<Source> {
    local_name(path).ok()?;
    let parent = Directory::pin(path.parent()?).ok()?;
    let file = relative::open_source(parent.handle(), Path::new(path.file_name()?)).ok()?;
    let real = path.canonicalize().ok()?;
    same_name(path, &real).ok()?;
    if identity(&File::open(&real).ok()?).ok()? != identity(&file).ok()? {
        return None;
    }
    Some(Source {
        _parent: parent,
        file,
        real,
    })
}

pub(crate) fn read(path: &Path, read_id: &mut Option<ReadId>) -> io::Result<String> {
    *read_id = None;
    let Some(mut input) = source(path) else {
        // Ordinary configuration still loads. The host refuses guidance
        // when the exact source could not be established.
        return std::fs::read_to_string(path);
    };
    let before = stamp(&input.file);
    let mut text = String::new();
    input.file.read_to_string(&mut text)?;
    *read_id = before.filter(|id| id.bytes == text.len() as u64 && Some(*id) == stamp(&input.file));
    Ok(text)
}

pub(super) fn resolve(path: &Path) -> Option<(PathBuf, ReadId)> {
    let input = source(path)?;
    Some((input.real, stamp(&input.file)?))
}
