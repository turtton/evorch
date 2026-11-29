//! All global collection tests run under an injected pseudo-/var/tmp.
use super::super::managed::{self, Candidate, Format, Kind, Lease, MARKER, TTL};
use super::*;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, FileTimes},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, PermissionsExt, symlink},
    },
    time::{SystemTime, UNIX_EPOCH},
};
fn modified(path: &Path, at: SystemTime) {
    File::open(path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(at))
        .unwrap();
}
fn old() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(100)
}
fn now() -> SystemTime {
    old() + TTL + Duration::from_secs(1)
}
fn owner_digest(owner: &Path) -> String {
    Sha256::digest(owner.as_os_str().as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn fixture(base: &Path, kind: Kind, owner: Option<&Path>) -> PathBuf {
    let name = match kind {
        Kind::Fixed => format!("evo-{}-{}", euid(), &owner_digest(owner.unwrap())[..8]),
        Kind::Ephemeral => format!("evo-{}-a1B2c3", euid()),
        Kind::Standalone => "evo-Zx9876".into(),
        Kind::Attachments => format!(
            "evo-attachments-{}-{}",
            euid(),
            owner_digest(owner.unwrap())
        ),
    };
    let path = base.join(name);
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    let fd = open(&path, FLAGS, Mode::empty()).unwrap();
    Format::new(kind, owner).write(&fd).unwrap();
    if let (Kind::Fixed, Some(owner)) = (kind, owner) {
        let digest = owner_digest(owner);
        fs::write(path.join(IDENTITY_MARKER), digest).unwrap();
        fs::set_permissions(
            path.join(IDENTITY_MARKER),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    fs::write(path.join("payload"), "temporary").unwrap();
    modified(&path.join(MARKER), old());
    path
}
fn pace(shared: &Shared) -> Pace<'_> {
    Pace {
        shared,
        delay: Duration::ZERO,
        entries: 0,
        step: None,
        enumeration_error: None,
        foreign_inode: None,
        throttle: None,
        guard_step: None,
    }
}
fn collect(base: &Path, at: SystemTime) {
    assert_eq!(
        scan_orphans(base, at, &mut pace(&Shared::default()), &mut HashSet::new()).unwrap(),
        Outcome::Complete
    );
}
#[test]
fn orphan_scratch_three_formats_and_internal_trash_are_collected_without_following_links() {
    let temp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("keep"), "keep").unwrap();
    for kind in [Kind::Fixed, Kind::Ephemeral, Kind::Standalone] {
        let owner = temp.path().join("missing-owner");
        let path = fixture(
            temp.path(),
            kind,
            (kind == Kind::Fixed).then_some(owner.as_path()),
        );
        fs::create_dir(path.join(".trash-interrupted")).unwrap();
        fs::write(path.join(".trash-interrupted/file"), "trash").unwrap();
        symlink(outside.path(), path.join("link")).unwrap();
        collect(temp.path(), now());
        assert!(!path.exists(), "{kind:?}");
    }
    assert_eq!(fs::read(outside.path().join("keep")).unwrap(), b"keep");
}
#[test]
fn orphan_scratch_unmarked_wrong_names_attachments_and_top_level_trash_are_retained() {
    let temp = tempfile::tempdir().unwrap();
    for name in [
        format!("evo-{}-a1B2c3", euid()),
        "evo-socket".into(),
        "evo-rv595".into(),
        format!("evo-{}-KGAMYl", euid()),
        format!("evo-{}-12345678", euid()),
        "evo-attachments-1000-12345678".into(),
        format!("evo-{}-a1B2c3", euid() + 1),
        ".trash-any".into(),
    ] {
        let path = temp.path().join(name);
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        fs::write(path.join("keep"), "keep").unwrap();
    }
    // Even a valid marker cannot turn an attachment or top-level trash into scratch.
    for name in [
        format!("evo-attachments-{}-{}", euid(), "a".repeat(64)),
        ".trash-marked".into(),
    ] {
        let path = temp.path().join(name);
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Format::new(Kind::Standalone, None)
            .write(open(&path, FLAGS, Mode::empty()).unwrap())
            .unwrap();
        modified(&path.join(MARKER), old());
    }
    collect(temp.path(), now());
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 10);
}
#[test]
fn orphan_scratch_marker_validation_fails_closed_and_does_not_starve_valid_candidates() {
    for bad in [
        "missing",
        "corrupt",
        "version",
        "kind",
        "public-marker",
        "public-root",
        "hardlink",
        "symlink",
        "oversize",
        "owner",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let path = fixture(temp.path(), Kind::Ephemeral, None);
        let marker = path.join(MARKER);
        match bad {
            "missing" => fs::remove_file(&marker).unwrap(),
            "corrupt" => fs::write(&marker, b"broken").unwrap(),
            "version" => {
                fs::write(&marker, br#"{"version":2,"kind":"ephemeral","owner":null}"#).unwrap()
            }
            "kind" => fs::write(
                &marker,
                br#"{"version":1,"kind":"standalone","owner":null}"#,
            )
            .unwrap(),
            "public-marker" => {
                fs::set_permissions(&marker, fs::Permissions::from_mode(0o644)).unwrap()
            }
            "public-root" => fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap(),
            "hardlink" => fs::hard_link(&marker, temp.path().join("alias")).unwrap(),
            "symlink" => {
                fs::rename(&marker, temp.path().join("original")).unwrap();
                symlink(temp.path().join("original"), &marker).unwrap();
            }
            "oversize" => fs::write(&marker, vec![b' '; managed::LIMIT as usize + 1]).unwrap(),
            "owner" => {
                fs::write(&marker, br#"{"version":1,"kind":"ephemeral","owner":[47]}"#).unwrap()
            }
            _ => unreachable!(),
        }
        if bad != "missing" && bad != "symlink" {
            modified(&marker, old());
        }
        let valid = fixture(temp.path(), Kind::Standalone, None);
        collect(temp.path(), now());
        assert!(path.join("payload").exists(), "{bad}");
        assert!(!valid.exists(), "{bad}");
    }
}
#[test]
fn orphan_scratch_marker_round_trips_a_long_non_utf8_owner_within_its_bound() {
    use std::os::unix::ffi::OsStringExt;
    let temp = tempfile::tempdir().unwrap();
    let owner = PathBuf::from(std::ffi::OsString::from_vec([b'/', 0xff].repeat(2047)));
    Format::new(Kind::Fixed, Some(&owner))
        .write(open(temp.path(), FLAGS, Mode::empty()).unwrap())
        .unwrap();
    let encoded = fs::read(temp.path().join(MARKER)).unwrap();
    assert!(encoded.len() > 8192);
    assert!(encoded.len() as u64 <= managed::LIMIT);
    let decoded: Format = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(serde_json::to_vec(&decoded).unwrap(), encoded);
}
#[test]
fn orphan_scratch_only_strictly_older_markers_expire() {
    let temp = tempfile::tempdir().unwrap();
    let path = fixture(temp.path(), Kind::Standalone, None);
    for at in [
        old() - Duration::from_secs(1),
        old(),
        old() + TTL - Duration::from_nanos(1),
        old() + TTL,
    ] {
        collect(temp.path(), at);
        assert!(path.join("payload").exists());
    }
    collect(temp.path(), now());
    assert!(!path.exists());
}
#[test]
fn orphan_scratch_fixed_requires_missing_owner_matching_digest_and_collision_marker() {
    for condition in [
        "exists",
        "lookup-error",
        "digest",
        "collision",
        "non-utf8-missing",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let owner = if condition == "non-utf8-missing" {
            use std::os::unix::ffi::OsStringExt;
            temp.path()
                .join(std::ffi::OsString::from_vec(b"owner-\xff".to_vec()))
        } else if condition == "lookup-error" {
            fs::write(temp.path().join("file"), "not a directory").unwrap();
            temp.path().join("file/owner")
        } else {
            temp.path().join("owner")
        };
        if condition == "exists" {
            fs::create_dir(&owner).unwrap();
        }
        let path = fixture(temp.path(), Kind::Fixed, Some(&owner));
        if condition == "collision" {
            fs::write(path.join(IDENTITY_MARKER), "different").unwrap();
        }
        let path = if condition == "digest" {
            let different = temp.path().join(format!("evo-{}-00000000", euid()));
            fs::rename(&path, &different).unwrap();
            different
        } else {
            path
        };
        collect(temp.path(), now());
        assert_eq!(
            path.exists(),
            condition != "non-utf8-missing",
            "{condition}"
        );
    }
}
#[test]
fn orphan_scratch_shared_lease_protects_root_and_exclusive_collection_never_blocks_users() {
    let temp = tempfile::tempdir().unwrap();
    let path = fixture(temp.path(), Kind::Standalone, None);
    let first = Lease::acquire(&path).unwrap();
    let second = Lease::acquire(&path).unwrap();
    collect(temp.path(), now());
    assert!(path.exists());
    drop(first);
    collect(temp.path(), now());
    assert!(path.exists());
    drop(second);
    let parent = open(temp.path(), FLAGS, Mode::empty()).unwrap();
    let name = CString::new(path.file_name().unwrap().as_bytes()).unwrap();
    let collector = Candidate::open(&parent, &name, now()).unwrap().unwrap();
    assert!(Lease::acquire(&path).is_err());
    drop(collector);
    collect(temp.path(), now());
    assert!(!path.exists());
}
#[test]
fn orphan_scratch_root_marker_and_symlink_replacements_are_not_deleted() {
    for replaced in ["root", "marker", "symlink"] {
        let temp = tempfile::tempdir().unwrap();
        let path = fixture(temp.path(), Kind::Standalone, None);
        let parent = open(temp.path(), FLAGS, Mode::empty()).unwrap();
        let name = CString::new(path.file_name().unwrap().as_bytes()).unwrap();
        let candidate = Candidate::open(&parent, &name, now()).unwrap().unwrap();
        if replaced == "marker" {
            fs::rename(path.join(MARKER), path.join(".old-marker")).unwrap();
            Format::new(Kind::Standalone, None)
                .write(&candidate.fd)
                .unwrap();
            modified(&path.join(MARKER), old());
        } else {
            let aside = temp.path().join("aside");
            fs::rename(&path, &aside).unwrap();
            if replaced == "symlink" {
                symlink(&aside, &path).unwrap();
            } else {
                fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
                fs::write(path.join("keep"), "keep").unwrap();
            }
        }
        assert!(
            remove_tree_managed(
                &parent,
                &name,
                Some(candidate.inode()),
                &mut pace(&Shared::default()),
                Some(&candidate)
            )
            .is_err()
        );
        assert!(path.exists());
        if replaced == "marker" {
            assert!(path.join("payload").exists());
        }
    }
}
#[test]
fn orphan_scratch_foreign_child_is_retained_and_marker_survives_incomplete_deletion() {
    // Inject fstat's foreign ownership at a specific inode; no chown privilege needed.
    for directory in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let path = fixture(temp.path(), Kind::Standalone, None);
        let child = path.join("foreign");
        if directory {
            fs::create_dir(&child).unwrap();
            fs::write(child.join("keep"), "keep").unwrap();
        } else {
            fs::write(&child, "keep").unwrap();
        }
        let s = statat(rustix::fs::CWD, &child, AtFlags::SYMLINK_NOFOLLOW).unwrap();
        let parent = open(temp.path(), FLAGS, Mode::empty()).unwrap();
        let name = CString::new(path.file_name().unwrap().as_bytes()).unwrap();
        let candidate = Candidate::open(&parent, &name, now()).unwrap().unwrap();
        let shared = Shared::default();
        let mut pace = pace(&shared);
        pace.foreign_inode = Some(identity(&s));
        assert!(
            remove_tree_managed(
                &parent,
                &name,
                Some(candidate.inode()),
                &mut pace,
                Some(&candidate)
            )
            .is_err()
        );
        assert!(child.exists());
        assert!(path.join(MARKER).exists());
        if directory {
            assert!(child.join("keep").exists());
        }
    }
}
#[test]
fn orphan_scratch_fixed_owner_recreated_after_inspection_is_retained() {
    let temp = tempfile::tempdir().unwrap();
    let owner = temp.path().join("owner");
    let path = fixture(temp.path(), Kind::Fixed, Some(&owner));
    let parent = open(temp.path(), FLAGS, Mode::empty()).unwrap();
    let name = CString::new(path.file_name().unwrap().as_bytes()).unwrap();
    let candidate = Candidate::open(&parent, &name, now()).unwrap().unwrap();
    fs::create_dir(&owner).unwrap();
    assert!(
        remove_tree_managed(
            &parent,
            &name,
            Some(candidate.inode()),
            &mut pace(&Shared::default()),
            Some(&candidate)
        )
        .is_err()
    );
    assert!(path.join("payload").exists());
    assert!(path.join(MARKER).exists());
}
#[test]
fn orphan_scratch_stop_and_resume_retain_marker_and_owner_until_completion() {
    let temp = tempfile::tempdir().unwrap();
    let owner = temp.path().join("missing");
    let path = fixture(temp.path(), Kind::Fixed, Some(&owner));
    let shared = Shared::default();
    let step = || {
        // Enumeration also has entry boundaries; stop only after a real unlink.
        if !path.join("payload").exists() {
            lock(&shared.work).stop = true;
        }
    };
    let mut paced = pace(&shared);
    paced.step = Some(&step);
    assert_eq!(
        scan_orphans(temp.path(), now(), &mut paced, &mut HashSet::new()).unwrap(),
        Outcome::Stopped
    );
    assert!(
        !path.join("payload").exists(),
        "interruption was after a real unlink"
    );
    assert!(path.join(MARKER).exists());
    assert!(path.join(IDENTITY_MARKER).exists());
    lock(&shared.work).stop = false;
    collect(temp.path(), now());
    assert!(!path.exists());
}
#[test]
fn orphan_scratch_worker_queues_while_stopped_and_rescans_after_resume() {
    let temp = tempfile::tempdir().unwrap();
    let path = fixture(temp.path(), Kind::Standalone, None);
    let (tx, rx) = std::sync::mpsc::channel();
    let mut service = CleanupService::new(Duration::ZERO);
    service.events = Some(tx);
    service.stop().unwrap();
    service.request_orphans(temp.path(), now()).unwrap();
    assert!(path.exists());
    service.resume().unwrap();
    while !matches!(rx.recv().unwrap(), TestEvent::Pass) {}
    service.stop().unwrap();
    assert!(!path.exists());
}
#[test]
fn orphan_scratch_fixed_marker_is_added_to_new_and_existing_roots_and_hidden_from_normal_sweeps() {
    let temp = tempfile::tempdir().unwrap();
    for existing in [true, false] {
        let parent = temp.path().join(if existing { "existing" } else { "new" });
        if existing {
            // Model a valid old root independently of the runner's umask.
            fs::DirBuilder::new().mode(0o700).create(&parent).unwrap();
            fs::write(parent.join(IDENTITY_MARKER), "full-digest").unwrap();
            fs::set_permissions(
                parent.join(IDENTITY_MARKER),
                fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        let mut root = ScratchRoot::at(parent.clone()).identified("full-digest");
        root.managed = Some(Format::new(Kind::Fixed, Some(&temp.path().join("owner"))));
        root.prepare("thread").unwrap();
        root.prepare("again").unwrap();
        for name in root.names().unwrap() {
            root.remove_bounded(&name, usize::MAX).unwrap();
        }
        assert!(parent.join(MARKER).exists(), "existing={existing}");
        assert!(parent.join(IDENTITY_MARKER).exists());
        let marker = fs::metadata(parent.join(MARKER)).unwrap();
        assert_eq!(marker.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::os::unix::fs::MetadataExt::nlink(&marker), 1);
        let mut entries: Vec<_> = fs::read_dir(&parent)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        entries.sort();
        assert_eq!(entries, [MARKER, IDENTITY_MARKER], "no staged marker left");
    }
    let chosen = ScratchRoot::at(temp.path().join("chosen"));
    chosen.prepare("thread").unwrap();
    assert!(!chosen.parent().join(MARKER).exists());
}
#[test]
fn orphan_scratch_uid_checks_and_cached_lease_replacement_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let path = fixture(temp.path(), Kind::Standalone, None);
    let mut s = fstat(open(&path, FLAGS, Mode::empty()).unwrap()).unwrap();
    assert!(managed::private(&s));
    s.st_uid = euid() + 1;
    assert!(!managed::private(&s));
    let lease = Lease::acquire(&path).unwrap();
    fs::rename(&path, temp.path().join("old")).unwrap();
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    assert!(lease.validate(&path).is_err());
}

#[test]
fn orphan_scratch_marked_name_uid_mismatch_and_top_level_symlink_are_retained() {
    for linked in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let path = fixture(temp.path(), Kind::Ephemeral, None);
        let wrong = temp.path().join(format!("evo-{}-a1B2c3", euid() + 1));
        fs::rename(&path, &wrong).unwrap();
        if linked {
            symlink(&wrong, &path).unwrap();
        }
        collect(temp.path(), now());
        assert!(wrong.join("payload").exists());
        if linked {
            assert!(path.symlink_metadata().unwrap().is_symlink());
        }
    }
}
#[test]
fn orphan_scratch_marker_replaced_during_unlink_keeps_root_discoverable() {
    let temp = tempfile::tempdir().unwrap();
    let path = fixture(temp.path(), Kind::Standalone, None);
    let parent = open(temp.path(), FLAGS, Mode::empty()).unwrap();
    let name = CString::new(path.file_name().unwrap().as_bytes()).unwrap();
    let candidate = Candidate::open(&parent, &name, now()).unwrap().unwrap();
    let shared = Shared::default();
    let replaced = std::sync::atomic::AtomicBool::new(false);
    let step = || {
        if !path.join("payload").exists()
            && !replaced.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            fs::remove_file(path.join(MARKER)).unwrap();
            Format::new(Kind::Standalone, None)
                .write(&candidate.fd)
                .unwrap();
        }
    };
    let mut paced = pace(&shared);
    paced.step = Some(&step);
    assert!(
        remove_tree_managed(
            &parent,
            &name,
            Some(candidate.inode()),
            &mut paced,
            Some(&candidate)
        )
        .is_err()
    );
    assert!(replaced.load(std::sync::atomic::Ordering::SeqCst));
    assert!(path.join(MARKER).exists());
}

fn identified_legacy(base: &Path, owner: &Path) -> (String, ScratchRoot) {
    let digest = owner_digest(owner);
    let legacy =
        ScratchRoot::at(base.join(format!("evo-{}-{}", euid(), &digest[..8]))).identified(&digest);
    (digest, legacy)
}

// Given: an identity-only fixed root made before markers existed / When: its owner prepares
// it again / Then: it is adopted, kept while in use or while the owner exists, and
// collected only after both are gone
#[test]
fn orphan_scratch_existing_unmarked_fixed_root_is_adopted_and_then_collected() {
    let temp = tempfile::tempdir().unwrap();
    let owner = temp.path().join("owner");
    let (digest, legacy) = identified_legacy(temp.path(), &owner);
    let parent = legacy.parent().to_owned();
    legacy.prepare("thread").unwrap();
    drop(legacy);
    assert!(!parent.join(MARKER).exists());
    modified(&parent.join(IDENTITY_MARKER), old());
    collect(temp.path(), now());
    assert!(parent.exists(), "an unmarked root is never collected");

    let root = ScratchRoot::fixed_for_owner_in(temp.path(), &digest[..8], &digest, &owner).unwrap();
    assert_eq!(root.parent(), parent);
    let dir = root.prepare("thread").unwrap();
    fs::write(dir.join("file"), "x").unwrap();
    assert!(parent.join(MARKER).is_file());
    modified(&parent.join(MARKER), old());
    collect(temp.path(), now());
    assert!(
        parent.join("thread/file").exists(),
        "a user holds the lease"
    );

    drop(root);
    fs::create_dir(&owner).unwrap();
    collect(temp.path(), now());
    assert!(
        parent.join("thread/file").exists(),
        "the owner still exists"
    );
    fs::remove_dir(&owner).unwrap();
    collect(temp.path(), now());
    assert!(!parent.exists());
}

// Given: unsafe parents or markers / When: preparing an owned fixed root / Then: nothing
// is written through a link or over an existing entry, and a non-private parent is refused
#[test]
fn orphan_scratch_adoption_refuses_unsafe_parents_and_keeps_existing_marker_entries() {
    let owner = Path::new("/nonexistent-owner");
    let digest = owner_digest(owner);
    let new_root =
        |base: &Path| ScratchRoot::fixed_for_owner_in(base, &digest[..8], &digest, owner).unwrap();
    let prepare_legacy = |base: &Path| {
        let (_, legacy) = identified_legacy(base, owner);
        legacy.prepare("thread").unwrap();
        legacy.parent().to_owned()
    };

    let temp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let parent = prepare_legacy(temp.path());
    symlink(outside.path().join("target"), parent.join(MARKER)).unwrap();
    new_root(temp.path()).prepare("thread").unwrap();
    assert!(parent.join(MARKER).symlink_metadata().unwrap().is_symlink());
    assert!(!outside.path().join("target").exists());
    modified(&parent.join(IDENTITY_MARKER), old());
    collect(temp.path(), now());
    assert!(parent.exists(), "a linked marker is never trusted");

    let temp = tempfile::tempdir().unwrap();
    let parent = prepare_legacy(temp.path());
    fs::write(parent.join(MARKER), "junk").unwrap();
    new_root(temp.path()).prepare("thread").unwrap();
    assert_eq!(fs::read(parent.join(MARKER)).unwrap(), b"junk");

    let temp = tempfile::tempdir().unwrap();
    let parent = prepare_legacy(temp.path());
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(new_root(temp.path()).prepare("thread").is_err());
    assert!(!parent.join(MARKER).exists());

    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real");
    fs::DirBuilder::new().mode(0o700).create(&real).unwrap();
    let parent = temp.path().join(format!("evo-{}-{}", euid(), &digest[..8]));
    symlink(&real, &parent).unwrap();
    assert!(new_root(temp.path()).prepare("thread").is_err());
    assert!(!real.join(MARKER).exists());
}

// Given: several processes preparing the same unmarked root / When: they race / Then: one
// publishes the marker and every other sees it, never a partial one
#[test]
fn orphan_scratch_concurrent_adoption_publishes_the_marker_once() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("root");
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let fd = open(&dir, FLAGS, Mode::empty()).unwrap();
    let format = Format::new(Kind::Fixed, Some(&temp.path().join("owner")));
    let barrier = std::sync::Barrier::new(8);
    let wrote = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    format.ensure(&fd).unwrap()
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .filter(|wrote| *wrote)
            .count()
    });
    assert_eq!(wrote, 1);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
}

// Given: an attachments root named after its scope, made before markers existed / When:
// it is prepared / Then: it is marked, kept while the owner exists and collected with its
// contents after the owner is gone
#[test]
fn orphan_scratch_attachments_root_is_marked_and_collected_with_its_missing_owner() {
    use crate::attachments::AttachmentRoot;
    use rustix::fs::OFlags;
    let temp = tempfile::tempdir().unwrap();
    let owner = temp.path().join("owner");
    let root = AttachmentRoot::for_scope_in(temp.path(), &owner);
    let path = root.path().to_owned();
    let legacy = AttachmentRoot::at(path.clone());
    legacy.files("thread").unwrap();
    assert!(!path.join(MARKER).exists());

    let files = root.files("thread").unwrap();
    files
        .file("a.txt", OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)
        .unwrap();
    drop(root.lock_thread("thread").unwrap());
    assert!(path.join(MARKER).is_file());
    modified(&path.join(MARKER), old());
    let payload = files.path().join("a.txt");
    drop((files, root));

    fs::create_dir(&owner).unwrap();
    collect(temp.path(), now());
    assert!(payload.exists(), "the owner still exists");
    fs::remove_dir(&owner).unwrap();
    collect(temp.path(), now());
    assert!(!path.exists());
}

// Given: an expired attachments root whose owner is gone / When: a root value, a clone of
// it or a handle taken from it is alive / Then: the collector keeps everything until the
// last of them is dropped, including a lock file held by a user
#[test]
fn orphan_scratch_attachments_root_in_use_is_kept_until_every_user_is_gone() {
    use crate::attachments::AttachmentRoot;
    use rustix::fs::OFlags;
    let temp = tempfile::tempdir().unwrap();
    let owner = temp.path().join("owner");
    let root = AttachmentRoot::for_scope_in(temp.path(), &owner);
    let path = root.path().to_owned();
    let files = root.files("thread").unwrap();
    files
        .file("a.txt", OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)
        .unwrap();
    let lock = root.lock_thread("thread").unwrap();
    modified(&path.join(MARKER), old());
    let payload = files.path().join("a.txt");

    let clone = root.clone();
    drop(root);
    collect(temp.path(), now());
    assert!(payload.exists(), "a clone keeps the root");
    drop(clone);
    collect(temp.path(), now());
    assert!(payload.exists(), "a handle keeps the root");
    let child = files.directory("nested").unwrap();
    drop(files);
    collect(temp.path(), now());
    assert!(payload.exists(), "a child handle keeps the root");
    drop(child);
    collect(temp.path(), now());
    assert!(payload.exists(), "a held lock keeps the root");
    drop(lock);
    collect(temp.path(), now());
    assert!(!path.exists(), "an unused root is collected");
}

// Given: an expired attachments root being deleted / When: its owner reappears while a
// thread directory is half removed / Then: the walk stops before the next unlink and the
// rest of that directory stays in place
#[test]
fn orphan_scratch_owner_returning_mid_walk_stops_the_deletion() {
    let temp = tempfile::tempdir().unwrap();
    let owner = temp.path().join("owner");
    let path = fixture(temp.path(), Kind::Attachments, Some(&owner));
    let thread = path.join("t.a");
    fs::create_dir(&thread).unwrap();
    for name in ["f1", "f2", "f3", "f4"] {
        fs::write(thread.join(name), "attachment").unwrap();
    }
    let parent = open(temp.path(), FLAGS, Mode::empty()).unwrap();
    let name = CString::new(path.file_name().unwrap().as_bytes()).unwrap();
    let candidate = Candidate::open(&parent, &name, now()).unwrap().unwrap();
    let shared = Shared::default();
    let files_left = || fs::read_dir(&thread).map_or(0, Iterator::count);
    let step = || {
        if files_left() < 4 && !owner.exists() {
            fs::create_dir(&owner).unwrap();
        }
    };
    let mut paced = pace(&shared);
    paced.step = Some(&step);
    assert!(
        remove_tree_managed(
            &parent,
            &name,
            Some(candidate.inode()),
            &mut paced,
            Some(&candidate)
        )
        .is_err()
    );
    assert!(owner.exists());
    assert_eq!(
        files_left(),
        3,
        "only the entry before the owner returned is gone"
    );
    assert!(path.join(MARKER).exists());
}

// Given: an owner that comes back at any single destructive step of a collection / When: the
// walk reaches that step / Then: the step and every later one are not taken, whichever kind
// of step it is (a file, a directory, the marker, the root itself)
#[test]
fn orphan_scratch_owner_returning_before_any_single_step_stops_every_later_deletion() {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    fn tree(path: &Path, out: &mut Vec<PathBuf>) {
        out.push(path.to_owned());
        if path.is_dir() {
            let mut children: Vec<_> = fs::read_dir(path)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            children.sort();
            for child in children {
                tree(&child, out);
            }
        }
    }
    let mut steps = 0;
    for kind in [Kind::Attachments, Kind::Fixed] {
        let mut revive_at = 1;
        loop {
            let temp = tempfile::tempdir().unwrap();
            let owner = temp.path().join("owner");
            let path = fixture(temp.path(), kind, Some(&owner));
            let thread = path.join("t.a");
            fs::create_dir_all(thread.join("sub")).unwrap();
            for file in ["f1", "sub/f2"] {
                fs::write(thread.join(file), "attachment").unwrap();
            }
            fs::write(path.join("top-level-file"), "x").unwrap();
            let parent = open(temp.path(), FLAGS, Mode::empty()).unwrap();
            let name = CString::new(path.file_name().unwrap().as_bytes()).unwrap();
            let candidate = Candidate::open(&parent, &name, now()).unwrap().unwrap();
            let shared = Shared::default();
            let calls = AtomicUsize::new(0);
            let frozen: Mutex<Option<Vec<PathBuf>>> = Mutex::new(None);
            let hook = |_: Level, _: Op| {
                if calls.fetch_add(1, Ordering::SeqCst) + 1 == revive_at {
                    fs::create_dir(&owner).unwrap();
                    let mut now = Vec::new();
                    tree(&path, &mut now);
                    *frozen.lock().unwrap() = Some(now);
                }
            };
            let mut paced = pace(&shared);
            paced.guard_step = Some(&hook);
            let result = remove_tree_managed(
                &parent,
                &name,
                Some(candidate.inode()),
                &mut paced,
                Some(&candidate),
            );
            let Some(before) = frozen.lock().unwrap().take() else {
                assert_eq!(result.unwrap(), Outcome::Complete);
                steps = steps.max(revive_at - 1);
                break;
            };
            assert!(result.is_err(), "step {revive_at} must stop the walk");
            let mut after = Vec::new();
            tree(&path, &mut after);
            assert_eq!(
                before, after,
                "nothing is removed once the owner is back (step {revive_at})"
            );
            revive_at += 1;
        }
    }
    assert!(steps >= 8, "every kind of step was exercised: {steps}");
}

// Given: attachments roots that are unsafe or not what their name claims / When: preparing
// or collecting / Then: nothing is marked through a link or loosened, and nothing is deleted
#[test]
fn orphan_scratch_attachments_unsafe_roots_are_refused_and_mismatched_names_retained() {
    use crate::attachments::AttachmentRoot;
    let owner = Path::new("/nonexistent-owner");

    let temp = tempfile::tempdir().unwrap();
    let root = AttachmentRoot::for_scope_in(temp.path(), owner);
    root.files("thread").unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(root.path().join(MARKER)).unwrap();
    assert!(root.files("thread").is_err());
    assert!(
        !root.path().join(MARKER).exists(),
        "a loose root is not adopted"
    );

    let temp = tempfile::tempdir().unwrap();
    let root = AttachmentRoot::for_scope_in(temp.path(), owner);
    let real = temp.path().join("real");
    fs::DirBuilder::new().mode(0o700).create(&real).unwrap();
    symlink(&real, root.path()).unwrap();
    assert!(root.files("thread").is_err());
    assert!(!real.join(MARKER).exists());

    let temp = tempfile::tempdir().unwrap();
    let root = AttachmentRoot::for_scope_in(temp.path(), owner);
    root.files("thread").unwrap();
    modified(&root.path().join(MARKER), old());
    let renamed = temp
        .path()
        .join(format!("evo-attachments-{}-{}", euid(), "b".repeat(64)));
    fs::rename(root.path(), &renamed).unwrap();
    collect(temp.path(), now());
    assert!(renamed.join(AttachmentRoot::thread_name("thread")).exists());
    assert!(
        renamed.join(MARKER).exists(),
        "the name must be the owner's digest"
    );
}

// Given: parents in different states / When: their owner prepares them, repeatedly and
// from fresh instances / Then: a parent created now, empty, or holding only hidden leftovers
// is initialized and marked; one holding visible entries without an identity marker is
// refused every time and never claimed, marked, changed or collected
#[test]
fn orphan_scratch_only_created_initialized_or_proven_parents_are_marked() {
    let owner = Path::new("/nonexistent-owner");
    let digest = owner_digest(owner);
    for (case, expect_marker) in [
        ("new", true),
        ("empty", true),
        ("hidden-leftover", true),
        ("legacy-content", false),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join(format!("evo-{}-{}", euid(), &digest[..8]));
        if case != "new" {
            fs::DirBuilder::new().mode(0o700).create(&parent).unwrap();
        }
        match case {
            "hidden-leftover" => fs::write(parent.join(".tmpAbC123"), "").unwrap(),
            "legacy-content" => {
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(parent.join("thread"))
                    .unwrap();
                fs::write(parent.join("thread/data"), "data").unwrap();
            }
            _ => {}
        }
        for round in 0..3 {
            let root =
                ScratchRoot::fixed_for_owner_in(temp.path(), &digest[..8], &digest, owner).unwrap();
            assert_eq!(
                root.prepare("thread").is_ok(),
                expect_marker,
                "{case} {round}"
            );
            assert_eq!(
                parent.join(MARKER).exists(),
                expect_marker,
                "{case} {round}"
            );
            assert_eq!(
                parent.join(IDENTITY_MARKER).exists(),
                expect_marker,
                "{case} {round}"
            );
            if !expect_marker {
                assert!(root.names().unwrap().is_empty(), "read as absent");
                assert!(!root.discard("thread").unwrap());
            }
        }
        if !expect_marker {
            assert_eq!(fs::read(parent.join("thread/data")).unwrap(), b"data");
            for age in [old(), UNIX_EPOCH] {
                modified(&parent, age);
                collect(temp.path(), now());
                assert!(
                    parent.join("thread/data").exists(),
                    "{case}: never collected"
                );
            }
        }
    }

    let temp = tempfile::tempdir().unwrap();
    for (scope, identity) in [("00000000", "different"), ("zzzzzzzz", digest.as_str())] {
        assert!(
            ScratchRoot::fixed_for_owner_in(temp.path(), scope, identity, owner).is_err(),
            "{scope}"
        );
    }
}

// Given: roots named for another uid but owned by this one, as another user's would be /
// When: preparing and collecting / Then: nothing is marked, adopted or deleted
#[test]
fn orphan_scratch_roots_of_another_uid_are_neither_marked_nor_collected() {
    use crate::{attachments::AttachmentRoot, scratch::as_euid};
    let other = euid() + 1;
    let owner = Path::new("/nonexistent-owner");
    let digest = owner_digest(owner);
    let private = |path: &Path| fs::DirBuilder::new().mode(0o700).create(path).unwrap();

    // Fixed root: the name carries `other`, the actual owner is the current uid.
    let temp = tempfile::tempdir().unwrap();
    as_euid(other, || {
        let root =
            ScratchRoot::fixed_for_owner_in(temp.path(), &digest[..8], &digest, owner).unwrap();
        let parent = root.parent().to_owned();
        private(&parent);
        assert!(
            root.prepare("thread").is_err(),
            "an existing empty root of another uid is refused"
        );
        assert_eq!(
            fs::read_dir(&parent).unwrap().count(),
            0,
            "and nothing is written into it"
        );
        fs::write(parent.join(IDENTITY_MARKER), &digest).unwrap();
        fs::set_permissions(
            parent.join(IDENTITY_MARKER),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        private(&parent.join("thread"));
        assert!(root.prepare("thread").is_err());
        assert!(
            !parent.join(MARKER).exists(),
            "a foreign root is not marked"
        );

        Format::new(Kind::Fixed, Some(owner))
            .write(open(&parent, FLAGS, Mode::empty()).unwrap())
            .unwrap();
        modified(&parent.join(MARKER), old());
        let base = open(temp.path(), FLAGS, Mode::empty()).unwrap();
        let name = CString::new(parent.file_name().unwrap().as_bytes()).unwrap();
        assert!(
            Candidate::open(&base, &name, now()).unwrap().is_none(),
            "the root's own uid check refuses it before its marker is considered"
        );
        collect(temp.path(), now());
        assert!(
            parent.join("thread").exists(),
            "a foreign root is not collected"
        );
        assert!(parent.join(MARKER).exists());
    });

    // Attachments root.
    let temp = tempfile::tempdir().unwrap();
    as_euid(other, || {
        let root = AttachmentRoot::for_scope_in(temp.path(), owner);
        private(root.path());
        assert!(root.files("thread").is_err());
        assert!(
            !root.path().join(MARKER).exists(),
            "a foreign root is not marked"
        );

        fs::remove_dir(root.path()).unwrap();
        let path = fixture(temp.path(), Kind::Attachments, Some(owner));
        private(&path.join("t.a"));
        modified(&path.join(MARKER), old());
        let base = open(temp.path(), FLAGS, Mode::empty()).unwrap();
        let name = CString::new(path.file_name().unwrap().as_bytes()).unwrap();
        assert!(
            Candidate::open(&base, &name, now()).unwrap().is_none(),
            "the root's own uid check refuses it before its marker is considered"
        );
        collect(temp.path(), now());
        assert!(path.join("t.a").exists(), "a foreign root is not collected");
    });
}
