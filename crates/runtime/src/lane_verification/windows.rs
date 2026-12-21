//! Local lane evidence. Check the submitted spelling before any lookup,
//! then prove containment again using only pinned directory identities.
use super::*;
use std::{fs::File, io, path::Component};
use windows_security::{
    file_times, identity,
    installation::{Directory, local_name, same_name},
    relative,
};

fn unavailable() -> LaneError {
    operation(LaneOperationError::EvidenceUnavailable)
}

fn local(path: &Path) -> io::Result<()> {
    local_name(path)?;
    for part in path.components() {
        if let Component::Normal(name) = part {
            relative::check_long_name(name.to_str().ok_or(io::ErrorKind::InvalidInput)?)?;
        }
    }
    Ok(())
}

pub(super) fn resolve(workspace: Option<&Path>, reference: &Path) -> Result<PathBuf, LaneError> {
    if let Some(dir) = workspace {
        local(dir).map_err(|_| unavailable())?;
    }
    let path = if reference.is_absolute() {
        reference.to_owned()
    } else {
        if reference.has_root() || reference.file_name().is_none() {
            return Err(unavailable());
        }
        let mut path = workspace.ok_or_else(unavailable)?.to_owned();
        // A verbatim workspace can normalize a joined path. Validate
        // components first, accepting either separator in relative names.
        for part in reference.components() {
            match part {
                Component::CurDir => (),
                Component::Normal(name) => {
                    relative::check_long_name(name.to_str().ok_or_else(unavailable)?)
                        .map_err(|_| unavailable())?;
                    path.push(name);
                }
                _ => return Err(unavailable()),
            }
        }
        path
    };
    local(&path).map_err(|_| unavailable())?;
    Ok(path)
}

fn parent_under(parent: &Path, dirs: &[PathBuf]) -> Result<(Directory, Directory), LaneError> {
    for root in dirs {
        if local(root).is_err() || !parent.ancestors().any(|part| same_name(root, part).is_ok()) {
            continue;
        }
        let Ok(base) = Directory::pin(root) else {
            continue;
        };
        let dir = Directory::pin(parent).map_err(|_| unavailable())?;
        if base.relative_directory(&dir).is_ok_and(|r| r.is_some()) {
            return Ok((base, dir));
        }
    }
    Err(unavailable())
}

#[derive(PartialEq, Eq)]
struct Stamp {
    id: (u64, u64),
    length: u64,
    changed: (i64, i64),
    modified: (i64, i64),
}

fn stamp(file: &File) -> io::Result<Stamp> {
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let times = file_times(file)?;
    Ok(Stamp {
        id: identity(file)?,
        length: meta.len(),
        changed: times.changed,
        modified: times.modified,
    })
}

pub(super) fn file_digest(path: &Path, dirs: &[PathBuf]) -> Result<String, LaneError> {
    local(path).map_err(|_| unavailable())?;
    let (_root, parent) = parent_under(path.parent().ok_or_else(unavailable)?, dirs)?;
    let leaf = Path::new(path.file_name().ok_or_else(unavailable)?);
    let open = || -> io::Result<(File, Stamp)> {
        let file = relative::open_source(parent.handle(), leaf)?;
        let state = stamp(&file)?;
        // open_source uses the same parent object on every open and
        // holds off writers and deleters through the final comparison.
        same_name(path, &path.canonicalize()?)?;
        Ok((file, state))
    };
    let (file, before) = open().map_err(|_| unavailable())?;
    let digest = hash_file(&file, before.length)?;
    let changed = || operation(LaneOperationError::ArtifactChanged);
    if stamp(&file).map_err(|_| changed())? != before || open().map_err(|_| changed())?.1 != before
    {
        return Err(changed());
    }
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn windows_lane_files_keep_their_names_and_identities_through_verification() {
        let root = test_support::files::long_tempdir().unwrap();
        let dir = root.path();
        let roots = [dir.to_owned()];
        let resolve_name = |value: &str| resolve(Some(dir), Path::new(value));
        let path = dir.join("作業").join("report 1.txt");
        fs::create_dir(path.parent().unwrap()).unwrap();
        fs::write(&path, b"result").unwrap();
        let expected = format!("{:x}", Sha256::digest(b"result"));
        let start = Instant::now();
        for name in [
            "./作業/report 1.txt",
            r"作業\report 1.txt",
            path.to_str().unwrap(),
        ] {
            let selected = resolve_name(name).unwrap();
            assert_eq!(file_digest(&selected, &roots).unwrap(), expected);
        }
        let dos = dir.to_str().unwrap().trim_start_matches(r"\\?\");
        assert_eq!(file_digest(&path, &[PathBuf::from(dos)]).unwrap(), expected);
        eprintln!("Windows lane artifact observations: {:?}", start.elapsed());
        for bad in [
            r"\rooted",
            "C:relative",
            r"\\server\share\secret",
            r"\\?\UNC\server\share\secret",
            r"\\.\PhysicalDrive0",
            "a/../report.txt",
            "report:meta",
            "REPORT~1.TXT",
            "COM1.log",
            "trailing. ",
            "sub/../../report",
            "",
        ] {
            assert!(resolve_name(bad).is_err(), "{bad}");
        }
        for bad in [r"\\server\share", "C:relative", r"C:\work\..", r"\rooted"] {
            assert!(resolve(Some(Path::new(bad)), Path::new("file")).is_err());
        }

        let denied = |path: &Path| {
            assert_eq!(
                file_digest(path, &roots).unwrap_err().code,
                "evidence_unavailable"
            )
        };
        let writer = File::options().write(true).open(&path).unwrap();
        denied(&path);
        drop(writer);
        let link = dir.join("second");
        fs::hard_link(&path, &link).unwrap();
        denied(&path);
        denied(&link);
        fs::remove_file(&link).unwrap();
        assert_eq!(file_digest(&path, &roots).unwrap(), expected);
        fs::write(format!("{}:side", path.display()), b"stream").unwrap();
        denied(&path);
        let large = dir.join("large");
        let resize = |size| File::create(&large).unwrap().set_len(size).unwrap();
        resize(64 * 1024 * 1024 + 1);
        denied(&large);
        resize(64 * 1024 * 1024);
        let start = Instant::now();
        assert_eq!(file_digest(&large, &roots).unwrap().len(), 64);
        eprintln!("Windows lane artifact at 64 MiB: {:?}", start.elapsed());
    }
}
