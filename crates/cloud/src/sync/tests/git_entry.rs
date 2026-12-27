//! T13 (c1-1), (c1-5) and (c1-6): which names are the `.git` entry. The same identity rule
//! decides on both kinds of volume; each test needs the kind that makes its case.

use sha2::{Digest, Sha256};

use super::fixture::{Project, assert_case_insensitive, listed, paths};
use crate::sync::ExcludeReason;

#[test]
#[cfg_attr(
    not(target_vendor = "apple"),
    ignore = "needs a case-insensitive volume (APFS default)"
)]
fn git_metadata_stored_under_another_case_is_not_sent() {
    // Given: the repository directory itself is spelled `.GIT`.
    let project = Project::new();
    assert_case_insensitive(&project.root);
    project.write(".GIT/config", "METADATAMARKER");
    project.write("f", "f");
    // When
    let found = project.run();
    // Then
    assert_eq!(paths(&found), ["f"]);
    assert_eq!(listed(&found), [(".GIT", ExcludeReason::GitEntry, true)]);
    let marker: [u8; 32] = Sha256::digest(b"METADATAMARKER").into();
    assert!(
        found
            .manifest
            .entries()
            .iter()
            .all(|entry| entry.sha256 != marker)
    );
}

#[test]
#[cfg_attr(target_vendor = "apple", ignore = "needs a case-sensitive volume")]
fn another_name_of_the_git_file_is_the_git_entry() {
    // Given: `.GIT` is the same file as `.git`, as a case-insensitive volume would show it.
    let project = Project::new();
    std::fs::create_dir(project.outer.join("elsewhere")).unwrap();
    project.write("sub/.git", "gitdir: ../../elsewhere\n");
    project.write("sub/f", "f");
    std::fs::hard_link(project.path("sub/.git"), project.path("sub/.GIT")).unwrap();
    // When
    let found = project.run();
    // Then
    assert_eq!(paths(&found), ["sub/f"]);
    assert_eq!(
        listed(&found),
        [
            ("sub/.GIT", ExcludeReason::GitEntry, false),
            ("sub/.git", ExcludeReason::GitEntry, false),
        ]
    );
}

#[test]
#[cfg_attr(target_vendor = "apple", ignore = "needs a case-sensitive volume")]
fn another_file_named_like_the_git_entry_is_sent() {
    let project = Project::new();
    project.write(".git/config", "metadata");
    project.write(".GIT/config", "project file");

    let found = project.run();

    assert_eq!(paths(&found), [".GIT/config"]);
    assert_eq!(listed(&found), [(".git", ExcludeReason::GitEntry, true)]);
}
