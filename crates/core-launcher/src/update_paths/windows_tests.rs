use super::*;
use std::fs;

fn installation() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
    let root = dir.path().join("更新 folder");
    windows_security::create_private(&root).unwrap();
    let bin = root.join("bin");
    windows_security::create_private(&bin).unwrap();
    for file in ["gui.exe", "evorch-core.exe"] {
        fs::write(bin.join(file), "image").unwrap();
    }
    (dir, root)
}

fn pair(root: &Path) -> io::Result<Output> {
    inspect_output(
        root,
        Path::new("bin/gui.exe"),
        Path::new(r"bin\evorch-core.exe"),
    )
}

#[test]
fn pins_both_members_until_release_and_detects_same_size_replacement() {
    let (_dir, root) = installation();
    let output = pair(&root).unwrap();
    let (root, gui, core) = (output.root.clone(), output.gui.clone(), output.core.clone());
    drop(output);
    let lease = pin_prepared(&root, &gui, &core).unwrap();
    for entry in [&gui, &core] {
        recheck(&root, entry).unwrap();
        assert!(fs::write(&entry.path, "other").is_err());
        assert!(fs::rename(&entry.path, entry.path.with_extension("old")).is_err());
    }
    assert!(fs::rename(root.join("bin"), root.join("moved")).is_err());
    drop(lease);
    fs::rename(&core.path, core.path.with_extension("old")).unwrap();
    fs::write(&core.path, "image").unwrap();
    assert!(pin_prepared(&root, &gui, &core).is_err());
    recheck(&root, &gui).unwrap();
    assert!(recheck(&root, &core).is_err());
    assert_ne!(pair(&root).unwrap().core.identity.ino, core.identity.ino);
}

#[test]
fn entries_refuse_ambiguous_components_aliases_and_untrusted_loader_directories() {
    let (_dir, root) = installation();
    for bad in [
        r"bin\..\bin\gui.exe",
        r"bin\.\gui.exe",
        "bin//gui.exe",
        "bin/gui.exe:alt",
        r"C:\gui.exe",
        r"bin\NUL.exe",
        "bin/gui.exe ",
    ] {
        assert!(inspect(&root, Path::new(bad)).is_err(), "{bad}");
    }
    assert!(pair(&root.join("..").join("更新 folder")).is_err());
    let alias = root.join("more.exe");
    fs::hard_link(root.join("bin/gui.exe"), &alias).unwrap();
    assert!(pair(&root).is_err());
    fs::remove_file(alias).unwrap();
    let status = std::process::Command::new("icacls.exe")
        .arg(root.join("bin"))
        .args(["/grant", "*S-1-1-0:(W)"])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(pair(&root).is_err());
}

#[test]
fn the_next_gui_must_reopen_the_core_that_was_checked() {
    let (_dir, root) = installation();
    let gui = Path::new("bin/gui.exe");
    let standard = Path::new("bin/evorch-core.exe");
    for bad in ["evorch-core.exe", "bin/other.exe"] {
        fs::write(root.join(bad), "image").unwrap();
        assert!(inspect_output(&root, gui, Path::new(bad)).is_err());
    }
    assert!(inspect_output(&root, standard, standard).is_err());
    assert!(inspect_output(&root, gui, standard).is_ok());
}
