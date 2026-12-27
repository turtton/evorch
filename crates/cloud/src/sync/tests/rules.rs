//! T1, T7 (g) to (k) and T10: which rules apply, their budget and the files they come from.

use std::io;

use super::fixture::{Project, mkfifo, paths};
use crate::sync::unix::hook;
use crate::sync::{EnumerateError, IgnoreProblem, LimitKind, Limits};

const BASE: Limits = Limits::PROVISIONAL;

#[test]
fn nested_rules_apply_nearest_first_and_ignore_files_outrank_gitignore_files() {
    // Given
    let project = Project::new();
    project.write(
        ".gitignore",
        "*.log\nbuild/\n!keep.log\nnear.txt\n!secret\nw.txt\n",
    );
    project.write(".ignore", "secret\nfar.txt\n!w.txt\n");
    project.write(
        "sub/.gitignore",
        "!deep.log\n!near.txt\n!far.txt\n/anchored\n",
    );
    for file in [
        "a.log",
        "keep.log",
        "build/out",
        "near.txt",
        "secret",
        "w.txt",
        "far.txt",
        "sub/build",
        "sub/b.log",
        "sub/deep.log",
        "sub/near.txt",
        "sub/far.txt",
        "sub/anchored",
        "sub/more/anchored",
    ] {
        project.write(file, "f");
    }
    // When
    let found = project.run();
    // Then: `build/` matches directories only, and `.ignore` outranks a nearer `.gitignore`.
    assert_eq!(
        paths(&found),
        [
            ".gitignore",
            ".ignore",
            "keep.log",
            "sub/.gitignore",
            "sub/build",
            "sub/deep.log",
            "sub/more/anchored",
            "sub/near.txt",
            "w.txt",
        ]
    );
}

#[test]
fn an_ignored_directory_is_not_entered_even_when_a_rule_would_bring_a_file_back() {
    let project = Project::new();
    project.write(".gitignore", "out/\n!out/keep\n");
    project.write("out/keep", "k");

    let found = project.run();

    assert_eq!(paths(&found), [".gitignore"]);
}

#[test]
fn a_byte_order_mark_and_crlf_line_ends_are_not_part_of_a_pattern() {
    let project = Project::new();
    project.write(".gitignore", "\u{feff}a\r\nb\r\n");
    for file in ["a", "b", "c"] {
        project.write(file, "f");
    }

    let found = project.run();

    assert_eq!(paths(&found), [".gitignore", "c"]);
}

#[test]
fn rules_above_the_root_do_not_apply() {
    // Given: a project that is no git repository, below a directory that ignores everything.
    let project = Project::new();
    std::fs::write(project.outer.join(".gitignore"), "*\n").unwrap();
    std::fs::write(project.outer.join(".ignore"), "*\n").unwrap();
    project.write("f", "f");
    // When
    let found = project.run();
    // Then
    assert_eq!(paths(&found), ["f"]);
}

#[test]
fn an_ignore_file_that_is_a_link_or_a_directory_is_not_read() {
    // Given
    let project = Project::new();
    project.write("rules", "f\n");
    project.write("f", "f");
    project.link("rules", ".gitignore");
    project.write(".ignore/f", "f\n");
    // When
    let found = project.run();
    // Then
    assert_eq!(paths(&found), [".ignore/f", "f", "rules"]);
}

fn refused(path: &str, problem: IgnoreProblem) -> EnumerateError {
    EnumerateError::IgnoreFile {
        path: path.to_owned(),
        problem,
    }
}

#[test]
fn a_special_ignore_file_refuses_the_enumeration() {
    let project = Project::new();
    mkfifo(&project.path(".gitignore"));

    assert_eq!(
        project.error(),
        refused(".gitignore", IgnoreProblem::NotRegular)
    );
}

#[test]
fn an_unreadable_ignore_file_refuses_the_enumeration() {
    let project = Project::new();
    project.write("sub/.ignore", "f\n");
    hook::with(|hooks| hooks.fail_read = Some("sub/.ignore".to_owned()));

    assert_eq!(
        project.error(),
        refused("sub/.ignore", IgnoreProblem::Io(io::ErrorKind::Other))
    );
}

#[test]
fn an_ignore_file_that_is_not_utf8_refuses_the_enumeration() {
    let project = Project::new();
    project.write(".gitignore", b"ok\n\xff\n");

    assert_eq!(
        project.error(),
        refused(".gitignore", IgnoreProblem::NotUtf8 { line: 2 })
    );
}

#[test]
fn a_bad_pattern_refuses_the_enumeration_without_printing_it() {
    let project = Project::new();
    project.write(".gitignore", "ok\nPATTERNMARKER{\n");

    let error = project.error();

    assert_eq!(
        error,
        refused(".gitignore", IgnoreProblem::BadPattern { line: 2 })
    );
    assert!(!format!("{error} {error:?}").contains("PATTERNMARKER"));
}

#[test]
fn an_ignore_file_replaced_after_it_was_judged_refuses_the_enumeration() {
    let project = Project::new();
    project.write(".gitignore", "f\n");
    let path = project.path(".gitignore");
    hook::with(|hooks| {
        hooks.before_open = Some((
            ".gitignore".to_owned(),
            Box::new(move || {
                std::fs::remove_file(&path).unwrap();
                std::os::unix::fs::symlink("/etc/passwd", &path).unwrap();
            }),
        ));
    });

    assert_eq!(
        project.error(),
        EnumerateError::ChangedDuringWalk {
            path: ".gitignore".to_owned()
        }
    );
}

#[test]
fn an_ignore_file_that_vanishes_after_it_was_judged_refuses_the_enumeration() {
    let project = Project::new();
    project.write(".gitignore", "f\n");
    project.write("f", "f");
    let path = project.path(".gitignore");
    hook::with(|hooks| {
        hooks.before_open = Some((
            ".gitignore".to_owned(),
            Box::new(move || std::fs::remove_file(path).unwrap()),
        ));
    });

    assert_eq!(
        project.error(),
        EnumerateError::ChangedDuringWalk {
            path: ".gitignore".to_owned()
        }
    );
}

/// The lines of `file` that reached a matcher since the last call.
fn pattern_lines(file: &str) -> u64 {
    hook::with(|hooks| hooks.pattern_lines.remove(file).unwrap_or(0))
}

#[test]
fn the_bytes_of_one_ignore_file_are_bounded_before_a_matcher_is_built() {
    let project = Project::new();
    project.write(".gitignore", "aaaa\n");
    let limits = |max_rule_file_bytes| Limits {
        max_rule_file_bytes,
        ..BASE
    };

    assert_eq!(project.over(limits(4)), (LimitKind::RuleFileBytes, 4));
    assert_eq!(pattern_lines(".gitignore"), 0);
    project.try_run(&limits(5)).unwrap();
    assert_eq!(pattern_lines(".gitignore"), 1);
}

#[test]
fn the_patterns_of_one_ignore_file_are_bounded_without_blanks_and_comments() {
    let project = Project::new();
    project.write(".gitignore", "# comment\n\n   \na\nb\n");
    let limits = |max_rule_file_patterns| Limits {
        max_rule_file_patterns,
        ..BASE
    };

    assert_eq!(project.over(limits(1)), (LimitKind::RuleFilePatterns, 1));
    assert_eq!(pattern_lines(".gitignore"), 0);
    project.try_run(&limits(2)).unwrap();
}

#[test]
fn the_rules_held_at_the_same_time_are_bounded_together() {
    // Given: two files of 2 bytes and one pattern each, one above the other or side by side.
    let nested = Project::new();
    nested.write(".gitignore", "a\n");
    nested.write("sub/.gitignore", "b\n");
    let same_directory = Project::new();
    same_directory.write(".ignore", "a\n");
    same_directory.write(".gitignore", "b\n");
    let bytes = |max_rule_bytes_held| Limits {
        max_rule_bytes_held,
        ..BASE
    };
    let patterns = |max_rule_patterns_held| Limits {
        max_rule_patterns_held,
        ..BASE
    };
    for (project, second) in [(&nested, "sub/.gitignore"), (&same_directory, ".gitignore")] {
        // When / Then: the second file is refused before a matcher is built for it.
        pattern_lines(second);
        assert_eq!(project.over(bytes(3)), (LimitKind::RuleBytesHeld, 3));
        assert_eq!(pattern_lines(second), 0);
        assert_eq!(project.over(patterns(1)), (LimitKind::RulePatternsHeld, 1));
        assert_eq!(pattern_lines(second), 0);
        project.try_run(&bytes(4)).unwrap();
        project.try_run(&patterns(2)).unwrap();
    }
}

#[test]
fn the_exclude_file_counts_against_the_rules_held() {
    // Given: `info/exclude` and the root `.gitignore`, 2 bytes and one pattern each.
    let project = Project::new();
    project.write(".git/info/exclude", "a\n");
    project.write(".gitignore", "b\n");
    let exclude = project.path(".git/info/exclude");
    let exclude = exclude.to_str().unwrap();
    let bytes = |max_rule_bytes_held| Limits {
        max_rule_bytes_held,
        ..BASE
    };
    let patterns = |max_rule_patterns_held| Limits {
        max_rule_patterns_held,
        ..BASE
    };
    // When / Then: the file that crosses the bound never reaches a matcher.
    assert_eq!(project.over(bytes(1)), (LimitKind::RuleBytesHeld, 1));
    assert_eq!(pattern_lines(exclude), 0);
    assert_eq!(project.over(bytes(3)), (LimitKind::RuleBytesHeld, 3));
    assert_eq!(pattern_lines(".gitignore"), 0);
    assert_eq!(project.over(patterns(1)), (LimitKind::RulePatternsHeld, 1));
    assert_eq!(pattern_lines(".gitignore"), 0);
    project.try_run(&bytes(4)).unwrap();
    project.try_run(&patterns(2)).unwrap();
}

#[test]
fn the_rules_of_a_directory_are_released_when_it_is_left() {
    // Given: sibling directories whose rules are never held together.
    let project = Project::new();
    project.write(".gitignore", "a\n");
    project.write("x/.gitignore", "b\n");
    project.write("y/.gitignore", "c\n");
    let limits = Limits {
        max_rule_bytes_held: 4,
        max_rule_patterns_held: 2,
        ..BASE
    };
    // When / Then
    assert_eq!(project.try_run(&limits).unwrap().manifest.file_count(), 3);
}
