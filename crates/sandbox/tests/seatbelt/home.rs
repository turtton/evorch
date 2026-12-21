//! The private HOME, TMPDIR and the links that stand for HOME mirrors and tool
//! caches, with real compiled profiles (ADR 0052, step 7).

use std::{fs, path::PathBuf, process::Command};

use sandbox::{CommandSpec, LivePaths, PathAccess, Sandbox, SandboxError};

use super::{Fixture, assert_cases, case, detect};

/// The host HOME of a re-executed test: `None` in the parent, which runs the
/// test `name` again in a child whose `HOME` is a fresh fixture directory and
/// checks that it passed. Only the child sees the fixture HOME, so parallel
/// tests never change the process environment and none links the real HOME.
fn fixture_home(name: &str) -> Option<PathBuf> {
    const FIXTURE: &str = "EVORCH_SEATBELT_HOME_FIXTURE";
    if let Some(home) = std::env::var_os(FIXTURE) {
        return Some(PathBuf::from(home).canonicalize().unwrap());
    }
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            &format!("home::{name}"),
            "--nocapture",
        ])
        .env(FIXTURE, home.path())
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "the fixture-HOME run of {name} failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    None
}

// Given: a sandboxed shell / When: it reads its environment and writes to HOME, TMPDIR and a fixed
// `/tmp` path / Then: HOME is `$TMPDIR/home` with the Cargo and rustup homes in it, the output
// directory defaults to the scratch, the private Cargo binaries end PATH, HOME and TMPDIR are
// writable, and `/tmp` is not, so such a write fails instead of landing in the scratch.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn home_and_tmpdir_are_real_scratch_paths_and_a_fixed_tmp_path_is_refused() {
    let fixture = Fixture::new();
    let sandbox = detect(fixture.boundary(&fixture.dir("w")));
    let probe = format!("evorch-seatbelt-probe-{}", std::process::id());
    assert_cases(
        &sandbox,
        &[],
        &[
            case("HOME", r#"test "$HOME" = "$TMPDIR/home""#, true),
            case("CARGO_HOME", r#"test "$CARGO_HOME" = "$HOME/.cargo""#, true),
            case(
                "RUSTUP_HOME",
                r#"test "$RUSTUP_HOME" = "$HOME/.rustup""#,
                true,
            ),
            case("output", r#"test "$EVORCH_OUTPUT_DIR" = "$TMPDIR""#, true),
            case(
                "PATH",
                r#"case "$PATH" in *":$HOME/.cargo/bin") true;; *) false;; esac"#,
                true,
            ),
            case("write HOME", r#"echo x > "$HOME/new""#, true),
            case("write TMPDIR", r#"echo x > "$TMPDIR/new""#, true),
            case("write /tmp", format!("echo x > /tmp/{probe}"), false),
            case(
                "write /private/tmp",
                format!("echo x > /private/tmp/{probe}"),
                false,
            ),
        ],
    );
    assert!(!PathBuf::from("/tmp").join(&probe).exists());
}

// Given: a read-write allowed directory below the host HOME and a Cargo registry cache / When: a
// sandboxed shell uses them through the private HOME and tries to move, delete or replace the links
// and their parents / Then: the links reach the host paths with the access of those paths, the
// links and their parents cannot be changed, and entries next to them can still be created.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn home_links_reach_their_host_paths_and_cannot_be_changed() {
    let Some(home) = fixture_home("home_links_reach_their_host_paths_and_cannot_be_changed") else {
        return;
    };
    let fixture = Fixture::new();
    let project = fixture.dir(home.join("proj"));
    let index = fixture.dir(home.join(".cargo/registry/index"));
    for access in [PathAccess::ReadWrite, PathAccess::ReadOnly] {
        let writable = access == PathAccess::ReadWrite;
        let sandbox = detect(
            fixture
                .boundary(&fixture.dir("w"))
                .cargo_cache(home.join(".cargo"))
                .with_allowed(LivePaths::new(vec![project.clone()]), access),
        );
        assert_cases(
            &sandbox,
            &[],
            &[
                case("read the mirror", r#"cat "$HOME/proj/f""#, true),
                case("write the mirror", r#"echo x > "$HOME/proj/new""#, writable),
                case(
                    "read the cache",
                    r#"cat "$HOME/.cargo/registry/index/f""#,
                    true,
                ),
                case(
                    "write the cache",
                    r#"echo x > "$HOME/.cargo/registry/index/new""#,
                    false,
                ),
                case("delete a link", r#"rm "$HOME/proj""#, false),
                case("rename a link", r#"mv "$HOME/proj" "$HOME/moved""#, false),
                case("replace a link", r#"ln -sfn /etc "$HOME/proj""#, false),
                case(
                    "rename a parent",
                    r#"mv "$HOME/.cargo/registry" "$HOME/.cargo/moved""#,
                    false,
                ),
                case(
                    "rename the top parent",
                    r#"mv "$HOME/.cargo" "$HOME/moved""#,
                    false,
                ),
                case(
                    "create next to a link",
                    r#"echo x > "$HOME/.cargo/registry/new""#,
                    true,
                ),
                case("create in HOME", r#"mkdir "$HOME/other-$$""#, true),
            ],
        );
        assert_eq!(project.join("new").exists(), writable);
        assert!(!index.join("new").exists());
        let _ = fs::remove_file(project.join("new"));
    }
}

// Given: the host's whole `~/.cargo` declared as a read-only allowed directory / When: two commands
// are wrapped one after the other, the first running Cargo's home as its own / Then: both read the
// host's Cargo home through the one link that replaces the private `.cargo`, and neither writes it.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn an_allowed_cargo_home_is_linked_in_place_of_the_private_one() {
    let Some(home) = fixture_home("an_allowed_cargo_home_is_linked_in_place_of_the_private_one")
    else {
        return;
    };
    let fixture = Fixture::new();
    let cargo = fixture.dir(home.join(".cargo"));
    let sandbox = detect(
        fixture
            .boundary(&fixture.dir("w"))
            .cargo_cache(&cargo)
            .with_allowed(LivePaths::new(vec![cargo.clone()]), PathAccess::ReadOnly),
    );
    for _ in 0..2 {
        assert_cases(
            &sandbox,
            &[],
            &[
                case("read through CARGO_HOME", r#"cat "$CARGO_HOME/f""#, true),
                case(
                    "write the host home",
                    r#"echo x > "$CARGO_HOME/new""#,
                    false,
                ),
            ],
        );
    }
    assert!(!cargo.join("new").exists());
}

// Given: the layout of `explicit_mirrors_win_over_custom_cache_aliases`: a custom Cargo home whose
// registry sources alias `~/.cargo/registry/src`, and an allowed directory below the real one /
// When: a command is wrapped / Then: the wrap is refused before anything runs, naming the two
// aliases, since one link cannot give a subtree of an alias another source.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn an_overlay_layout_of_mirrors_and_caches_is_refused_before_launch() {
    let Some(home) =
        fixture_home("an_overlay_layout_of_mirrors_and_caches_is_refused_before_launch")
    else {
        return;
    };
    let fixture = Fixture::new();
    let custom = home.join("custom");
    fixture.dir(custom.join("registry/src/sub/deep"));
    let inner = fixture.dir(home.join(".cargo/registry/src/sub"));
    let sandbox = detect(
        fixture
            .boundary(&fixture.dir("w"))
            .cargo_cache(&custom)
            .with_allowed(LivePaths::new(vec![inner]), PathAccess::ReadWrite),
    );
    let result = sandbox.wrap(CommandSpec {
        program: "/usr/bin/true".to_owned(),
        args: Vec::new(),
        cwd: None,
        extra_env: Vec::new(),
    });
    let Err(SandboxError::InvalidSpec { detail }) = result else {
        panic!("an overlay layout was wrapped: {result:?}");
    };
    assert!(
        detail.contains("~/.cargo/registry/src/sub") && detail.contains("cannot overlay"),
        "{detail}"
    );
}
