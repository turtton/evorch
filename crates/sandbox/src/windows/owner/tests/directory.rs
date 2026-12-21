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

#[test]
fn git_admission_excludes_stale_or_protected_roots_even_under_a_broader_grant() {
    use crate::windows::directory::GitAccess;
    let project = tempfile::tempdir().unwrap();
    let primary = tempfile::tempdir().unwrap();
    let root = primary.path().canonicalize().unwrap();
    let git = root.join(".git");
    windows_security::create_private(&git).unwrap();
    let paths = LivePaths::new(vec![root.clone()]);
    let boundary = SandboxBoundary::new(project.path().into())
        .with_allowed(paths.clone(), PathAccess::ReadOnly);
    let workspace = Workspace::capture(&boundary).unwrap();
    let capture = || GitAccess::capture(&workspace);
    let pending = capture();
    let pinned = capture().pin(&workspace, &git).unwrap();
    assert!(fs::rename(&git, root.join("renamed")).is_err());
    assert!(capture().pin(&workspace, &root.join(".GIT")).is_err());
    paths.set(Vec::new());
    paths.set(vec![root.clone()]);
    assert!(pinned.hold().is_err());
    assert!(pinned.validate(&workspace).is_err());
    assert!(pending.pin(&workspace, &git).is_err());
    drop(pinned);
    let fails = |boundary: &SandboxBoundary| {
        let workspace = Workspace::capture(boundary).unwrap();
        assert!(
            GitAccess::capture(&workspace)
                .pin(&workspace, &git)
                .is_err()
        );
    };
    fails(&boundary.clone().with_scratch(&git));
    let mut cache = boundary.clone();
    cache.cargo_home = Some(root.clone());
    fails(&cache);
    let private = boundary
        .clone()
        .with_thread_read_directory(ThreadReadDirectory::capture_private(&git).unwrap());
    fails(&private);
    fs::rename(&git, root.join("old")).unwrap();
    windows_security::create_private(&git).unwrap();
    fails(&private);
    paths.set(vec![git.clone()]);
    assert!(capture().pin(&workspace, &git).is_ok());
}

#[test]
fn only_ordinary_git_queries_can_use_a_second_directory_and_never_request_edits() {
    use super::*;
    let project = tempfile::tempdir().unwrap();
    let ledger = SpawnLedger::new();
    let policy =
        crate::platform::detect_owned(SandboxConfig::new(project.path().into()), &ledger).unwrap();
    for (script, offline, eligible) in [
        ("git diff", false, true),
        ("git status --short", false, true),
        ("git ls-files | rg src - | sort", false, true),
        ("git branch --show-current", true, false),
        ("type notes.txt", false, false),
        ("argv [\"./tool.exe\"]", false, false),
    ] {
        let ShellLaunch::Isolated(shell) = policy
            .prepare_shell(ShellSpec {
                script: script.into(),
                cwd: None,
                interactive: false,
                extra_env: if offline {
                    vec![("CARGO_NET_OFFLINE".into(), "true".into())]
                } else {
                    Vec::new()
                },
            })
            .unwrap()
        else {
            panic!("expected isolated shell")
        };
        assert_eq!(shell.git_access.is_some(), eligible);
        if eligible {
            assert!(Permit::request(&Request::Isolated(Box::new(shell), true)).is_none());
        }
    }
}

#[test]
fn revocation_during_copy_invalidates_the_worktree_before_resume() {
    use super::*;
    let project = tempfile::tempdir().unwrap();
    let primary = tempfile::tempdir().unwrap();
    let git = primary.path().canonicalize().unwrap().join(".git");
    fs::create_dir(&git).unwrap();
    let paths = LivePaths::new(vec![git.clone()]);
    let boundary = SandboxBoundary::new(project.path().into())
        .with_allowed(paths.clone(), PathAccess::ReadOnly);
    let workspace = Workspace::capture(&boundary).unwrap();
    let (_cancel, signal) = watch::channel(false);
    let (done, _receipt) = oneshot::channel();
    let launch = Launch {
        ledger: SpawnLedger::new(),
        cancel: signal,
        deadline: None,
        ready: None,
        done,
        stop: Arc::default(),
        permit: None,
    };
    let mut context = Prepare {
        launch: &launch,
        workspace: &workspace,
        git_access: Some(GitAccess::capture(&workspace)),
        external: None,
    };
    context.pin_git_common(&git).unwrap();
    assert!(context.pin_git_common(&git).is_err());
    context.check().unwrap();
    paths.set(Vec::new());
    paths.set(vec![git]);
    assert!(context.check().is_err());
    let selected = context.external.unwrap();
    assert!(selected.validate(&workspace).is_err());
    assert!(selected.hold().is_err());
    assert_eq!(launch.ledger.child_stats().registered, 0);
}
