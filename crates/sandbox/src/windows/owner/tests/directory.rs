use crate::windows::{
    Workspace,
    directory::{Directory, below},
};
use crate::{LivePaths, PathAccess, SandboxBoundary, ThreadReadDirectory};
use std::{fs, path::Path};

#[test]
fn compare_dos_and_verbatim_components_exactly() {
    let root = Path::new(r"\\?\C:\Data");
    assert_eq!(
        below(Path::new(r"C:\Data\資料"), root),
        Some(Path::new("資料"))
    );
    for path in [
        r"D:\Data",
        r"C:\data",
        r"C:\Data2",
        r"C:\Data\..\other",
        r"\\server\share\Data",
    ] {
        assert_eq!(below(Path::new(path), root), None);
    }
}

#[test]
fn external_request_stops_on_revoke_even_after_readding_the_same_path() {
    let project = tempfile::tempdir().unwrap();
    let extra = tempfile::tempdir().unwrap();
    let root = extra.path().canonicalize().unwrap();
    let selected = root.join("資料");
    fs::create_dir(&selected).unwrap();
    let paths = LivePaths::new(vec![root.clone()]);
    let policy = SandboxBoundary::new(project.path().into())
        .with_allowed(paths.clone(), PathAccess::ReadWrite)
        .scratch_only_writes();
    let workspace = Workspace::capture(&policy).unwrap();
    let request = || {
        let Directory::External(request) = Directory::shell(&workspace, Some(&selected)).unwrap()
        else {
            panic!("expected external directory")
        };
        request
    };
    let pending = request();
    let pinned = request().pin(&workspace).unwrap();
    assert_eq!(pinned.root, selected.canonicalize().unwrap());
    assert!(fs::rename(&selected, root.join("renamed")).is_err());
    paths.set(vec![]);
    assert!(Directory::shell(&workspace, Some(&selected)).is_err());
    paths.set(vec![root]);
    assert!(pending.pin(&workspace).is_err());
    assert!(pinned.hold().is_err());
    assert!(pinned.validate(&workspace).is_err());
    assert!(request().pin(&workspace).is_ok());
}

#[test]
fn a_stale_or_nested_private_directory_never_becomes_an_ordinary_grant() {
    let project = tempfile::tempdir().unwrap();
    let extra = tempfile::tempdir().unwrap();
    let root = extra.path().canonicalize().unwrap();
    let private = root.join("private");
    let scratch = root.join("scratch");
    windows_security::create_private(&private).unwrap();
    fs::create_dir(&scratch).unwrap();
    let policy = SandboxBoundary::new(project.path().into())
        .read_only(&root)
        .with_thread_read_directory(ThreadReadDirectory::capture_private(&private).unwrap());
    let permitted = |boundary: &SandboxBoundary, path: &Path| {
        let workspace = Workspace::capture(boundary).unwrap();
        let Ok(Directory::External(request)) = Directory::shell(&workspace, Some(path)) else {
            return false;
        };
        request.pin(&workspace).is_ok()
    };
    assert!(permitted(&policy, &private));
    assert!(!permitted(&policy, &root));
    assert!(!permitted(&policy.clone().with_scratch(&scratch), &scratch));
    assert!(!permitted(&policy.clone().read_write(&root), &private));
    fs::rename(&private, root.join("old")).unwrap();
    windows_security::create_private(&private).unwrap();
    assert!(!permitted(&policy, &private));
    assert!(!permitted(&policy, &root));
    let confined = SandboxBoundary::new(project.path().into())
        .read_write(&root)
        .scratch_only_writes();
    assert!(!permitted(&confined, &root));
    for name in [
        r"C:\",
        r"C:\dir\..\other",
        r"\\server\share",
        r"\\.\C:\dir",
        r"C:relative",
    ] {
        assert!(!permitted(&policy, Path::new(name)));
    }
}

#[test]
fn external_selection_requires_all_mandatory_roots_but_skips_missing_optional_ones() {
    let project = tempfile::tempdir().unwrap();
    let extra = tempfile::tempdir().unwrap();
    let root = extra.path().canonicalize().unwrap();
    let missing = project.path().join("missing");
    let policy = SandboxBoundary::new(project.path().into()).read_only(&root);
    let pin = |policy| {
        let workspace = Workspace::capture(&policy).unwrap();
        let Directory::External(request) = Directory::shell(&workspace, Some(&root)).unwrap()
        else {
            panic!("expected external directory")
        };
        request.pin(&workspace)
    };
    assert!(pin(policy.clone().read_only(&missing)).is_ok());
    let required = policy.read_write(&missing);
    assert!(pin(required.clone()).is_err());
    fs::create_dir(&missing).unwrap();
    assert!(pin(required).is_ok());
}
