//! T7 (a) to (f): every bound admits its value and refuses one more. Nothing is cut short.

use std::io::Write;

use super::fixture::{Project, count, paths};
use crate::sync::unix::hook;
use crate::sync::{ExcludeReason, LimitKind, Limits};

const BASE: Limits = Limits::PROVISIONAL;

/// Three files of 3, 5 and 7 bytes; the paths are 1, 2 and 7 bytes long; five names, of
/// which the root holds three.
fn project() -> Project {
    let project = Project::new();
    project.write("a", "aaa");
    project.write("bb", "bbbbb");
    project.write("d/e/ccc", "ccccccc");
    project
}

fn assert_bound(set: impl Fn(u64) -> Limits, kind: LimitKind, needed: u64) {
    let project = project();
    let found = project.try_run(&set(needed)).unwrap();
    assert_eq!(paths(&found), ["a", "bb", "d/e/ccc"], "{kind:?}");
    assert_eq!(project.over(set(needed - 1)), (kind, needed - 1));
}

#[test]
fn the_file_count_is_bounded() {
    assert_bound(
        |max_entries| Limits {
            max_entries,
            ..BASE
        },
        LimitKind::Entries,
        3,
    );
}

#[test]
fn the_total_size_is_bounded() {
    assert_bound(
        |max_total_bytes| Limits {
            max_total_bytes,
            ..BASE
        },
        LimitKind::TotalBytes,
        15,
    );
}

#[test]
fn the_size_of_one_file_is_bounded() {
    assert_bound(
        |max_file_bytes| Limits {
            max_file_bytes,
            ..BASE
        },
        LimitKind::FileBytes,
        7,
    );
}

#[test]
fn the_length_of_a_path_is_bounded() {
    assert_bound(
        |max_path_bytes| Limits {
            max_path_bytes,
            ..BASE
        },
        LimitKind::PathBytes,
        7,
    );
}

#[test]
fn the_depth_is_bounded() {
    assert_bound(
        |max_depth| Limits { max_depth, ..BASE },
        LimitKind::Depth,
        2,
    );
}

#[test]
fn the_names_held_at_once_are_bounded() {
    assert_bound(
        |max_pending_names| Limits {
            max_pending_names,
            ..BASE
        },
        LimitKind::PendingNames,
        5,
    );
}

#[test]
fn the_names_read_in_total_are_bounded() {
    assert_bound(
        |max_visited_names| Limits {
            max_visited_names,
            ..BASE
        },
        LimitKind::VisitedNames,
        5,
    );
}

#[test]
fn the_bytes_of_all_paths_are_bounded() {
    assert_bound(
        |max_path_bytes_total| Limits {
            max_path_bytes_total,
            ..BASE
        },
        LimitKind::PathBytesTotal,
        10,
    );
}

#[test]
fn the_names_of_a_directory_are_released_when_it_is_left() {
    // Given: two sibling directories of two files each.
    let project = Project::new();
    for file in ["x/1", "x/2", "y/1", "y/2"] {
        project.write(file, "f");
    }
    // When / Then: the root's two names and one directory's two are held at most.
    let limits = Limits {
        max_pending_names: 4,
        ..BASE
    };
    assert_eq!(project.try_run(&limits).unwrap().manifest.file_count(), 4);
}

#[test]
fn a_file_that_grows_after_it_was_judged_is_bounded_by_what_is_read() {
    let grow = |project: &Project| {
        let path = project.path("a");
        hook::with(|hooks| {
            hooks.before_open = Some((
                "a".to_owned(),
                Box::new(move || {
                    let mut file = std::fs::File::options().append(true).open(path).unwrap();
                    file.write_all(&[0; 100]).unwrap();
                }),
            ));
        });
    };
    let first = project();
    grow(&first);
    let limits = Limits {
        max_file_bytes: 50,
        ..BASE
    };
    assert_eq!(first.over(limits), (LimitKind::FileBytes, 50));

    let second = project();
    grow(&second);
    let limits = Limits {
        max_total_bytes: 50,
        ..BASE
    };
    assert_eq!(second.over(limits), (LimitKind::TotalBytes, 50));
}

#[test]
fn a_file_that_vanished_counts_against_no_path_bound() {
    // Given: room for one path of one byte, and `a` is gone before it is opened.
    let project = Project::new();
    project.write("a", "a");
    project.write("b", "b");
    let path = project.path("a");
    hook::with(|hooks| {
        hooks.before_open = Some((
            "a".to_owned(),
            Box::new(move || std::fs::remove_file(path).unwrap()),
        ));
    });
    let limits = Limits {
        max_path_bytes_total: 1,
        ..BASE
    };
    // When / Then
    assert_eq!(paths(&project.try_run(&limits).unwrap()), ["b"]);
}

#[test]
fn only_the_excluded_list_is_cut_short_and_the_counts_stay_exact() {
    // Given: three ignored files with names of two bytes.
    let project = Project::new();
    project.write(".gitignore", "x?\n");
    for file in ["x1", "x2", "x3"] {
        project.write(file, "f");
    }
    let by_entries = |max_listed_excluded| Limits {
        max_listed_excluded,
        ..BASE
    };
    let by_bytes = |max_listed_excluded_bytes| Limits {
        max_listed_excluded_bytes,
        ..BASE
    };
    for (limits, listed, complete) in [
        (by_entries(3), 3, true),
        (by_entries(2), 2, false),
        (by_bytes(6), 3, true),
        (by_bytes(5), 2, false),
    ] {
        // When
        let found = project.try_run(&limits).unwrap();
        // Then
        assert_eq!(found.excluded.listed.len(), listed);
        assert_eq!(found.excluded.listed_complete, complete);
        assert_eq!(count(&found, ExcludeReason::Ignored), 3);
    }
}
