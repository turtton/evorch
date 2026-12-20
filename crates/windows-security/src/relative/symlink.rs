//! Replay relative links only when the snapshot target's Windows type can be
//! established without following any link or leaving the selected root.
use super::{FILE_OPEN, FILE_READ_DATA, child, component, denied, identity, pin_parents};
use std::{
    fs::File,
    io,
    os::windows::fs::{symlink_dir, symlink_file},
    path::Path,
};

fn check_name(name: &str) -> io::Result<()> {
    component(Path::new(name))?;
    let stem = name
        .split('.')
        .next()
        .unwrap()
        .trim_end()
        .to_ascii_uppercase();
    let number = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    if matches!(
        stem.as_str(),
        "CON" | "AUX" | "PRN" | "NUL" | "CONIN$" | "CONOUT$"
    ) || number.is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n))
        || name
            .chars()
            .any(|c| c.is_control() || "<>\"|?*".contains(c))
    {
        return Err(denied());
    }
    Ok(())
}

// FILE_READ_DATA (FILE_LIST_DIRECTORY for directories) makes this open
// participate in Windows sharing checks. Attribute-only opens would allow
// the entry to be renamed before CreateSymbolicLinkW.
fn pin_target_entry(parent: &File, name: &str) -> io::Result<File> {
    child(parent, Path::new(name), FILE_READ_DATA, 0, FILE_OPEN)
}

/// Create a new link in the directory previously opened by the caller.
/// Windows requires a choice of file or directory at creation time. The
/// snapshot stores only target bytes, so dangling targets cannot be replayed.
pub fn create_local_symlink(
    root: &Path,
    relative: &Path,
    expected_parent: &File,
    target: &[u8],
) -> io::Result<()> {
    let relative = relative.to_str().ok_or_else(denied)?;
    let mut path = root.to_owned();
    let mut depth = 0;
    for name in relative.split(['/', '\\']) {
        check_name(name)?;
        path.push(name);
        depth += 1;
    }
    let mut pins = pin_parents(&path)?;
    if identity(pins.last().ok_or_else(denied)?)? != identity(expected_parent)? {
        return Err(denied());
    }
    let floor = pins.len().checked_sub(depth).ok_or_else(denied)?;
    let target = std::str::from_utf8(target).map_err(|_| denied())?;
    // Retain even directories traversed before a parent component.
    let mut visited = Vec::new();
    let mut parts = target.split(['/', '\\']).peekable();
    let mut directory = true;
    while let Some(name) = parts.next() {
        match name {
            "." => continue,
            ".." if pins.len() > floor + 1 => {
                visited.push(pins.pop().ok_or_else(denied)?);
                continue;
            }
            _ => check_name(name)?,
        }
        let parent = pins.last().ok_or_else(denied)?;
        // FILE_OPEN_REPARSE_POINT and identity checks are applied by child.
        let handle = pin_target_entry(parent, name)?;
        directory = handle.metadata()?.is_dir();
        if !directory && parts.peek().is_some() {
            return Err(denied());
        }
        pins.push(handle);
    }
    // Native relative reparse data uses Windows separators.
    let target = target.replace('/', "\\");
    if directory {
        symlink_dir(target, path)
    } else {
        symlink_file(target, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relative::open_root;
    use std::fs;
    use std::os::windows::fs::FileTypeExt;

    #[test]
    fn pinned_target_entries_cannot_be_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = open_root(tmp.path()).unwrap();
        fs::create_dir(tmp.path().join("folder")).unwrap();
        fs::write(tmp.path().join("file"), b"data").unwrap();
        for name in ["file", "folder"] {
            let path = tmp.path().join(name);
            let moved = tmp.path().join(format!("{name}-moved"));
            let guard = pin_target_entry(&parent, name).unwrap();
            assert!(fs::rename(&path, &moved).is_err());
            drop(guard);
            fs::rename(&path, &moved).unwrap();
        }
    }

    #[test]
    fn only_local_non_link_targets_can_be_replayed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        let dir = root.join("sub");
        fs::create_dir_all(&dir).unwrap();
        fs::write(root.join("日本語"), b"contents").unwrap();
        fs::create_dir(root.join("other")).unwrap();
        let parent = open_root(&dir).unwrap();
        let create = |path: &str, target: &[u8]| {
            create_local_symlink(&root, Path::new(path), &parent, target)
        };
        for target in [
            "",
            "../missing",
            "../..",
            "C:relative",
            "C:/outside",
            "//server/share",
            "/root",
            "NUL.txt",
            "aux",
            "x:stream",
            "../日本語/..",
            "../other./..",
        ] {
            assert!(create("sub/link", target.as_bytes()).is_err(), "{target}");
        }
        assert!(create("sub/link", &[255]).is_err());
        assert!(create("link", b"other").is_err());
        for name in ["sub/../link", "sub/con", "sub/a:b", "sub/link."] {
            assert!(create(name, b"../other").is_err());
        }
        fs::write(dir.join("occupied"), b"original").unwrap();
        assert!(create("sub/occupied", b"../other").is_err());
        assert_eq!(fs::read(dir.join("occupied")).unwrap(), b"original");
        let target = r"..\日本語";
        if let Err(error) = create("sub/link", target.as_bytes()) {
            if error.raw_os_error() == Some(1314) && std::env::var_os("GITHUB_ACTIONS").is_none() {
                eprintln!("Creating symbolic links requires Developer Mode or privilege");
                return;
            }
            panic!("{error}");
        }
        assert_eq!(fs::read_link(dir.join("link")).unwrap(), Path::new(target));
        assert!(
            dir.join("link")
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink_file()
        );
        assert_eq!(fs::read(dir.join("link")).unwrap(), b"contents");
        create("sub/directory", b"../other").unwrap();
        assert!(
            dir.join("directory")
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink_dir()
        );
        assert!(create("sub/chain", b"link").is_err());
        assert!(create("sub/chain", b"directory/../link").is_err());
        let other = open_root(&root.join("other")).unwrap();
        assert!(create_local_symlink(&root, Path::new("sub/directory/new"), &other, b".").is_err());
        assert!(!root.join("other/new").exists());
    }
}
