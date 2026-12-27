//! T14: the case of the ignore rules follows the volume of the root.
//!
//! The same projects are enumerated on a volume that tells case apart (its own CI step), on one
//! that does not (macOS), and read both ways, as on a volume that is not known.

use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use super::fixture::{Project, assert_case_insensitive, count, listed, paths, run_at};
use crate::sync::unix::case::{self, CaseMode, classify_apple, classify_linux};
use crate::sync::unix::hook;
use crate::sync::{EnumerateError, Enumeration, ExcludeReason, IgnoreProblem, Limits};

const EXCLUDE: &str = ".git/info/exclude";
const EXT: u32 = 0xEF53;
const F2FS: u32 = 0xF2F5_2010;
const CASEFOLD: u32 = 0x4000_0000;

#[test]
fn only_a_casefold_answer_of_ext_and_f2fs_decides_a_linux_volume() {
    use CaseMode::{Both, Insensitive, Sensitive};
    for (magic, flags, expected) in [
        (Some(EXT), Some(0), Sensitive),
        (Some(EXT), Some(CASEFOLD), Insensitive),
        // Other inode flags beside it do not matter.
        (Some(EXT), Some(!CASEFOLD), Sensitive),
        (Some(EXT), None, Both),
        (Some(F2FS), Some(0), Sensitive),
        (Some(F2FS), Some(CASEFOLD), Insensitive),
        (Some(F2FS), None, Both),
        // xfs, tmpfs, btrfs and nfs, whatever they answer.
        (Some(0x5846_5342), Some(0), Both),
        (Some(0x0102_1994), Some(0), Both),
        (Some(0x9123_683E), Some(0), Both),
        (Some(0x6969), Some(0), Both),
        (None, Some(0), Both),
        (None, None, Both),
    ] {
        assert_eq!(
            classify_linux(magic, flags),
            expected,
            "{magic:?} {flags:?}"
        );
    }
}

#[test]
fn only_the_two_answers_of_fpathconf_decide_an_apple_volume() {
    assert_eq!(classify_apple(1), CaseMode::Sensitive);
    assert_eq!(classify_apple(0), CaseMode::Insensitive);
    assert_eq!(classify_apple(-1), CaseMode::Both);
    assert_eq!(classify_apple(2), CaseMode::Both);
}

/// `info/exclude` whose patterns differ in case from the names they are about.
fn excluding() -> Project {
    let project = Project::new();
    project.write(EXCLUDE, "/Private/\nNOTES.txt\n");
    project.write("private/f", "f");
    project.write("notes.txt", "n");
    project.write("kept", "k");
    project
}

/// A `!` pattern that differs in case from the name it brings back.
fn negating() -> Project {
    let project = Project::new();
    project.write("1/.gitignore", "*.log\n!KEEP.log\n");
    project.write("1/keep.log", "k");
    project.write("1/a.log", "a");
    project
}

/// A repository whose `private` directory is the root that is enumerated.
fn below_an_exclude(pattern: &str) -> Project {
    let project = Project::new();
    project.write(EXCLUDE, pattern);
    project.write("private/f", "f");
    project
}

/// A directory that a pattern of another case names, holding an ignore file that cannot be
/// read.
fn unreadable_below() -> Project {
    let project = Project::new();
    project.write(".gitignore", "/Secret/\n");
    project.write("secret/.gitignore", b"\xff\n");
    project
}

/// Both kinds of ignore file, at the root and below, all in another case than the names.
fn ignore_files() -> Project {
    let project = Project::new();
    project.write(".gitignore", "/Secret/\n*.LOG\n");
    project.write(".ignore", "TMP/\n");
    project.write("sub/.gitignore", "Cache\n");
    for file in ["a.log", "secret/f", "sub/cache/f", "tmp/f"] {
        project.write(file, "f");
    }
    project
}

fn assert_excluding_exact(found: &Enumeration) {
    assert_eq!(paths(found), ["kept", "notes.txt", "private/f"]);
    assert_eq!(listed(found), [(".git", ExcludeReason::GitEntry, true)]);
    assert_eq!(count(found, ExcludeReason::Ignored), 0);
}

fn assert_excluding_folded(found: &Enumeration) {
    assert_eq!(paths(found), ["kept"]);
    assert_eq!(
        listed(found),
        [
            (".git", ExcludeReason::GitEntry, true),
            ("notes.txt", ExcludeReason::Ignored, false),
            ("private", ExcludeReason::Ignored, true),
        ]
    );
    assert_eq!(count(found, ExcludeReason::Ignored), 2);
}

/// Neither log file is sent: the `!` pattern is not about `keep.log`, or does not count.
fn assert_negation_without_effect(found: &Enumeration) {
    assert_eq!(paths(found), ["1/.gitignore"]);
    assert_eq!(
        listed(found),
        [
            ("1/a.log", ExcludeReason::Ignored, false),
            ("1/keep.log", ExcludeReason::Ignored, false),
        ]
    );
    assert_eq!(count(found, ExcludeReason::Ignored), 2);
}

fn assert_root_refused(project: &Project) {
    assert_eq!(
        run_at(project.path("private")).unwrap_err(),
        EnumerateError::RootExcludedByRepo {
            pattern_source: project.path(EXCLUDE).to_str().unwrap().to_owned(),
        }
    );
}

fn assert_unreadable_directory_left_out(found: &Enumeration) {
    assert_eq!(paths(found), [".gitignore"]);
    assert_eq!(listed(found), [("secret", ExcludeReason::Ignored, true)]);
    assert_eq!(count(found, ExcludeReason::Ignored), 1);
}

fn assert_ignore_files_folded(found: &Enumeration) {
    assert_eq!(paths(found), [".gitignore", ".ignore", "sub/.gitignore"]);
    assert_eq!(
        listed(found),
        [
            ("a.log", ExcludeReason::Ignored, false),
            ("secret", ExcludeReason::Ignored, true),
            ("sub/cache", ExcludeReason::Ignored, true),
            ("tmp", ExcludeReason::Ignored, true),
        ]
    );
    assert_eq!(count(found, ExcludeReason::Ignored), 4);
}

fn mode_of(root: &Path) -> CaseMode {
    case::of(&File::open(root).unwrap())
}

/// A project for the walk to run over while names in another case come and go.
fn racing() -> Project {
    let project = Project::new();
    project.write(".gitignore", "*.LOG\n*.bak\n");
    project.write("a.log", "a");
    project.write("c.bak", "c");
    project.write("sub/.gitignore", "*.TMP\n");
    project.write("sub/b.tmp", "b");
    project
}

/// Runs `change` on a racing project after the mode was decided and the root was listed, before
/// the rules of `sub` are compiled, and checks that nothing differs from a run without it.
fn assert_race_changes_nothing(change: impl FnOnce(&Path) + 'static) {
    let calm = racing().run();
    let project = racing();
    let root = project.root.clone();
    hook::with(|hooks| {
        hooks.before_open = Some(("sub/.gitignore".to_owned(), Box::new(move || change(&root))));
    });

    let found = project.run();

    assert!(hook::with(|hooks| hooks.before_open.is_none()));
    assert_eq!(found.manifest.entries(), calm.manifest.entries());
    assert_eq!(listed(&found), listed(&calm));
    assert_eq!(found.excluded.counts, calm.excluded.counts);
}

fn empty(dir: &Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            std::fs::remove_dir_all(entry.path()).unwrap();
        } else {
            std::fs::remove_file(entry.path()).unwrap();
        }
    }
}

mod on_a_case_sensitive_volume {
    use super::*;

    /// Shows without the product that the volume of `dir` holds two files whose names differ
    /// only in case.
    fn assert_case_sensitive(dir: &Path) {
        let probe = dir.join("probe");
        std::fs::create_dir(&probe).unwrap();
        let [lower, upper] = ["case-probe", "CASE-PROBE"].map(|name| {
            File::create_new(probe.join(name))
                .expect("this test needs a case-sensitive volume")
                .metadata()
                .unwrap()
                .ino()
        });
        assert_ne!(lower, upper, "this test needs a case-sensitive volume");
        eprintln!("independent check: case-probe is inode {lower}, CASE-PROBE is inode {upper}");
        std::fs::remove_dir_all(probe).unwrap();
    }

    fn proven(project: Project) -> Project {
        assert_case_sensitive(&project.outer);
        let mode = mode_of(&project.root);
        eprintln!("case::of = {mode:?}");
        assert_eq!(mode, CaseMode::Sensitive);
        project
    }

    #[test]
    #[ignore = "needs a case-sensitive ext4 or f2fs temporary directory; CI runs it in its own step"]
    fn exclude_patterns_match_only_their_own_case() {
        assert_excluding_exact(&proven(excluding()).run());
    }

    #[test]
    #[ignore = "needs a case-sensitive ext4 or f2fs temporary directory; CI runs it in its own step"]
    fn a_negation_brings_back_only_its_own_case() {
        assert_negation_without_effect(&proven(negating()).run());
    }

    #[test]
    #[ignore = "needs a case-sensitive ext4 or f2fs temporary directory; CI runs it in its own step"]
    fn a_root_that_an_exclude_of_another_case_names_is_accepted() {
        let project = proven(below_an_exclude("/PRIVATE/\n"));

        let found = run_at(project.path("private")).unwrap();

        assert_eq!(paths(&found), ["f"]);
    }

    #[test]
    #[ignore = "needs a case-sensitive ext4 or f2fs temporary directory; CI runs it in its own step"]
    fn a_directory_that_a_pattern_of_another_case_names_is_entered() {
        assert_eq!(
            proven(unreadable_below()).error(),
            EnumerateError::IgnoreFile {
                path: "secret/.gitignore".to_owned(),
                problem: IgnoreProblem::NotUtf8 { line: 1 },
            }
        );
    }

    #[test]
    #[ignore = "needs a case-sensitive ext4 or f2fs temporary directory; CI runs it in its own step"]
    fn every_ignore_file_matches_only_its_own_case() {
        let found = proven(ignore_files()).run();

        assert_eq!(
            paths(&found),
            [
                ".gitignore",
                ".ignore",
                "a.log",
                "secret/f",
                "sub/.gitignore",
                "sub/cache/f",
                "tmp/f",
            ]
        );
        assert_eq!(count(&found, ExcludeReason::Ignored), 0);
    }

    #[test]
    #[ignore = "needs a case-sensitive ext4 or f2fs temporary directory; CI runs it in its own step"]
    fn the_mode_does_not_follow_the_names_in_the_root() {
        let project = proven(Project::new());
        project.write(".gitignore", "f\n");
        let other = project.path(".GITIGNORE");

        File::create_new(&other).unwrap();
        assert_eq!(mode_of(&project.root), CaseMode::Sensitive);
        std::fs::remove_file(&other).unwrap();
        std::fs::hard_link(project.path(".gitignore"), &other).unwrap();
        assert_eq!(mode_of(&project.root), CaseMode::Sensitive);
        empty(&project.root);
        assert_eq!(mode_of(&project.root), CaseMode::Sensitive);
    }

    #[test]
    #[ignore = "needs a case-sensitive ext4 or f2fs temporary directory; CI runs it in its own step"]
    fn names_of_another_case_made_during_the_walk_change_nothing() {
        proven(Project::new());

        assert_race_changes_nothing(|root| {
            std::fs::hard_link(root.join(".gitignore"), root.join(".GITIGNORE")).unwrap();
            File::create_new(root.join("A.LOG")).unwrap();
        });
    }
}

mod on_a_case_insensitive_volume {
    use super::*;

    fn proven(project: Project) -> Project {
        assert_case_insensitive(&project.root);
        assert_eq!(mode_of(&project.root), CaseMode::Insensitive);
        project
    }

    #[test]
    #[cfg_attr(
        not(target_vendor = "apple"),
        ignore = "needs a case-insensitive volume (APFS default)"
    )]
    fn exclude_patterns_match_any_case() {
        assert_excluding_folded(&proven(excluding()).run());
    }

    #[test]
    #[cfg_attr(
        not(target_vendor = "apple"),
        ignore = "needs a case-insensitive volume (APFS default)"
    )]
    fn a_negation_brings_back_any_case() {
        let found = proven(negating()).run();

        assert_eq!(paths(&found), ["1/.gitignore", "1/keep.log"]);
        assert_eq!(listed(&found), [("1/a.log", ExcludeReason::Ignored, false)]);
        assert_eq!(count(&found, ExcludeReason::Ignored), 1);
    }

    #[test]
    #[cfg_attr(
        not(target_vendor = "apple"),
        ignore = "needs a case-insensitive volume (APFS default)"
    )]
    fn a_root_that_an_exclude_of_another_case_names_is_refused() {
        assert_root_refused(&proven(below_an_exclude("/PRIVATE/\n")));
    }

    #[test]
    #[cfg_attr(
        not(target_vendor = "apple"),
        ignore = "needs a case-insensitive volume (APFS default)"
    )]
    fn a_directory_that_a_pattern_of_another_case_names_is_not_entered() {
        assert_unreadable_directory_left_out(&proven(unreadable_below()).run());
    }

    #[test]
    #[cfg_attr(
        not(target_vendor = "apple"),
        ignore = "needs a case-insensitive volume (APFS default)"
    )]
    fn every_ignore_file_matches_any_case() {
        assert_ignore_files_folded(&proven(ignore_files()).run());
    }

    #[test]
    #[cfg_attr(
        not(target_vendor = "apple"),
        ignore = "needs a case-insensitive volume (APFS default)"
    )]
    fn the_mode_does_not_follow_the_names_in_the_root() {
        let project = proven(Project::new());
        project.write("Entry", "e");

        std::fs::remove_file(project.path("Entry")).unwrap();
        project.write("ENTRY", "e");
        assert_eq!(mode_of(&project.root), CaseMode::Insensitive);
        empty(&project.root);
        assert_eq!(mode_of(&project.root), CaseMode::Insensitive);
    }

    #[test]
    #[cfg_attr(
        not(target_vendor = "apple"),
        ignore = "needs a case-insensitive volume (APFS default)"
    )]
    fn names_of_another_case_made_during_the_walk_change_nothing() {
        proven(Project::new());

        assert_race_changes_nothing(|root| {
            std::fs::remove_file(root.join(".gitignore")).unwrap();
            std::fs::write(root.join(".GITIGNORE"), "*\n").unwrap();
        });
    }
}

/// The volume is not known. The mode is set by the hook, so these run on every Unix.
mod read_both_ways {
    use super::*;

    fn read_both_ways(project: Project) -> Project {
        hook::with(|hooks| hooks.case_mode = Some(CaseMode::Both));
        project
    }

    #[test]
    fn what_either_reading_excludes_is_not_sent() {
        assert_excluding_folded(&read_both_ways(excluding()).run());
    }

    #[test]
    fn a_negation_must_bring_the_name_back_in_both_readings() {
        assert_negation_without_effect(&read_both_ways(negating()).run());
    }

    #[test]
    fn a_root_that_either_reading_excludes_is_refused() {
        for pattern in ["/PRIVATE/\n", "/private/\n"] {
            assert_root_refused(&read_both_ways(below_an_exclude(pattern)));
        }
    }

    #[test]
    fn a_directory_that_either_reading_excludes_is_not_entered() {
        assert_unreadable_directory_left_out(&read_both_ways(unreadable_below()).run());
    }

    #[test]
    fn every_ignore_file_is_read_both_ways() {
        assert_ignore_files_folded(&read_both_ways(ignore_files()).run());
    }

    #[test]
    fn each_reading_goes_through_all_rule_sources_on_its_own() {
        // Given: ignoring case, the `.ignore` file brings `keep.log` back and ends the matter;
        // with case it says nothing, and the `.gitignore` below it excludes the file.
        let project = read_both_ways(Project::new());
        project.write(".ignore", "!KEEP.log\n");
        project.write(".gitignore", "*.log\n");
        project.write("keep.log", "k");
        // When
        let found = project.run();
        // Then
        assert_eq!(paths(&found), [".gitignore", ".ignore"]);
        assert_eq!(
            listed(&found),
            [("keep.log", ExcludeReason::Ignored, false)]
        );
        assert_eq!(count(&found, ExcludeReason::Ignored), 1);
    }

    #[test]
    fn a_line_counts_once_although_two_matchers_are_built_from_it() {
        let project = read_both_ways(Project::new());
        project.write(".gitignore", "aaaa\n");

        project.try_run(&Limits::PROVISIONAL).unwrap();

        assert_eq!(
            hook::with(|hooks| hooks.pattern_lines.get(".gitignore").copied()),
            Some(1)
        );
    }
}
