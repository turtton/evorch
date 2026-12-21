//! Local storage for the workbench's last successful desktop update.
//! The launcher owns installation and local path checks. The workbench
//! owns the record format and decides whether the takeover can commit.
#[cfg(unix)]
use std::fs;
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
};

pub fn path(config_dir: &Path) -> PathBuf {
    config_dir.join("update").join("last.json")
}

pub fn open(config_dir: &Path) -> io::Result<File> {
    #[cfg(unix)]
    let file = fs::File::open(path(config_dir))?;
    #[cfg(windows)]
    let file = {
        let dir = config_dir.join("update");
        let _pins = windows_security::relative::pin_parents(&dir)?;
        let _config = windows_security::open_private(config_dir)?;
        let directory = windows_security::open_private(&dir)?;
        let file = windows_security::relative::open_file(&directory, Path::new("last.json"))?;
        windows_security::validate_private_file(&file)?;
        file
    };
    Ok(file)
}

/// Flush a private temporary file. Ask the caller once before atomically
/// replacing the record. Cancellation leaves the old file in place.
pub fn publish(config_dir: &Path, bytes: &[u8], commit: impl FnOnce() -> bool) -> io::Result<bool> {
    let path = path(config_dir);
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("no record directory"))?;
    #[cfg(unix)]
    {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        fs::create_dir_all(dir)?;
        let temporary = dir.join(format!(".last.json.{}", uuid::Uuid::new_v4()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        let published = (|| {
            file.write_all(bytes)?;
            file.sync_all()?;
            if !commit() {
                return Ok::<_, io::Error>(false);
            }
            fs::rename(&temporary, &path)?;
            Ok(true)
        })();
        if !matches!(published, Ok(true)) {
            let _ = fs::remove_file(&temporary);
        }
        if !published? {
            return Ok(false);
        }
    }
    #[cfg(windows)]
    {
        let _pins = windows_security::relative::pin_parents(dir)?;
        let _config = windows_security::open_private(config_dir)?;
        windows_security::ensure_private(dir)?;
        if !windows_security::replace_private_if(dir, Path::new("last.json"), bytes, commit)? {
            return Ok(false);
        }
    }
    Ok(true)
}
