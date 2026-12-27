//! T11: what is accepted as a project root, and its identity.

use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use super::fixture::{Project, assert_case_insensitive};
use crate::sync::{EnumerateError, Enumeration, Limits, RootError, enumerate};

fn run(root: impl AsRef<Path>) -> Result<Enumeration, EnumerateError> {
    enumerate(root.as_ref(), &Limits::PROVISIONAL, &AtomicBool::new(false))
}

fn refusal(root: impl AsRef<Path>) -> EnumerateError {
    run(root).unwrap_err()
}

fn inside_metadata(metadata: PathBuf) -> EnumerateError {
    EnumerateError::RootInsideGitMetadata {
        metadata: metadata.to_str().unwrap().to_owned(),
    }
}

#[test]
fn only_the_plain_absolute_path_of_a_directory_is_a_root() {
    let project = Project::new();
    project.write("d/f", "f");
    project.link("d", "link");
    let text = project.root.to_str().unwrap();
    let cases = [
        ("relative/path".to_owned(), RootError::NotAbsolute),
        (format!("{text}/."), RootError::NotPlain),
        (format!("{text}/./d"), RootError::NotPlain),
        (format!("{text}/d/.."), RootError::NotPlain),
        (format!("{text}//d"), RootError::NotPlain),
        (format!("{text}/d/"), RootError::NotPlain),
        (format!("{text}/link"), RootError::NotPlain),
        (format!("{text}/d/f"), RootError::NotPlain),
        (
            format!("{text}/missing"),
            RootError::Io(io::ErrorKind::NotFound),
        ),
        (format!("/{}", "a".repeat(4096)), RootError::TooLong),
    ];
    for (root, expected) in cases {
        assert_eq!(refusal(&root), EnumerateError::Root(expected), "{root}");
    }
    assert_eq!(
        refusal(Path::new(OsStr::from_bytes(b"/\xff"))),
        EnumerateError::Root(RootError::NotUtf8)
    );
}

#[test]
fn the_identity_is_the_path_and_the_directory_it_opened() {
    // Given
    let project = Project::new();
    let first = project.run().root;
    let metadata = std::fs::metadata(&project.root).unwrap();
    assert_eq!(first.key.as_str(), project.root.to_str().unwrap());
    assert_eq!((first.dev, first.ino), (metadata.dev(), metadata.ino()));
    // When: another directory takes the place of the root.
    std::fs::rename(&project.root, project.outer.join("moved")).unwrap();
    std::fs::create_dir(&project.root).unwrap();
    let second = project.run().root;
    // Then
    assert_eq!(second.key, first.key);
    assert_ne!(second.ino, first.ino);
}

#[test]
fn a_root_at_or_below_git_metadata_is_refused() {
    let project = Project::new();
    project.mkdir(".git/objects");

    for root in [".git", ".git/objects"] {
        assert_eq!(
            refusal(project.path(root)),
            inside_metadata(project.path(".git"))
        );
    }
}

#[test]
#[cfg_attr(
    not(target_vendor = "apple"),
    ignore = "needs a case-insensitive volume (APFS default)"
)]
fn a_root_below_git_metadata_under_another_case_is_refused() {
    let project = Project::new();
    assert_case_insensitive(&project.root);
    project.mkdir("repo/.git/objects");

    let error = refusal(project.path("repo/.Git/objects"));

    assert_eq!(error, inside_metadata(project.path("repo/.Git")));
}

#[test]
#[cfg_attr(target_vendor = "apple", ignore = "needs a case-sensitive volume")]
fn another_directory_named_like_git_metadata_can_hold_a_root() {
    let project = Project::new();
    project.mkdir(".git");
    project.write(".GIT/inner/f", "f");

    let found = run(project.path(".GIT/inner")).unwrap();

    assert_eq!(found.manifest.file_count(), 1);
}
