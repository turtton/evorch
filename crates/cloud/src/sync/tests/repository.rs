//! T12: the repository that holds the root and its `info/exclude`.
//!
//! The git layouts are written by hand, as git itself is never run.

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use sandbox::pinned::open_absolute_directory;

use super::fixture::{Project, assert_case_insensitive, mkfifo, paths, run_at};
use crate::sync::unix::git::{searched_above, stored_name};
use crate::sync::unix::hook;
use crate::sync::{EnumerateError, IgnoreProblem, LimitKind, Limits, RepoInfo, enumerate};

const EXCLUDE: &str = ".git/info/exclude";

fn repo_info(top: impl Into<PathBuf>, exclude_file: Option<PathBuf>) -> Option<RepoInfo> {
    Some(RepoInfo {
        top: top.into(),
        exclude_file,
    })
}

fn excluded_by(exclude: &Path) -> EnumerateError {
    EnumerateError::RootExcludedByRepo {
        pattern_source: exclude.to_str().unwrap().to_owned(),
    }
}

/// A repository at the root whose `info/exclude` holds `rules`, with the files `keep` and
/// `skip`.
fn repository(rules: &str) -> Project {
    let project = Project::new();
    project.write(".git/HEAD", "h");
    project.write(EXCLUDE, rules);
    project.write("keep", "k");
    project.write("skip", "s");
    project
}

#[test]
fn the_exclude_file_of_the_repository_applies() {
    let project = repository("skip\n");

    let found = project.run();

    assert_eq!(paths(&found), ["keep"]);
    assert_eq!(
        found.repo,
        repo_info(&project.root, Some(project.path(EXCLUDE)))
    );
}

#[test]
fn a_root_below_the_top_is_matched_by_its_path_from_the_top() {
    // Given: patterns anchored at the top of the repository.
    let project = repository("/sub/skip\n/keep\n");
    project.write("sub/keep", "k");
    project.write("sub/skip", "s");
    project.write("sub/deep/skip", "s");
    // When
    let found = run_at(project.path("sub")).unwrap();
    // Then
    assert_eq!(paths(&found), ["deep/skip", "keep"]);
    assert_eq!(
        found.repo,
        repo_info(&project.root, Some(project.path(EXCLUDE)))
    );
}

#[test]
fn a_linked_worktree_reads_the_exclude_file_of_the_common_directory() {
    // Given: a root that is a worktree of a repository elsewhere.
    let project = Project::new();
    let main = project.outer.join("main/.git");
    let own = main.join("worktrees/p");
    std::fs::create_dir_all(own.join("info")).unwrap();
    std::fs::create_dir_all(main.join("info")).unwrap();
    std::fs::write(own.join("commondir"), "../..\n").unwrap();
    std::fs::write(own.join("info/exclude"), "keep\n").unwrap();
    std::fs::write(main.join("info/exclude"), "skip\n").unwrap();
    project.write(".git", format!("gitdir: {}\n", own.display()));
    project.write("keep", "k");
    project.write("skip", "s");
    // When
    let found = project.run();
    // Then
    assert_eq!(paths(&found), ["keep"]);
    assert_eq!(
        found.repo,
        repo_info(&project.root, Some(main.join("info/exclude")))
    );
}

#[test]
fn a_submodule_reads_the_exclude_file_of_its_git_directory() {
    let project = Project::new();
    project.write(".git/info/exclude", "keep\n");
    project.write(".git/modules/x/info/exclude", "skip\n");
    project.write("x/.git", "gitdir: ../.git/modules/x\n");
    project.write("x/keep", "k");
    project.write("x/skip", "s");

    let found = run_at(project.path("x")).unwrap();

    assert_eq!(paths(&found), ["keep"]);
    assert_eq!(
        found.repo,
        repo_info(
            project.path("x"),
            Some(project.path(".git/modules/x/info/exclude"))
        )
    );
}

#[test]
fn a_project_outside_a_repository_has_none() {
    let project = Project::new();
    project.write("f", "f");

    assert_eq!(project.run().repo, None);
}

#[test]
fn a_repository_without_an_exclude_file_is_enumerated() {
    let project = Project::new();
    project.write(".git/HEAD", "h");
    project.write("f", "f");

    let found = project.run();

    assert_eq!(paths(&found), ["f"]);
    assert_eq!(found.repo, repo_info(&project.root, None));
}

#[test]
fn an_exclude_file_that_is_a_link_is_followed() {
    let project = repository("");
    let elsewhere = project.outer.join("rules");
    std::fs::write(&elsewhere, "skip\n").unwrap();
    std::fs::remove_file(project.path(EXCLUDE)).unwrap();
    project.link(&elsewhere, EXCLUDE);

    let found = project.run();

    assert_eq!(paths(&found), ["keep"]);
    assert_eq!(found.repo, repo_info(&project.root, Some(elsewhere)));
}

fn refused_exclude(project: &Project, problem: IgnoreProblem) -> EnumerateError {
    EnumerateError::IgnoreFile {
        path: project.path(EXCLUDE).to_str().unwrap().to_owned(),
        problem,
    }
}

#[test]
fn an_exclude_file_that_is_not_a_regular_file_refuses_the_enumeration() {
    type Make = fn(&Path);
    let makers: [Make; 2] = [|path| std::fs::create_dir(path).unwrap(), mkfifo];
    for make in makers {
        let project = repository("");
        std::fs::remove_file(project.path(EXCLUDE)).unwrap();
        make(&project.path(EXCLUDE));

        assert_eq!(
            project.error(),
            refused_exclude(&project, IgnoreProblem::NotRegular)
        );
    }
}

#[test]
fn an_exclude_file_over_its_size_refuses_the_enumeration() {
    let project = repository("skip\n");
    let limits = Limits {
        max_rule_file_bytes: 4,
        ..Limits::PROVISIONAL
    };

    assert_eq!(project.over(limits), (LimitKind::RuleFileBytes, 4));
}

#[test]
fn an_unreadable_exclude_file_refuses_the_enumeration() {
    let project = repository("skip\n");
    let path = project.path(EXCLUDE).to_str().unwrap().to_owned();
    hook::with(|hooks| hooks.fail_read = Some(path));

    assert_eq!(
        project.error(),
        refused_exclude(&project, IgnoreProblem::Io(io::ErrorKind::Other))
    );
}

#[test]
fn an_exclude_file_replaced_after_it_was_resolved_refuses_the_enumeration() {
    let project = repository("skip\n");
    let path = project.path(EXCLUDE);
    let shown = path.to_str().unwrap().to_owned();
    hook::with(|hooks| {
        hooks.before_open = Some((
            shown.clone(),
            Box::new(move || {
                std::fs::remove_file(&path).unwrap();
                std::os::unix::fs::symlink("/etc/passwd", &path).unwrap();
            }),
        ));
    });

    assert_eq!(
        project.error(),
        EnumerateError::ChangedDuringWalk { path: shown }
    );
}

#[test]
fn a_gitignore_file_of_the_project_outranks_the_exclude_file() {
    let project = repository("skip\nkeep\n");
    project.write(".gitignore", "!skip\n");

    let found = project.run();

    assert_eq!(paths(&found), [".gitignore", "skip"]);
}

#[test]
fn the_repository_is_searched_up_to_the_first_other_filesystem() {
    assert_eq!(searched_above(1, [1, 1, 2, 1]), 2);
    assert_eq!(searched_above(1, [2, 1]), 0);
    assert_eq!(searched_above(1, [1, 1]), 2);
    assert_eq!(searched_above(1, []), 0);
}

#[test]
fn a_root_that_the_exclude_file_excludes_is_refused() {
    // Given: the directory `private` is excluded, so is everything below it.
    let project = repository("/private/\n");
    project.write("private/sub/f", "f");
    project.write("public/f", "f");
    // When / Then
    for root in ["private", "private/sub"] {
        assert_eq!(
            run_at(project.path(root)).unwrap_err(),
            excluded_by(&project.path(EXCLUDE)),
            "{root}"
        );
    }
    assert_eq!(paths(&run_at(project.path("public")).unwrap()), ["f"]);
}

#[test]
#[cfg_attr(
    not(target_vendor = "apple"),
    ignore = "needs a case-insensitive volume (APFS default)"
)]
fn an_excluded_root_spelled_with_another_case_is_refused() {
    let project = repository("/private/\n");
    assert_case_insensitive(&project.root);
    project.write("private/sub/f", "f");

    // The excluded directory is the root itself, then a directory above it.
    for root in ["Private", "PRIVATE/sub"] {
        assert_eq!(
            run_at(project.path(root)).unwrap_err(),
            excluded_by(&project.path(EXCLUDE)),
            "{root}"
        );
    }
}

#[test]
#[cfg_attr(
    not(target_vendor = "apple"),
    ignore = "needs a case-insensitive volume (APFS default)"
)]
fn a_pattern_anchored_above_the_root_applies_under_another_case() {
    let project = repository("/private/sub/secret\n");
    assert_case_insensitive(&project.root);
    project.write("private/sub/secret", "s");
    project.write("private/sub/keep", "k");

    for root in ["Private/sub", "private/SUB"] {
        assert_eq!(
            paths(&run_at(project.path(root)).unwrap()),
            ["keep"],
            "{root}"
        );
    }
}

#[test]
fn a_name_that_is_not_stored_as_spelled_is_that_of_the_same_directory() {
    // Given: what a case-insensitive volume does, the directory `private` reached under a
    // name that no entry has.
    let project = Project::new();
    project.mkdir("private");
    project.mkdir("other");
    let parent = open_absolute_directory(&project.root).unwrap();
    let private = std::fs::metadata(project.path("private")).unwrap();
    let resolve = |wanted| {
        stored_name(
            &parent.fd,
            &project.path("PRIVATE"),
            wanted,
            &Limits::PROVISIONAL,
            &AtomicBool::new(false),
        )
    };

    // When / Then
    assert_eq!(resolve((private.dev(), private.ino())).unwrap(), "private");
    // And it is refused when no entry is that directory.
    assert_eq!(
        resolve((private.dev(), 0)).unwrap_err(),
        EnumerateError::ChangedDuringWalk {
            path: project.path("PRIVATE").to_str().unwrap().to_owned()
        }
    );
}

#[test]
fn gitignore_files_between_the_top_and_the_root_do_not_apply() {
    let project = repository("");
    project.write(".gitignore", "f\nsub\n");
    project.write("a/.gitignore", "f\n");
    project.write("a/sub/f", "f");

    let result = enumerate(
        &project.path("a/sub"),
        &Limits::PROVISIONAL,
        &AtomicBool::new(false),
    );

    assert_eq!(paths(&result.unwrap()), ["f"]);
}
