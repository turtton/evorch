//! The Homebrew prefix as a read-only system region with its `var/` excluded,
//! and the opt-out (ADR 0052, owner decision 3), with real compiled profiles.
//! The hosted macOS runner has Homebrew; these cases fail without it.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use sandbox::{PathAccess, set_homebrew_regions};

use super::{Fixture, assert_cases, case, detect};

const PREFIX: &str = if cfg!(target_arch = "aarch64") {
    "/opt/homebrew"
} else {
    "/usr/local"
};

fn prefix() -> PathBuf {
    let prefix = PathBuf::from(PREFIX);
    assert!(
        prefix.join("bin/brew").exists(),
        "these cases need Homebrew at {PREFIX}, as on the hosted macOS runner"
    );
    assert!(
        std::fs::read_dir(prefix.join("var")).is_ok(),
        "the positive control: the host lists {PREFIX}/var"
    );
    prefix
}

// Given: Homebrew at its prefix / When: a boundary is built and a sandboxed shell uses the prefix /
// Then: the prefix is a read-only system region and its `var/` an excluded one, for the file-tool
// check as well; a Homebrew tool runs, nothing under the prefix can be written, and `var/` cannot
// be listed or read.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn the_homebrew_prefix_is_readable_and_its_var_is_not() {
    let prefix = prefix();
    let fixture = Fixture::new();
    let workspace = fixture.dir("w");
    let boundary = fixture.boundary(&workspace);
    let regions = boundary.regions();
    let prefix_at = regions
        .iter()
        .position(|region| region.path == prefix && region.access == Some(PathAccess::ReadOnly))
        .expect("the prefix is a read-only region");
    assert_eq!(regions[prefix_at + 1].path, prefix.join("var"));
    assert_eq!(regions[prefix_at + 1].access, None);
    assert_eq!(
        boundary.access(&prefix.join("bin")),
        Some(PathAccess::ReadOnly)
    );
    assert_eq!(boundary.access(&prefix.join("var/anything")), None);
    let sandbox = detect(boundary);
    assert_cases(
        &sandbox,
        &[&prefix],
        &[
            case("list the prefix", r#"ls "$1/bin""#, true),
            case(
                "run a Homebrew tool",
                r#"test "$("$1/bin/brew" --prefix)" = "$1""#,
                true,
            ),
            case(
                "write under the prefix",
                r#"touch "$1/evorch-seatbelt-probe""#,
                false,
            ),
            case("list var", r#"ls "$1/var""#, false),
            case(
                "read below var",
                r#"find "$1/var" -type f -maxdepth 3 | head -1 | grep -q ."#,
                false,
            ),
        ],
    );
}

// Given: the opt-out set before the first boundary of a process / When: a sandboxed shell lists the
// prefix / Then: the prefix is no region and cannot be listed. It runs in a child process, since
// the choice holds for the whole process.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn the_opt_out_removes_the_homebrew_prefix() {
    const CHILD: &str = "EVORCH_SEATBELT_HOMEBREW_OPT_OUT";
    let prefix = prefix();
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "homebrew::the_opt_out_removes_the_homebrew_prefix",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "the opt-out run failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    assert!(set_homebrew_regions(false));
    let fixture = Fixture::new();
    let workspace = fixture.dir("w");
    let boundary = fixture.boundary(&workspace);
    assert!(
        !boundary
            .regions()
            .iter()
            .any(|region| region.path.starts_with(&prefix))
    );
    assert_eq!(boundary.access(&prefix.join("bin")), None);
    assert!(
        !set_homebrew_regions(true),
        "the choice holds for the process"
    );
    let sandbox = detect(boundary);
    assert_cases(
        &sandbox,
        &[Path::new(PREFIX)],
        &[case("list the prefix", r#"ls "$1/bin""#, false)],
    );
}
