//! Exercise Windows-specific artifact handling without symlink privileges.
#![cfg(windows)]

use eval::output::PinnedDir;
use std::{fs, io};

#[test]
fn artifacts_are_atomic_and_confined_to_the_selected_directory() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let dir = PinnedDir::open_root(root.path())?.ensure_dir("試行")?;
    dir.write_new("結果", b"old")?;
    assert!(dir.write_new("結果", b"collision").is_err());
    assert_eq!(dir.read("結果")?, b"old");
    dir.write("結果", b"new")?;
    assert_eq!(dir.read("結果")?, b"new");
    for name in [r"..\outside", "結果:stream", "結果.", "結果 "] {
        assert!(dir.write(name, b"invalid").is_err());
        assert!(dir.read(name).is_err());
    }
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    assert!(!root.path().join("outside").try_exists()?);
    Ok(())
}

#[test]
fn opening_an_artifact_refuses_an_external_hard_link() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let dir = PinnedDir::open_root(root.path())?.ensure_dir("runs")?;
    let external = root.path().join("outside");
    fs::write(&external, b"external")?;
    fs::hard_link(&external, dir.join("artifact"))?;
    assert!(dir.read("artifact").is_err());
    assert!(dir.open_regular("artifact").is_err());
    assert_eq!(fs::read(&external)?, b"external");
    Ok(())
}
