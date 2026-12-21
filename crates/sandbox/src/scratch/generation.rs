//! A new scratch path for each ownership generation (ADR 0052, escaped descendants).
//!
//! Seatbelt has no PID namespace, so a process that left its group keeps the
//! profile of its run after the run ends, and that profile names the scratch
//! by path. On macOS a scratch therefore lives at `<name>.g<generation>`, and
//! the first process to prepare `name` takes a generation of its own: it clones
//! the newest earlier generation into fresh inodes at its new path and detaches
//! the earlier ones. A process keeps its generation for its whole life, so the
//! path stays the same across the runs, resets and resumes of one owner.
//!
//! A generation is the minute it was taken (since 2026), at least one more than
//! the newest on disk, so a later owner never uses a path again, and the newest
//! of several left behind by a crash is the one with the largest number. It is
//! written as five lowercase base-36 digits after a dot: six bytes more on the
//! path, which keeps a socket below the scratch within `sun_path` (104 bytes).

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};

const SEPARATOR: char = '.';
const WIDTH: usize = 5;
const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
/// 2026-01-01T00:00:00Z.
const EPOCH_SECONDS: u64 = 1_767_225_600;

/// The generation each `<parent>/<name>` has in this process.
static TAKEN: LazyLock<Mutex<HashMap<PathBuf, u64>>> = LazyLock::new(Default::default);

/// The entry name of generation `generation` of `name`.
pub(super) fn entry(name: &str, generation: u64) -> String {
    let mut digits = Vec::new();
    let mut rest = generation;
    while rest > 0 || digits.len() < WIDTH {
        digits.push(DIGITS[usize::try_from(rest % 36).expect("a digit")]);
        rest /= 36;
    }
    digits.reverse();
    format!(
        "{name}{SEPARATOR}{}",
        String::from_utf8(digits).expect("ASCII")
    )
}

/// The scratch name of a directory entry, without its generation. A plain name
/// (a directory from before generations) is its own scratch name.
pub(super) fn base(entry: &str) -> &str {
    split(entry).map_or(entry, |(name, _)| name)
}

fn split(entry: &str) -> Option<(&str, u64)> {
    let (name, generation) = entry.rsplit_once(SEPARATOR)?;
    if name.is_empty()
        || generation.len() < WIDTH
        || !generation
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte.is_ascii_lowercase())
    {
        return None;
    }
    let value = u64::from_str_radix(generation, 36).ok()?;
    (entry_suffix_is_canonical(generation, value)).then_some((name, value))
}

/// Only the spelling [`entry`] writes counts, so one generation has one name.
fn entry_suffix_is_canonical(generation: &str, value: u64) -> bool {
    entry("", value)[1..] == *generation
}

/// The existing generations of `name` under `parent`, oldest first. A plain
/// `name` directory counts as generation zero.
pub(super) fn existing(parent: &Path, name: &str) -> io::Result<Vec<(u64, PathBuf)>> {
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(file_name) = entry.file_name().into_string() else {
            continue;
        };
        let generation = if file_name == name {
            Some(0)
        } else {
            split(&file_name)
                .filter(|(base, _)| *base == name)
                .map(|(_, generation)| generation)
        };
        if let Some(generation) = generation {
            found.push((generation, entry.path()));
        }
    }
    found.sort();
    Ok(found)
}

/// The path of `name` in this process: its generation once it has one, else a
/// new generation reserved now, newer than any on disk, which [`take`] keeps.
pub(super) fn current(parent: &Path, name: &str) -> io::Result<PathBuf> {
    let mut taken = TAKEN.lock().unwrap_or_else(PoisonError::into_inner);
    let found = existing(parent, name)?;
    let generation = own(&mut taken, parent, name, &found);
    Ok(parent.join(entry(name, generation)))
}

/// This process's generation of `name`, given the generations `found` on disk.
/// It keeps the one it has unless a newer one is on disk (a later owner took
/// over meanwhile); otherwise it takes one newer than every generation found.
fn own(
    taken: &mut HashMap<PathBuf, u64>,
    parent: &Path,
    name: &str,
    found: &[(u64, PathBuf)],
) -> u64 {
    let newest = found.last().map(|(generation, _)| *generation);
    let key = parent.join(name);
    match taken.get(&key) {
        Some(&generation) if newest.is_none_or(|newest| newest <= generation) => generation,
        _ => {
            let generation = now().max(newest.map_or(0, |newest| newest.saturating_add(1)));
            taken.insert(key, generation);
            generation
        }
    }
}

/// What [`take`] decided: the directory of this process's generation, and the
/// earlier generations the caller detaches once that directory is in place.
pub(super) struct Taken {
    pub dir: PathBuf,
    pub earlier: Vec<PathBuf>,
}

/// The directory of this process's generation of `name` (see [`own`]), cloned
/// from the newest earlier generation when it does not exist yet.
///
/// The newest earlier generation is cloned into `stage` (a fresh, hidden name
/// under `parent`) and renamed into place, and every earlier generation is
/// returned for detaching. Without an earlier one the directory starts empty:
/// a first use, or a reset that emptied this owner's directory. The caller
/// holds the parent's lease.
pub(super) fn take(parent: &Path, name: &str, stage: &Path) -> io::Result<Taken> {
    let mut taken = TAKEN.lock().unwrap_or_else(PoisonError::into_inner);
    let found = existing(parent, name)?;
    let generation = own(&mut taken, parent, name, &found);
    let dir = parent.join(entry(name, generation));
    let earlier: Vec<PathBuf> = found
        .iter()
        .filter(|(_, path)| *path != dir)
        .map(|(_, path)| path.clone())
        .collect();
    if !found.iter().any(|(_, path)| *path == dir)
        && let Some(source) = earlier.last()
    {
        clone_tree(source, stage)?;
        std::fs::rename(stage, &dir)?;
    }
    Ok(Taken { dir, earlier })
}

/// Lets this process take a new generation of `name` at its next prepare, as a
/// new owner would.
#[cfg(test)]
pub(super) fn forget(parent: &Path, name: &str) {
    TAKEN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&parent.join(name));
}

/// Minutes since 2026-01-01, or zero for a clock before it.
fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            elapsed.as_secs().saturating_sub(EPOCH_SECONDS) / 60
        })
}

/// Clones the directory tree at `source` to the new path `destination` on the
/// same volume (APFS), without following a link: every file of the clone is a
/// new inode, so a descriptor or a hard link to an earlier file never reaches
/// what is written to the clone. Both paths are entries of the private parent.
fn clone_tree(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    const CLONE_NOFOLLOW: u32 = 0x0001;
    const CLONE_NOOWNERCOPY: u32 = 0x0002;
    if !std::fs::symlink_metadata(source)?.is_dir() {
        return Err(io::Error::other(format!(
            "{} is not a directory",
            source.display()
        )));
    }
    let source = std::ffi::CString::new(source.as_os_str().as_bytes())?;
    let destination = std::ffi::CString::new(destination.as_os_str().as_bytes())?;
    // SAFETY: both arguments are NUL-terminated paths that outlive the call.
    let cloned = unsafe {
        libc::clonefileat(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            destination.as_ptr(),
            CLONE_NOFOLLOW | CLONE_NOOWNERCOPY,
        )
    };
    if cloned == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests;
