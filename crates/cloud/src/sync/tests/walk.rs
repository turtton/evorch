//! T2 to T6, T8 on real trees, T9, and changes while the walk runs.

use std::cell::Cell;
use std::fs::{File, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use super::fixture::{Project, count, listed, mkfifo, paths};
use crate::sync::unix::hook;
use crate::sync::{EnumerateError, ExcludeReason, Limits, enumerate};

#[test]
fn every_file_is_listed_with_its_size_mode_and_hash() {
    // Given
    let project = Project::new();
    project.write("b/run.sh", "#!/bin/sh\n");
    project.write("a.txt", "hello");
    project.write("empty", "");
    std::fs::set_permissions(project.path("b/run.sh"), Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(project.path("a.txt"), Permissions::from_mode(0o600)).unwrap();
    // When
    let found = project.run();
    // Then
    assert_eq!(paths(&found), ["a.txt", "b/run.sh", "empty"]);
    let entries = found.manifest.entries();
    let hash = |content: &[u8]| -> [u8; 32] { Sha256::digest(content).into() };
    assert_eq!(
        entries
            .iter()
            .map(|entry| (entry.size, entry.mode, entry.sha256))
            .collect::<Vec<_>>(),
        [
            (5, 0o644, hash(b"hello")),
            (10, 0o755, hash(b"#!/bin/sh\n")),
            (0, 0o644, hash(b"")),
        ]
    );
    assert_eq!(found.manifest.total_bytes(), 15);
    assert!(found.excluded.listed_complete);
    assert!(found.excluded.listed.is_empty());
    assert_eq!(found.repo, None);
}

#[test]
fn the_digest_follows_content_and_the_executable_bit_and_not_the_time() {
    // Given
    let project = Project::new();
    project.write("a/b", "one");
    project.write("a-c", "two");
    project.write(".gitignore", "skip\n");
    project.write("skip", "no");
    project.link("a-c", "link");
    let first = project.run();
    assert_eq!(paths(&first), [".gitignore", "a-c", "a/b"]);
    // When: the same tree again, then another time, another bit, other content.
    let again = project.run();
    let file = File::options()
        .write(true)
        .open(project.path("a/b"))
        .unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    let touched = project.run();
    std::fs::set_permissions(project.path("a/b"), Permissions::from_mode(0o755)).unwrap();
    let executable = project.run();
    project.write("a/b", "One");
    let changed = project.run();
    // Then
    assert_eq!(again.manifest, first.manifest);
    assert_eq!(again.excluded, first.excluded);
    assert_eq!(touched.manifest.digest(), first.manifest.digest());
    assert_ne!(executable.manifest.digest(), first.manifest.digest());
    assert_ne!(changed.manifest.digest(), executable.manifest.digest());
}

#[test]
fn git_entries_are_excluded_at_any_depth_and_not_entered() {
    // Given
    let project = Project::new();
    project.write(".git/config", "c");
    project.write("sub/deep/.git/HEAD", "h");
    std::fs::create_dir(project.outer.join("elsewhere")).unwrap();
    project.write("other/.git", "gitdir: ../../elsewhere\n");
    project.write("other/f", "f");
    project.write("sub/deep/f", "f");
    // When
    let found = project.run();
    // Then
    assert_eq!(paths(&found), ["other/f", "sub/deep/f"]);
    assert_eq!(
        listed(&found),
        [
            (".git", ExcludeReason::GitEntry, true),
            ("other/.git", ExcludeReason::GitEntry, false),
            ("sub/deep/.git", ExcludeReason::GitEntry, true),
        ]
    );
}

#[test]
fn every_symlink_is_excluded_without_being_followed() {
    // Given
    let project = Project::new();
    project.write("f", "f");
    project.write("real/inside", "i");
    std::fs::write(project.outer.join("outside"), "o").unwrap();
    project.link("f", "to-file");
    project.link("real", "to-dir");
    project.link("nowhere", "dangling");
    project.link(project.outer.join("outside"), "absolute");
    project.link("./f", "dotted");
    // When
    let found = project.run();
    // Then
    assert_eq!(paths(&found), ["f", "real/inside"]);
    let link = |path| (path, ExcludeReason::Symlink, false);
    assert_eq!(
        listed(&found),
        [
            link("absolute"),
            link("dangling"),
            link("dotted"),
            link("to-dir"),
            link("to-file"),
        ]
    );
    assert_eq!(count(&found, ExcludeReason::Symlink), 5);
}

#[test]
fn a_symlink_that_an_ignore_rule_matches_counts_as_a_symlink_only() {
    // Given
    let project = Project::new();
    project.write(".gitignore", "link*\n");
    project.write("f", "f");
    project.link("f", "link-a");
    // When
    let found = project.run();
    // Then
    assert_eq!(paths(&found), [".gitignore", "f"]);
    assert_eq!(count(&found, ExcludeReason::Symlink), 1);
    assert_eq!(count(&found, ExcludeReason::Ignored), 0);
    assert_eq!(listed(&found), [("link-a", ExcludeReason::Symlink, false)]);
}

#[test]
fn a_fifo_and_a_socket_are_special_and_do_not_stall() {
    // Given
    let project = Project::new();
    mkfifo(&project.path("q"));
    let _socket = UnixListener::bind(project.path("s")).unwrap();
    // When
    let found = project.run();
    // Then
    assert!(paths(&found).is_empty());
    assert_eq!(
        listed(&found),
        [
            ("q", ExcludeReason::Special, false),
            ("s", ExcludeReason::Special, false),
        ]
    );
}

#[test]
#[cfg_attr(
    target_vendor = "apple",
    ignore = "APFS refuses file names that are not UTF-8"
)]
fn names_that_are_not_utf8_are_unrepresentable() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    // Given
    let project = Project::new();
    project.write(OsStr::from_bytes(b"file\xff"), "f");
    project.write(
        std::path::Path::new(OsStr::from_bytes(b"dir\xfe")).join("inside"),
        "i",
    );
    // When
    let found = project.run();
    // Then
    assert!(paths(&found).is_empty());
    assert_eq!(
        listed(&found),
        [
            ("dir\\xfe", ExcludeReason::Unrepresentable, true),
            ("file\\xff", ExcludeReason::Unrepresentable, false),
        ]
    );
}

#[test]
#[cfg_attr(
    target_vendor = "apple",
    ignore = "APFS refuses file names that are not UTF-8"
)]
fn a_symlink_whose_name_is_not_utf8_counts_as_a_symlink_only() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let project = Project::new();
    project.write("f", "f");
    project.link("f", OsStr::from_bytes(b"link\xff"));

    let found = project.run();

    assert_eq!(paths(&found), ["f"]);
    assert_eq!(count(&found, ExcludeReason::Symlink), 1);
    assert_eq!(count(&found, ExcludeReason::Unrepresentable), 0);
}

#[test]
fn a_directory_below_which_nothing_is_sent_is_an_empty_directory() {
    // Given
    let project = Project::new();
    project.mkdir("bare/nested");
    project.write("hidden/.gitignore", "*\n");
    project.write("hidden/f", "f");
    project.mkdir("links");
    project.link("../kept/f", "links/l");
    project.write("kept/f", "f");
    // When
    let found = project.run();
    // Then
    assert_eq!(paths(&found), ["kept/f"]);
    let empty: Vec<_> = listed(&found)
        .into_iter()
        .filter(|(_, reason, _)| *reason == ExcludeReason::EmptyDirectory)
        .map(|(path, ..)| path)
        .collect();
    assert_eq!(empty, ["bare", "bare/nested", "hidden", "links"]);
}

#[test]
fn a_cancelled_enumeration_is_refused() {
    let project = Project::new();
    project.write("f", "f");

    let result = enumerate(&project.root, &Limits::PROVISIONAL, &AtomicBool::new(true));

    assert_eq!(result.unwrap_err(), EnumerateError::Cancelled);
}

#[test]
fn a_cancel_is_seen_in_the_middle_of_a_large_file() {
    // Given: a cancel that arrives with the first read of a 3 MiB file.
    let project = Project::new();
    project.write("big", vec![7; 3 * 1024 * 1024]);
    let cancel = Arc::new(AtomicBool::new(false));
    let reads = Rc::new(Cell::new(0));
    let (flag, counted) = (cancel.clone(), reads.clone());
    hook::with(|hooks| {
        hooks.on_chunk = Some(Box::new(move || {
            flag.store(true, Ordering::Relaxed);
            counted.set(counted.get() + 1);
        }));
    });
    // When
    let result = enumerate(&project.root, &Limits::PROVISIONAL, &cancel);
    // Then: the walk stopped after the first MiB, not at the end of the file.
    assert_eq!(result.unwrap_err(), EnumerateError::Cancelled);
    assert!(reads.get() < 32, "{} reads", reads.get());
}

#[test]
fn a_read_fault_refuses_the_enumeration() {
    let project = Project::new();
    project.write("d/f", "f");
    hook::with(|hooks| hooks.fail_read = Some("d/f".to_owned()));

    let error = project.error();

    assert_eq!(
        error,
        EnumerateError::Unreadable {
            path: "d/f".to_owned(),
            kind: io::ErrorKind::Other,
        }
    );
}

#[test]
fn a_file_replaced_after_it_was_judged_refuses_the_enumeration() {
    type Replace = fn(&std::path::Path);
    let replacements: [Replace; 3] = [
        |path| std::os::unix::fs::symlink("/etc/passwd", path).unwrap(),
        mkfifo,
        |path| std::fs::create_dir(path).unwrap(),
    ];
    for replace in replacements {
        // Given
        let project = Project::new();
        project.write("f", "f");
        let path = project.path("f");
        hook::with(|hooks| {
            hooks.before_open = Some((
                "f".to_owned(),
                Box::new(move || {
                    std::fs::remove_file(&path).unwrap();
                    replace(&path);
                }),
            ));
        });
        // When
        let error = project.error();
        // Then
        assert_eq!(
            error,
            EnumerateError::ChangedDuringWalk {
                path: "f".to_owned()
            }
        );
    }
}

#[test]
fn a_file_removed_after_it_was_judged_is_left_out() {
    // Given
    let project = Project::new();
    project.write("f", "f");
    project.write("g", "g");
    let path = project.path("f");
    hook::with(|hooks| {
        hooks.before_open = Some((
            "f".to_owned(),
            Box::new(move || std::fs::remove_file(path).unwrap()),
        ));
    });
    // When
    let found = project.run();
    // Then
    assert_eq!(paths(&found), ["g"]);
}
