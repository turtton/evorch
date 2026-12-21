//! Representative workloads under a real profile, with the host's forwarded
//! PATH and its real tool caches (ADR 0052, step 7).

use std::{fs, path::Path};

use sandbox::SandboxBoundary;

use super::{Fixture, detect, run, sandboxed_shell};

/// The boundary of an ordinary run: the workspace, a scratch, and the host's
/// own Cargo and rustup caches, linked into the private HOME. A Homebrew
/// rustup (the hosted runner's Cargo) is reached through the Homebrew region.
fn ordinary(fixture: &Fixture, workspace: &Path) -> SandboxBoundary {
    SandboxBoundary::new(workspace.to_owned()).with_scratch(fixture.dir("scratch"))
}

fn assert_runs(fixture: &Fixture, workspace: &Path, label: &str, script: &str) -> String {
    let sandbox = detect(ordinary(fixture, workspace));
    let output = run(sandboxed_shell(
        &sandbox,
        script,
        &[workspace.to_str().unwrap().to_owned()],
    ));
    assert!(
        output.status.success(),
        "{label} failed under the profile ({:?}):\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

// Given: a workspace / When: git, found on the forwarded PATH, creates a repository and commits in
// it / Then: both work under the profile.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn git_works_in_the_workspace() {
    let fixture = Fixture::new();
    let workspace = fixture.dir("w");
    assert_runs(
        &fixture,
        &workspace,
        "git",
        r#"set -e; cd "$1"; git init -q; git -c user.name=t -c user.email=t@example.com commit -q --allow-empty -m m; git log --oneline | grep -q m"#,
    );
}

// Given: a crate without dependencies in the workspace / When: the Cargo found on the forwarded
// PATH (a rustup proxy or a Nix devShell's) builds and tests it, linking with the host's compiler
// driver / Then: the build and the test pass, with the rustup settings and toolchains reached
// through the private HOME's links.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn cargo_builds_and_tests_a_crate_in_the_workspace() {
    let fixture = Fixture::new();
    let workspace = fixture.dir("w");
    let krate = workspace.join("probe");
    fs::create_dir_all(krate.join("src")).unwrap();
    fs::write(
        krate.join("Cargo.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        krate.join("src/lib.rs"),
        "pub fn two() -> u8 { 2 }\n#[test]\nfn adds() { assert_eq!(two(), 2); }\n",
    )
    .unwrap();
    assert_runs(
        &fixture,
        &workspace,
        "cargo",
        r#"set -e; cd "$1/probe"; cargo build --offline -q; cargo test --offline -q"#,
    );
}

// Given: a C source in the scratch / When: the Command Line Tools compiler driver `/usr/bin/cc`
// (an `xcrun` shim) compiles and links it, and the program runs / Then: all three work under the
// profile.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn the_command_line_tools_compiler_builds_and_runs_a_program() {
    let fixture = Fixture::new();
    let workspace = fixture.dir("w");
    assert_runs(
        &fixture,
        &workspace,
        "cc",
        r#"set -e; printf 'int main(void) { return 0; }\n' > "$TMPDIR/m.c"; /usr/bin/cc "$TMPDIR/m.c" -o "$TMPDIR/m"; "$TMPDIR/m""#,
    );
}

// Given: a scratch / When: `make`, an `xcrun` shim, runs / Then: it prints no cache error and its
// cache lands in the scratch, not in the host's per-user temporary directory.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn the_xcrun_shims_cache_into_the_scratch() {
    let fixture = Fixture::new();
    let workspace = fixture.dir("w");
    let sandbox = detect(ordinary(&fixture, &workspace));
    let output = run(sandboxed_shell(
        &sandbox,
        r#"/usr/bin/make --version > /dev/null && test -e "$TMPDIR/xcrun_db" && test "$xcrun_db" = "$TMPDIR/xcrun_db""#,
        &[],
    ));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{:?}: {stderr}", output.status);
    assert!(!stderr.contains("cache file"), "{stderr}");
}
