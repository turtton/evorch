//! Every directory above the root is judged, not only the nearest one with a `.git` entry
//! (#2200), and a directory that is replaced while they are judged refuses the enumeration.
//!
//! The git layouts are written by hand, as git itself is never run. In all of them the root of
//! the [`Project`] is the outer repository, and every change is made inside its temporary
//! directory.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::fixture::{Project, assert_case_insensitive, mkfifo, paths, run_at};
use crate::sync::unix::hook;
use crate::sync::{EnumerateError, Limits, MarkerProblem, enumerate};

/// The outer `.git` is a gitfile naming `meta`, which holds a repository of its own, so that
/// the nearest `.git` entry of a root in `meta` is not the one that shows what `meta` is.
fn outer_git_directory() -> Project {
    let project = Project::new();
    project.write(".git", "gitdir: meta\n");
    project.write("meta/HEAD", "h");
    project.write("meta/config", "c");
    project.write("meta/objects/ab/cd", "o");
    project.write("meta/.git/config", "c");
    project.mkdir("meta/sub");
    project
}

fn inside_metadata(path: &Path) -> EnumerateError {
    EnumerateError::RootInsideGitMetadata {
        metadata: path.to_str().unwrap().to_owned(),
    }
}

fn changed(path: &Path) -> EnumerateError {
    EnumerateError::ChangedDuringWalk {
        path: path.to_str().unwrap().to_owned(),
    }
}

/// Runs `change` at the point of the enumeration that `at` names.
fn when_reaching(at: PathBuf, change: impl FnOnce() + 'static) {
    let at = at.to_str().unwrap().to_owned();
    hook::with(|hooks| hooks.before_open = Some((at, Box::new(change))));
}

/// Moves the directory `path` aside, to `<name>-old`.
fn move_aside(path: &Path) {
    let mut old = path.as_os_str().to_owned();
    old.push("-old");
    std::fs::rename(path, old).unwrap();
}

#[test]
fn a_root_inside_the_git_directory_of_an_outer_repository_is_refused() {
    // Given
    let project = outer_git_directory();
    // When / Then
    for root in ["meta", "meta/sub", "meta/objects"] {
        assert_eq!(
            run_at(project.path(root)).unwrap_err(),
            inside_metadata(&project.path("meta")),
            "{root}"
        );
    }
}

#[test]
fn a_root_inside_the_common_directory_of_an_outer_repository_is_refused() {
    // Given: the outer git directory is `wt`, and its common directory is `meta`.
    let project = Project::new();
    project.write(".git", "gitdir: wt\n");
    project.write("wt/commondir", "../meta\n");
    project.write("meta/config", "c");
    project.write("meta/.git/config", "c");
    // When / Then
    assert_eq!(
        run_at(project.path("meta")).unwrap_err(),
        inside_metadata(&project.path("meta"))
    );
}

#[test]
fn an_outer_git_directory_inside_a_nested_repository_refuses_it() {
    // Given: the outer git directory lies in `proj`, which is a repository itself.
    let project = Project::new();
    project.write(".git", "gitdir: proj/meta\n");
    project.write("proj/meta/config", "c");
    project.write("proj/.git/config", "c");
    // When / Then
    assert_eq!(
        run_at(project.path("proj")).unwrap_err(),
        EnumerateError::GitMarker {
            marker: project.path(".git").to_str().unwrap().to_owned(),
            problem: MarkerProblem::MetadataInsideProject,
        }
    );
}

#[test]
fn only_the_exclude_file_of_the_nearest_repository_applies() {
    let project = Project::new();
    project.write(".git/info/exclude", "a\n");
    project.write("sub/.git/info/exclude", "b\n");
    for name in ["sub/a", "sub/b", "sub/c"] {
        project.write(name, "x");
    }

    let found = run_at(project.path("sub")).unwrap();

    assert_eq!(paths(&found), ["a", "c"]);
    assert_eq!(found.repo.unwrap().top, project.path("sub"));
}

#[test]
fn a_bad_git_entry_above_the_nearest_repository_refuses_the_project() {
    type Make = fn(&Project);
    let entries: [(Make, MarkerProblem); 3] = [
        (
            |project| project.write(".git", "broken"),
            MarkerProblem::GitfileMalformed,
        ),
        (
            |project| project.link("elsewhere", ".git"),
            MarkerProblem::SymlinkMarker,
        ),
        (
            |project| mkfifo(&project.path(".git")),
            MarkerProblem::SpecialMarker,
        ),
    ];
    for (make, problem) in entries {
        let project = Project::new();
        project.mkdir("sub/.git");
        make(&project);

        assert_eq!(
            run_at(project.path("sub")).unwrap_err(),
            EnumerateError::GitMarker {
                marker: project.path(".git").to_str().unwrap().to_owned(),
                problem,
            }
        );
    }
}

#[test]
fn a_cancellation_stops_before_a_directory_above_the_root_is_opened() {
    // Given: it comes when the directory above the root, whose `.git` entry would refuse the
    // project, is about to be opened.
    let project = Project::new();
    project.write(".git", "broken");
    project.mkdir("sub/.git");
    let cancel = Arc::new(AtomicBool::new(false));
    let set = Arc::clone(&cancel);
    when_reaching(project.root.clone(), move || {
        set.store(true, Ordering::Relaxed);
    });
    // When / Then
    assert_eq!(
        enumerate(&project.path("sub"), &Limits::PROVISIONAL, &cancel).unwrap_err(),
        EnumerateError::Cancelled
    );
}

#[test]
#[cfg_attr(
    not(target_vendor = "apple"),
    ignore = "needs a case-insensitive volume (APFS default)"
)]
fn a_root_inside_an_outer_git_directory_spelled_with_another_case_is_refused() {
    let project = outer_git_directory();
    assert_case_insensitive(&project.root);

    assert_eq!(
        run_at(project.path("META")).unwrap_err(),
        inside_metadata(&project.path("meta"))
    );
}

#[test]
fn a_directory_above_the_root_replaced_before_it_is_judged_refuses_the_enumeration() {
    // Given: another directory, without a `.git` entry, takes the name of the outer one.
    let project = outer_git_directory();
    let outer = project.root.clone();
    when_reaching(project.root.clone(), move || {
        move_aside(&outer);
        std::fs::create_dir(&outer).unwrap();
    });
    // When / Then: the error names that directory, not the root.
    assert_eq!(
        run_at(project.path("meta")).unwrap_err(),
        changed(&project.root)
    );
}

#[test]
fn a_directory_above_the_root_replaced_while_it_is_judged_refuses_the_enumeration() {
    // Given: it comes after the outer directory was opened, so its own entry is judged.
    let project = outer_git_directory();
    let outer = project.root.clone();
    when_reaching(project.path(".git"), move || {
        move_aside(&outer);
        std::fs::create_dir_all(outer.join("meta")).unwrap();
    });
    // When / Then
    let root = project.path("meta");
    assert_eq!(run_at(&root).unwrap_err(), changed(&root));
}

#[test]
fn a_root_replaced_while_the_directories_above_it_are_judged_refuses_the_enumeration() {
    // Given: the outer gitfile then names the new `meta`, while the root that is open is the
    // old one, which the walk would send.
    let project = outer_git_directory();
    let root = project.path("meta");
    let replaced = root.clone();
    when_reaching(project.path(".git"), move || {
        move_aside(&replaced);
        std::fs::create_dir(&replaced).unwrap();
    });
    // When / Then
    assert_eq!(run_at(&root).unwrap_err(), changed(&root));
}

#[test]
fn a_replaced_root_outside_a_repository_refuses_the_enumeration() {
    // Given: no directory has a `.git` entry, and the root then is another directory, is
    // gone, or is a link to the one that was moved.
    type Replace = fn(&Path);
    let replacements: [Replace; 3] = [
        |root| std::fs::create_dir(root).unwrap(),
        |_| {},
        |root| std::os::unix::fs::symlink("p-old", root).unwrap(),
    ];
    for replace in replacements {
        let project = Project::new();
        project.write("f", "f");
        let root = project.root.clone();
        when_reaching(project.outer.clone(), move || {
            move_aside(&root);
            replace(&root);
        });
        // When / Then
        assert_eq!(project.error(), changed(&project.root));
    }
}
