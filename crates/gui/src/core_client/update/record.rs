//! The record a successful update leaves, and the out-link it owns.
//!
//! `last.json` says which builds the update replaced and which one it started, so a later
//! window of an older build can point at the newer one. Only the writing side is here; the
//! reading side (the start-up notice) belongs to the notice itself.
use serde::{Deserialize, Serialize};
use std::{
    fs,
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

pub fn record_path(config_dir: &Path) -> PathBuf {
    config_dir.join("update").join("last.json")
}

pub fn links_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("update").join("links")
}

/// The previous record, when there is a readable one.
pub fn read(config_dir: &Path) -> Option<Record> {
    let mut text = String::new();
    fs::File::open(record_path(config_dir))
        .ok()?
        .take(MAX_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > MAX_BYTES {
        return None;
    }
    let record: Record = serde_json::from_str(&text).ok()?;
    (record.v == 1).then_some(record)
}

/// Write the record of a successful update (temporary file, then rename). Returns the link of
/// the record it replaced when that is another one, for the caller to remove.
pub fn write_success(
    config_dir: &Path,
    old_exe: &Path,
    new_exe: &Path,
    gui: &Path,
    link: Option<&Path>,
) -> io::Result<Option<PathBuf>> {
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
    let path = record_path(config_dir);
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("no record directory"))?;
    fs::create_dir_all(dir)?;
    let temporary = dir.join(format!(".last.json.{}", std::process::id()));
    fs::write(
        &temporary,
        serde_json::to_vec(&record).map_err(io::Error::other)?,
    )?;
    fs::rename(&temporary, &path)?;
    Ok(previous
        .and_then(|previous| previous.link)
        .filter(|old| Some(old.as_path()) != link))
}

/// Remove an out-link this window owns: only a symbolic link directly inside the links
/// directory of `config_dir`. Anything else is left alone.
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

#[cfg(test)]
mod tests {
    use super::*;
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
