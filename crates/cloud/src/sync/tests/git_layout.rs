//! T13 and the refusal cases of T5: which git layouts are accepted, which refuse the project,
//! and that an excluded directory is still searched for `.git` entries.
//!
//! The git layouts are written by hand, as git itself is never run. Every file of git metadata
//! holds [`METADATA`], which no accepted manifest may contain.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use sha2::{Digest, Sha256};

use super::fixture::{Project, count, listed, mkfifo, paths, run_at};
use crate::sync::unix::hook;
use crate::sync::{
    EnumerateError, Enumeration, ExcludeReason, LimitKind, Limits, MarkerProblem, enumerate,
};

const METADATA: &str = "METADATAMARKER";

fn metadata_stays_out(found: &Enumeration) {
    let marker: [u8; 32] = Sha256::digest(METADATA).into();
    for entry in found.manifest.entries() {
        let path = entry.path.as_str();
        assert!(!path.split('/').any(|name| name == ".git"), "{path}");
        assert_ne!(entry.sha256, marker, "{path}");
    }
}

fn accepted(root: impl AsRef<Path>) -> Enumeration {
    let found = run_at(root).unwrap();
    metadata_stays_out(&found);
    found
}

fn marker(marker: &str, problem: MarkerProblem) -> EnumerateError {
    EnumerateError::GitMarker {
        marker: marker.to_owned(),
        problem,
    }
}

fn inside_project(entry: &str) -> EnumerateError {
    marker(entry, MarkerProblem::MetadataInsideProject)
}

fn inside_metadata(path: &Path) -> EnumerateError {
    EnumerateError::RootInsideGitMetadata {
        metadata: path.to_str().unwrap().to_owned(),
    }
}

#[test]
fn an_ordinary_repository_and_a_directory_of_it_are_accepted() {
    let project = Project::new();
    project.write(".git/config", METADATA);
    project.write("src/f", "f");

    assert_eq!(paths(&accepted(&project.root)), ["src/f"]);
    assert_eq!(paths(&accepted(project.path("src"))), ["f"]);
}

#[test]
fn a_linked_worktree_inside_the_project_is_accepted() {
    for ignored in [false, true] {
        // Given: `.worktrees/x` is a worktree of the repository at the root.
        let project = Project::new();
        project.write(".git/config", METADATA);
        project.write(".git/worktrees/x/commondir", "../..\n");
        project.write(
            ".worktrees/x/.git",
            format!("gitdir: {}/.git/worktrees/x\n", project.root.display()),
        );
        project.write(".worktrees/x/f", "f");
        if ignored {
            project.write(".gitignore", ".worktrees/\n");
        }
        // When / Then
        let expected = if ignored {
            [".gitignore"]
        } else {
            [".worktrees/x/f"]
        };
        assert_eq!(paths(&accepted(&project.root)), expected);
        assert_eq!(paths(&accepted(project.path(".worktrees/x"))), ["f"]);
    }
}

#[test]
fn a_linked_worktree_outside_its_repository_is_accepted() {
    let project = Project::new();
    let own = project.outer.join("main/.git/worktrees/p");
    std::fs::create_dir_all(&own).unwrap();
    std::fs::write(own.join("commondir"), "../..\r\n").unwrap();
    project.write(".git", format!("gitdir: {}\r\n", own.display()));
    project.write("f", "f");

    assert_eq!(paths(&accepted(&project.root)), ["f"]);
}

#[test]
fn nested_submodules_are_accepted_from_the_top_and_from_within() {
    let project = Project::new();
    project.write(".git/config", METADATA);
    project.write(".git/modules/s/config", METADATA);
    project.write(".git/modules/s/modules/t/config", METADATA);
    project.write("s/.git", "gitdir: ../.git/modules/s\n");
    project.write("s/f", "f");
    project.write("s/t/.git", "gitdir: ../../.git/modules/s/modules/t\n");
    project.write("s/t/f", "f");

    assert_eq!(paths(&accepted(&project.root)), ["s/f", "s/t/f"]);
    assert_eq!(paths(&accepted(project.path("s"))), ["f", "t/f"]);
}

#[test]
fn a_git_entry_that_is_a_link_refuses_the_project() {
    // At the root.
    let project = Project::new();
    project.write("metadata/config", METADATA);
    project.link("metadata", ".git");
    assert_eq!(
        project.error(),
        marker(".git", MarkerProblem::SymlinkMarker)
    );
    // Above the root, named by its whole path.
    project.mkdir("sub");
    assert_eq!(
        run_at(project.path("sub")).unwrap_err(),
        marker(
            project.path(".git").to_str().unwrap(),
            MarkerProblem::SymlinkMarker
        )
    );
    // Nested.
    let nested = Project::new();
    nested.write("metadata/config", METADATA);
    nested.mkdir("nested");
    nested.link("../metadata", "nested/.git");
    assert_eq!(
        nested.error(),
        marker("nested/.git", MarkerProblem::SymlinkMarker)
    );
}

#[test]
fn a_git_directory_inside_the_project_refuses_it_even_when_ignored() {
    for ignored in [false, true] {
        let project = Project::new();
        project.write("metadata/config", METADATA);
        project.write(".git", "gitdir: ./metadata\n");
        if ignored {
            project.write(".gitignore", "metadata/\n");
        }

        assert_eq!(project.error(), inside_project(".git"), "{ignored}");
    }
    // Reached through a link that lies outside the project.
    let linked = Project::new();
    linked.write("metadata/config", METADATA);
    std::os::unix::fs::symlink(linked.path("metadata"), linked.outer.join("elsewhere")).unwrap();
    linked.write(".git", "gitdir: ../elsewhere\n");
    assert_eq!(linked.error(), inside_project(".git"));
}

#[test]
fn a_common_directory_inside_the_project_refuses_it() {
    // Of a gitfile whose git directory is below `.git`.
    let gitfile = Project::new();
    gitfile.write(".git/modules/s/commondir", "../../../shared\n");
    gitfile.write("shared/config", METADATA);
    gitfile.write("s/.git", "gitdir: ../.git/modules/s\n");
    assert_eq!(gitfile.error(), inside_project("s/.git"));
    // Of a `.git` directory.
    let directory = Project::new();
    directory.write("nested/.git/commondir", "../../shared\n");
    directory.write("shared/config", METADATA);
    assert_eq!(directory.error(), inside_project("nested/.git"));
    // Of the `.git` directory of the root itself.
    let root = Project::new();
    root.write(".git/commondir", "../shared\n");
    root.write("shared/config", METADATA);
    assert_eq!(root.error(), inside_project(".git"));
}

#[test]
fn a_root_inside_git_metadata_named_otherwise_is_refused() {
    // Given: the git directory of the repository is `meta`.
    let project = Project::new();
    project.write(".git", "gitdir: ./meta\n");
    project.mkdir("meta/objects");
    // When / Then
    for root in ["meta", "meta/objects"] {
        assert_eq!(
            run_at(project.path(root)).unwrap_err(),
            inside_metadata(&project.path("meta")),
            "{root}"
        );
    }
}

#[test]
fn a_gitfile_that_names_a_directory_above_the_root_refuses_it() {
    let project = Project::new();
    project.write("nested/.git", "gitdir: ../..\n");

    assert_eq!(project.error(), inside_metadata(&project.outer));
}

#[test]
fn a_broken_git_entry_refuses_the_project() {
    let too_large = "x".repeat(4097);
    let gitfiles = [
        ("", MarkerProblem::GitfileMalformed),
        ("nonsense\n", MarkerProblem::GitfileMalformed),
        ("gitdir: \n", MarkerProblem::GitfileMalformed),
        ("gitdir: d\ngitdir: d\n", MarkerProblem::GitfileMalformed),
        ("gitdir: d\n\n", MarkerProblem::GitfileMalformed),
        ("gitdir: d\r", MarkerProblem::GitfileMalformed),
        (too_large.as_str(), MarkerProblem::GitfileTooLarge),
        ("gitdir: missing\n", MarkerProblem::GitdirMissing),
        ("gitdir: file\n", MarkerProblem::GitdirNotDirectory),
        ("gitdir: file/below\n", MarkerProblem::GitdirNotDirectory),
    ];
    for (content, problem) in gitfiles {
        let project = Project::new();
        project.write("file", "f");
        project.write(".git", content);

        assert_eq!(project.error(), marker(".git", problem), "{content:?}");
    }
}

#[test]
fn a_broken_common_directory_file_refuses_the_project() {
    let too_large = "x".repeat(4097);
    let contents = [
        ("", MarkerProblem::CommondirMalformed),
        ("..\n..\n", MarkerProblem::CommondirMalformed),
        ("missing\n", MarkerProblem::CommondirMalformed),
        ("HEAD\n", MarkerProblem::CommondirMalformed),
        (too_large.as_str(), MarkerProblem::CommondirTooLarge),
    ];
    for (content, problem) in contents {
        let project = Project::new();
        project.write(".git/HEAD", "h");
        project.write(".git/commondir", content);

        assert_eq!(project.error(), marker(".git", problem), "{content:?}");
    }
    let directory = Project::new();
    directory.mkdir(".git/commondir");
    assert_eq!(
        directory.error(),
        marker(".git", MarkerProblem::CommondirMalformed)
    );
}

#[test]
fn a_git_entry_that_is_a_fifo_is_refused_without_stalling() {
    let project = Project::new();
    mkfifo(&project.path(".git"));

    assert_eq!(
        project.error(),
        marker(".git", MarkerProblem::SpecialMarker)
    );
}

#[test]
fn a_git_pointer_that_cannot_be_read_refuses_the_project() {
    let failed = MarkerProblem::Io(std::io::ErrorKind::Other);
    let gitfile = Project::new();
    gitfile.write("nested/.git", "gitdir: elsewhere\n");
    hook::with(|hooks| hooks.fail_read = Some("nested/.git".to_owned()));
    assert_eq!(gitfile.error(), marker("nested/.git", failed));

    let commondir = Project::new();
    commondir.write(".git/commondir", ".\n");
    let path = commondir.path(".git/commondir");
    hook::with(|hooks| hooks.fail_read = Some(path.to_str().unwrap().to_owned()));
    assert_eq!(commondir.error(), marker(".git", failed));
}

#[test]
fn a_common_directory_file_replaced_after_it_was_resolved_refuses_the_project() {
    let project = Project::new();
    project.write(".git/commondir", ".\n");
    let path = project.path(".git/commondir");
    let shown = path.to_str().unwrap().to_owned();
    hook::with(|hooks| {
        hooks.before_open = Some((
            shown,
            Box::new(move || {
                std::fs::remove_file(&path).unwrap();
                std::os::unix::fs::symlink("/etc/passwd", &path).unwrap();
            }),
        ));
    });

    assert_eq!(project.error(), marker(".git", MarkerProblem::PathChanged));
}

/// A project that ignores `out/`, which lies after the other names of the root.
fn ignoring_out() -> Project {
    let project = Project::new();
    project.write(".gitignore", "out/\n");
    project
}

#[test]
fn a_gitfile_in_an_ignored_directory_that_points_into_the_project_refuses_it() {
    let project = Project::new();
    project.write(".gitignore", "nested/\n");
    project.write("nested/.git", "gitdir: ../metadata\n");
    project.write("metadata/config", METADATA);

    assert_eq!(project.error(), inside_project("nested/.git"));
}

#[test]
fn a_linked_or_broken_git_entry_deep_in_an_ignored_directory_refuses_the_project() {
    let linked = ignoring_out();
    linked.mkdir("out/a/b");
    linked.link("..", "out/a/b/.git");
    assert_eq!(
        linked.error(),
        marker("out/a/b/.git", MarkerProblem::SymlinkMarker)
    );

    let broken = ignoring_out();
    broken.write("out/a/b/.git", "broken");
    assert_eq!(
        broken.error(),
        marker("out/a/b/.git", MarkerProblem::GitfileMalformed)
    );
}

#[test]
fn an_ordinary_repository_in_an_ignored_directory_changes_nothing() {
    // Given
    let project = Project::new();
    project.write(".gitignore", "vendor/\n");
    project.write("vendor/x/.git/config", METADATA);
    project.write("vendor/x/.gitignore", "not a rule of {\n");
    project.write("vendor/x/f", "f");
    project.link("f", "vendor/x/link");
    mkfifo(&project.path("vendor/x/pipe"));
    // When
    let found = accepted(&project.root);
    // Then: one excluded directory, and nothing below it is counted, listed or read.
    assert_eq!(paths(&found), [".gitignore"]);
    assert_eq!(listed(&found), [("vendor", ExcludeReason::Ignored, true)]);
    assert_eq!(found.excluded.counts.len(), 1);
    assert_eq!(count(&found, ExcludeReason::Ignored), 1);
}

#[test]
fn the_search_of_an_ignored_directory_is_bounded() {
    let project = ignoring_out();
    project.write("out/a/b/f", "f");
    // `out` is one directory below the root, `b` three; the root holds two names.
    let depth = |max_depth| Limits {
        max_depth,
        ..Limits::PROVISIONAL
    };
    let visited = |max_visited_names| Limits {
        max_visited_names,
        ..Limits::PROVISIONAL
    };
    let pending = |max_pending_names| Limits {
        max_pending_names,
        ..Limits::PROVISIONAL
    };

    project.try_run(&depth(3)).unwrap();
    assert_eq!(project.over(depth(2)), (LimitKind::Depth, 2));
    project.try_run(&visited(5)).unwrap();
    assert_eq!(project.over(visited(4)), (LimitKind::VisitedNames, 4));
    project.try_run(&pending(5)).unwrap();
    assert_eq!(project.over(pending(4)), (LimitKind::PendingNames, 4));
}

#[test]
fn a_cancel_is_seen_in_the_search_of_an_ignored_directory() {
    // Given: a cancel that arrives when the last name of the root is entered.
    let project = ignoring_out();
    project.write("out/f", "f");
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    hook::with(|hooks| {
        hooks.before_open = Some((
            "out".to_owned(),
            Box::new(move || flag.store(true, Ordering::Relaxed)),
        ));
    });
    // When
    let result = enumerate(&project.root, &Limits::PROVISIONAL, &cancel);
    // Then
    assert_eq!(result.unwrap_err(), EnumerateError::Cancelled);
}

#[test]
fn the_search_of_an_ignored_directory_follows_no_link() {
    let project = ignoring_out();
    std::fs::create_dir(project.outer.join("elsewhere")).unwrap();
    std::fs::write(project.outer.join("elsewhere/.git"), "broken").unwrap();
    project.mkdir("out");
    project.link(project.outer.join("elsewhere"), "out/link");

    assert_eq!(paths(&project.run()), [".gitignore"]);
}

#[test]
#[cfg_attr(
    target_vendor = "apple",
    ignore = "APFS refuses file names that are not UTF-8"
)]
fn a_gitfile_below_an_unrepresentable_directory_refuses_the_project() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let project = Project::new();
    project.write("metadata/config", METADATA);
    project.write(
        Path::new(OsStr::from_bytes(b"dir\xfe")).join(".git"),
        "gitdir: ../metadata\n",
    );

    assert_eq!(project.error(), inside_project("dir\\xfe/.git"));
}

#[test]
#[cfg_attr(
    not(target_vendor = "apple"),
    ignore = "needs a case-insensitive volume (APFS default)"
)]
fn metadata_named_with_another_case_is_judged_by_its_identity() {
    super::fixture::assert_case_insensitive(&Project::new().root);
    // A git directory inside the project, spelled otherwise than it is stored.
    let absolute = Project::new();
    absolute.write("meta/config", METADATA);
    absolute.write(
        ".git",
        format!("gitdir: {}/P/META\n", absolute.outer.display()),
    );
    assert_eq!(absolute.error(), inside_project(".git"));

    let relative = Project::new();
    relative.write("meta/config", METADATA);
    relative.write(".git", "gitdir: ./META\n");
    assert_eq!(relative.error(), inside_project(".git"));
    // The root spelled otherwise than it is stored.
    for project in [&absolute, &relative] {
        assert_eq!(
            run_at(project.outer.join("P")).unwrap_err(),
            inside_project(".git")
        );
    }
    // A root inside that directory.
    relative.mkdir("meta/objects");
    for root in ["p/meta/objects", "P/Meta/objects"] {
        let error = run_at(relative.outer.join(root)).unwrap_err();
        assert!(
            matches!(error, EnumerateError::RootInsideGitMetadata { .. }),
            "{root}: {error:?}"
        );
    }
}

#[test]
#[cfg_attr(
    not(target_vendor = "apple"),
    ignore = "needs a case-insensitive volume (APFS default)"
)]
fn a_git_entry_named_with_another_case_is_judged_as_one() {
    // Given: a gitfile stored as `.GIT` that names its directory below `.Git`.
    let project = Project::new();
    super::fixture::assert_case_insensitive(&project.root);
    project.write(".git/config", METADATA);
    project.write(".git/worktrees/x/commondir", "../..\n");
    project.write(
        "sub/.GIT",
        format!("gitdir: {}/.Git/worktrees/x\n", project.root.display()),
    );
    project.write("sub/f", "f");
    // When / Then
    for root in [&project.root, &project.outer.join("P")] {
        assert_eq!(paths(&accepted(root)), ["sub/f"]);
    }
    // And a broken one in an ignored directory is found.
    let broken = ignoring_out();
    broken.write("out/.GIT", "broken");
    assert_eq!(
        broken.error(),
        marker("out/.GIT", MarkerProblem::GitfileMalformed)
    );
}

#[test]
#[cfg_attr(target_vendor = "apple", ignore = "needs a case-sensitive volume")]
fn a_directory_merely_named_like_the_git_entry_is_an_ordinary_one() {
    // Given: `.GIT` beside `.git`, with a repository inside it.
    let project = Project::new();
    project.write(".git/config", METADATA);
    project.write(".GIT/inner/.git/config", METADATA);
    project.write(".GIT/inner/f", "f");
    // When / Then: its files are sent, and the `.git` entries in it are judged.
    assert_eq!(paths(&accepted(&project.root)), [".GIT/inner/f"]);

    project.write(".GIT/broken/.git", "broken");
    assert_eq!(
        project.error(),
        marker(".GIT/broken/.git", MarkerProblem::GitfileMalformed)
    );

    // Metadata below it is not below a `.git` entry.
    let below = Project::new();
    below.write(".git/config", METADATA);
    below.write(".GIT/meta/config", METADATA);
    below.write("sub/.git", "gitdir: ../.GIT/meta\n");
    assert_eq!(below.error(), inside_project("sub/.git"));
}
