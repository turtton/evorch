//! The record a successful update leaves, and the out-link it owns.
//!
//! `last.json` says which builds the update replaced and which one it started, so a later
//! window of an older build can point at the newer one. Only the writing side is here; the
//! reading side (the start-up notice) belongs to the notice itself.
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::fs;
use std::{
    io::{self, Read},
    path::{Path, PathBuf},
};

/// Builds that led to the current one are kept up to this many, the first (the build the
/// chain started from) always among them.
pub(super) const FROM_KEPT: usize = 16;

/// A record larger than this is not read: a real one is a few hundred bytes.
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub v: u32,
    pub from_exes: Vec<PathBuf>,
    pub to_exe: PathBuf,
    pub gui: PathBuf,
    pub link: Option<PathBuf>,
}

#[cfg(test)]
pub use core_launcher::update_paths::record::path as record_path;

#[cfg(unix)]
pub fn links_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("update").join("links")
}

/// The previous record, when there is a readable one.
pub fn read(config_dir: &Path) -> Option<Record> {
    let mut text = String::new();
    let file = core_launcher::update_paths::record::open(config_dir).ok()?;
    file.take(MAX_BYTES + 1).read_to_string(&mut text).ok()?;
    if text.len() as u64 > MAX_BYTES {
        return None;
    }
    let record: Record = serde_json::from_str(&text).ok()?;
    #[cfg(windows)]
    if record.link.is_some() || record.to_exe != record.gui {
        return None;
    }
    (record.v == 1).then_some(record)
}

pub enum Commit {
    Cancelled,
    Published(Option<PathBuf>),
}

#[cfg(test)]
pub fn write_success(
    config_dir: &Path,
    old_exe: &Path,
    new_exe: &Path,
    gui: &Path,
    link: Option<&Path>,
) -> io::Result<Option<PathBuf>> {
    match write_success_if(config_dir, old_exe, new_exe, gui, link, || true)? {
        Commit::Published(old) => Ok(old),
        Commit::Cancelled => unreachable!(),
    }
}

/// Stage the record, then check both children immediately before committing.
/// Only a successful commit transfers ownership of the old link.
pub fn write_success_if(
    config_dir: &Path,
    old_exe: &Path,
    new_exe: &Path,
    gui: &Path,
    link: Option<&Path>,
    commit: impl FnOnce() -> bool,
) -> io::Result<Commit> {
    let previous = read(config_dir);
    let mut from_exes = vec![old_exe.to_path_buf()];
    if let Some(previous) = &previous
        && previous.to_exe == old_exe
    {
        for exe in &previous.from_exes {
            if exe != new_exe && !from_exes.contains(exe) {
                from_exes.push(exe.clone());
            }
        }
        // The origin of the chain is kept; the oldest of the rest are dropped.
        if from_exes.len() > FROM_KEPT {
            let origin = from_exes.pop();
            from_exes.truncate(FROM_KEPT - 1);
            from_exes.extend(origin);
        }
    }
    let record = Record {
        v: 1,
        from_exes,
        to_exe: new_exe.to_path_buf(),
        gui: gui.to_path_buf(),
        link: link.map(Path::to_path_buf),
    };
    let bytes = serde_json::to_vec(&record).map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    #[cfg(windows)]
    if link.is_some() || new_exe != gui {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if !core_launcher::update_paths::record::publish(config_dir, &bytes, commit)? {
        return Ok(Commit::Cancelled);
    }
    Ok(Commit::Published(
        previous
            .and_then(|previous| previous.link)
            .filter(|old| Some(old.as_path()) != link),
    ))
}

/// Remove an out-link this window owns: only a symbolic link directly inside the links
/// directory of `config_dir`. Anything else is left alone.
#[cfg(unix)]
pub fn remove_link(config_dir: &Path, link: &Path) -> io::Result<bool> {
    if link.parent() != Some(links_dir(config_dir).as_path()) {
        return Ok(false);
    }
    match fs::symlink_metadata(link) {
        Ok(meta) if meta.file_type().is_symlink() => {
            fs::remove_file(link)?;
            Ok(true)
        }
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

// Windows has no Nix out-links. Even an unsolicited link in a
// response or an old record can never authorize a deletion.
#[cfg(windows)]
pub fn remove_link(_: &Path, _: &Path) -> io::Result<bool> {
    Ok(false)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_window_exiting_during_staging_preserves_the_previous_record_and_link() {
        let dir = tempfile::tempdir().unwrap();
        let links = links_dir(dir.path());
        fs::create_dir_all(&links).unwrap();
        let link = links.join("old");
        std::os::unix::fs::symlink("/old", &link).unwrap();
        let old = Path::new("/old");
        let new = Path::new("/new");
        write_success(dir.path(), Path::new("/original"), old, old, Some(&link)).unwrap();
        let before = read(dir.path()).unwrap();
        let mut window = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let recorded = write_success_if(dir.path(), old, new, new, None, || {
            window.kill().unwrap();
            window.wait().unwrap();
            window.try_wait().unwrap().is_none()
        })
        .unwrap();
        assert!(matches!(recorded, Commit::Cancelled));
        assert_eq!(read(dir.path()).unwrap(), before);
        assert_eq!(fs::read_link(link).unwrap(), old);
        assert_eq!(fs::read_dir(dir.path().join("update")).unwrap().count(), 2);
    }

    use std::os::unix::fs::symlink;

    #[test]
    fn only_a_symlink_directly_in_the_links_directory_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let links = links_dir(dir.path());
        fs::create_dir_all(&links).unwrap();
        let target = dir.path().join("target");
        fs::create_dir(&target).unwrap();
        let link = links.join("a-1");
        symlink(&target, &link).unwrap();
        let plain = links.join("plain");
        fs::write(&plain, "x").unwrap();
        let nested = links.join("sub");
        fs::create_dir(&nested).unwrap();
        let deep = nested.join("b");
        symlink(&target, &deep).unwrap();
        let outside = dir.path().join("outside");
        symlink(&target, &outside).unwrap();

        assert!(remove_link(dir.path(), &link).unwrap());
        assert!(!link.exists() && target.exists());
        for kept in [&plain, &deep, &outside] {
            assert!(!remove_link(dir.path(), kept).unwrap());
            assert!(fs::symlink_metadata(kept).is_ok());
        }
        assert!(!remove_link(dir.path(), &link).unwrap());
    }

    #[test]
    fn a_second_update_continues_the_chain_and_names_the_link_it_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b, c) = (
            Path::new("/a/gui"),
            Path::new("/b/gui"),
            Path::new("/c/gui"),
        );
        let (l1, l2) = (Path::new("/l/1"), Path::new("/l/2"));
        assert_eq!(write_success(dir.path(), a, b, b, Some(l1)).unwrap(), None);
        assert_eq!(
            write_success(dir.path(), b, c, c, Some(l2)).unwrap(),
            Some(l1.to_path_buf())
        );
        let record = read(dir.path()).unwrap();
        assert_eq!(record.from_exes, [b.to_path_buf(), a.to_path_buf()]);
        assert_eq!(record.to_exe, c);
        // An update from an unrelated build starts a new chain.
        write_success(
            dir.path(),
            Path::new("/d/gui"),
            Path::new("/e/gui"),
            c,
            None,
        )
        .unwrap();
        assert_eq!(
            read(dir.path()).unwrap().from_exes,
            [PathBuf::from("/d/gui")]
        );
    }

    #[test]
    fn a_record_larger_than_any_real_one_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        write_success(
            dir.path(),
            Path::new("/a/gui"),
            Path::new("/b/gui"),
            Path::new("/b/bin/gui"),
            None,
        )
        .unwrap();
        assert!(read(dir.path()).is_some());
        let padded = format!(
            "{}{}",
            fs::read_to_string(record_path(dir.path())).unwrap(),
            " ".repeat(MAX_BYTES as usize)
        );
        fs::write(record_path(dir.path()), padded).unwrap();
        assert_eq!(read(dir.path()), None);
    }
}
