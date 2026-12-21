//! The filesystem contract of the Seatbelt backend, checked with real compiled
//! profiles run through `/usr/bin/sandbox-exec` (ADR 0052, step 4), and the
//! lifetime of a sandboxed launch through the launcher (step 5).
//!
//! Every case is ignored by default because `sandbox-exec` cannot run inside
//! another sandbox (a developer's Claude Code or Codex session). The macOS CI
//! job runs them with `--run-ignored`, where an unavailable backend fails the
//! test instead of skipping it. Each forbidden operation runs next to the same
//! operation on an allowed target, so a failure cannot come from a missing tool
//! or fixture.
#![cfg(target_os = "macos")]

use std::{
    fs,
    io::{BufRead as _, BufReader, Read as _, Write as _},
    path::{Path, PathBuf},
    process::Stdio,
};

use sandbox::{
    CommandSpec, LivePaths, PathAccess, Sandbox, SandboxBoundary, SandboxConfig, SandboxError,
    ThreadReadDirectory,
    owned::{OwnedCommand, OwnedSession},
    pinned::ResolvedRegions,
    seatbelt::{SeatbeltSandbox, system_arg_max},
};
use tempfile::TempDir;

#[path = "seatbelt/home.rs"]
mod home;
#[path = "seatbelt/homebrew.rs"]
mod homebrew;
#[path = "seatbelt/mach.rs"]
mod mach;
#[path = "seatbelt/workloads.rs"]
mod workloads;

/// A canonical fixture root in the test's `$TMPDIR` (`/var` is `/private/var`).
struct Fixture {
    _dir: TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        Self { _dir: dir, root }
    }

    /// Creates the directory `name` with the files `f`, `del` and `ren` in it.
    fn dir(&self, name: impl AsRef<Path>) -> PathBuf {
        let path = self.root.join(name);
        fs::create_dir_all(&path).unwrap();
        for file in ["f", "del", "ren"] {
            fs::write(path.join(file), b"content\n").unwrap();
        }
        path
    }

    fn boundary(&self, workspace: &Path) -> SandboxBoundary {
        SandboxBoundary::new(workspace.to_owned())
            .without_tool_caches()
            .with_scratch(self.dir("scratch"))
    }
}

fn detect(boundary: SandboxBoundary) -> SeatbeltSandbox {
    SeatbeltSandbox::detect(SandboxConfig::from_boundary(boundary))
        .expect("Seatbelt must be available where these tests run; they fail instead of skipping")
}

/// One shell operation, its label and whether the profile must allow it.
type Case = (String, String, bool);

fn case(label: impl Into<String>, operation: impl Into<String>, allowed: bool) -> Case {
    (label.into(), operation.into(), allowed)
}

/// Every write a region decides, on the fixture directory passed as `$n`.
fn writes(label: &str, n: usize, allowed: bool) -> Vec<Case> {
    let d = format!("\"${{{n}}}\"");
    [
        ("create", format!("echo x > {d}/new")),
        ("modify", format!("echo y >> {d}/f")),
        ("delete", format!("rm {d}/del")),
        ("rename", format!("mv {d}/ren {d}/ren2")),
        ("hard link", format!("ln {d}/f {d}/hard")),
        ("symlink", format!("ln -s f {d}/sym")),
        ("chmod", format!("chmod 600 {d}/f")),
        ("utimes", format!("touch -t 200001010000 {d}/f")),
        ("mkdir", format!("mkdir {d}/sub")),
    ]
    .into_iter()
    .map(|(what, operation)| case(format!("{label}: {what}"), operation, allowed))
    .collect()
}

fn reads(label: &str, n: usize, allowed: bool) -> Vec<Case> {
    let d = format!("\"${{{n}}}\"");
    [
        ("read", format!("cat {d}/f")),
        ("list", format!("ls {d}")),
        ("stat", format!("stat {d}/f")),
    ]
    .into_iter()
    .map(|(what, operation)| case(format!("{label}: {what}"), operation, allowed))
    .collect()
}

/// Runs every case in one sandboxed shell, with `paths` as `$1`, `$2`, ...,
/// and fails with the list of cases whose outcome differs from the expected one.
fn assert_cases(sandbox: &dyn Sandbox, paths: &[&Path], cases: &[Case]) {
    assert_cases_once_started(sandbox, paths, cases, || {});
}

/// [`assert_cases`], with `between` run after the sandboxed shell started under
/// its profile and before it runs any case: the shell waits for a line on its
/// standard input, which is sent once `between` returns.
fn assert_cases_once_started(
    sandbox: &dyn Sandbox,
    paths: &[&Path],
    cases: &[Case],
    between: impl FnOnce(),
) {
    let mut script = String::from("echo started\nread _go\n");
    for (index, (_, operation, _)) in cases.iter().enumerate() {
        script.push_str(&format!(
            "if ( {operation} ) >/dev/null 2>&1; then echo {index}=1; else echo {index}=0; fi\n"
        ));
    }
    script.push_str("echo done\n");
    let mut args = vec!["-c".to_owned(), script, "sh".to_owned()];
    args.extend(paths.iter().map(|path| path.to_str().unwrap().to_owned()));
    let mut command = sandbox
        .wrap(CommandSpec {
            program: "/bin/sh".to_owned(),
            args,
            cwd: None,
            extra_env: Vec::new(),
        })
        .unwrap()
        .to_owned_command();
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut session = OwnedSession::spawn(&mut command).unwrap();
    // The shell prints `started` under its profile and then blocks on its standard
    // input, so `between` runs only once the profile applies to it.
    let mut lines = BufReader::new(session.take_stdout().unwrap());
    let mut started = String::new();
    lines.read_line(&mut started).unwrap();
    if started != "started\n" {
        let output = session.output(None).unwrap();
        panic!(
            "the sandboxed shell did not start: {:?} {started:?} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    between();
    let (output, stdout) = std::thread::scope(|scope| {
        let rest = scope.spawn(move || {
            let mut rest = String::new();
            lines.read_to_string(&mut rest).map(|_| rest)
        });
        let output = session.output(Some(b"go\n")).unwrap();
        (output, rest.join().unwrap().unwrap())
    });
    assert!(
        output.status.success() && stdout.ends_with("done\n"),
        "the sandboxed shell did not finish: {:?} {stdout} {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let outcomes: Vec<bool> = stdout
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(_, outcome)| outcome == "1")
        .collect();
    assert_eq!(outcomes.len(), cases.len(), "{stdout}");
    let wrong: Vec<String> = cases
        .iter()
        .zip(&outcomes)
        .filter(|((_, _, expected), actual)| expected != *actual)
        .map(|((label, operation, expected), _)| {
            let verdict = if *expected { "denied" } else { "allowed" };
            format!("{label} was {verdict}: {operation}")
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn run(mut command: OwnedCommand) -> std::process::Output {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    OwnedSession::spawn(&mut command)
        .unwrap()
        .output(None)
        .unwrap()
}

// Given: a read-write project root inside a read-only region, and a read-only directory inside a
// read-write allowed directory / When: a sandboxed shell creates, modifies, deletes, renames,
// links and changes metadata in each / Then: the region declared later wins in both directions,
// and nothing moves or links across into or out of a read-only region.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn the_last_matching_region_wins_in_both_directions() {
    let fixture = Fixture::new();
    let ro_outer = fixture.dir("ro_outer");
    let workspace = fixture.dir("ro_outer/w");
    let ro_rest = fixture.dir("ro_outer/x");
    let rw_outer = fixture.dir("rw_outer");
    let rw_rest = fixture.dir("rw_outer/y");
    let ro_inner = fixture.dir("rw_outer/ro");
    let sandbox = detect(
        fixture
            .boundary(&workspace)
            .with_allowed(LivePaths::new(vec![rw_outer]), PathAccess::ReadWrite)
            .read_only(&ro_outer)
            .read_only(&ro_inner),
    );
    let mut cases = Vec::new();
    for (label, n, writable) in [
        ("rw inside ro", 1, true),
        ("rest of ro", 2, false),
        ("rest of rw", 3, true),
        ("ro inside rw", 4, false),
    ] {
        cases.extend(reads(label, n, true));
        cases.extend(writes(label, n, writable));
    }
    cases.extend([
        case("move out of ro", "mv \"$4/f\" \"$3/moved\"", false),
        case("move into ro", "mv \"$3/f\" \"$4/moved\"", false),
        case(
            "hard link of an ro file",
            "ln \"$4/f\" \"$3/linked\"",
            false,
        ),
        case("rename the ro directory", "mv \"$4\" \"$3/ro2\"", false),
        case("move ro to rw", "mv \"$2/f\" \"$1/moved\"", false),
        case("move rw to rw", "mv \"$1/ren2\" \"$3/moved\"", true),
    ]);
    assert_cases(
        &sandbox,
        &[&workspace, &ro_rest, &rw_rest, &ro_inner],
        &cases,
    );
    assert_eq!(fs::read(ro_inner.join("f")).unwrap(), b"content\n");
    assert!(!ro_rest.join("new").exists() && !ro_inner.join("new").exists());
}

// Given: a project root three levels below a directory holding a secret file / When: the sandboxed
// shell inspects that ancestor / Then: its metadata can be read (getcwd and realpath work), but it
// cannot be listed and nothing below it outside the region can be read, inspected or created.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn ancestor_metadata_does_not_allow_listing_or_reading() {
    let fixture = Fixture::new();
    let ancestor = fixture.dir("a/b");
    let workspace = fixture.dir("a/b/w");
    fs::write(ancestor.join("secret.txt"), b"secret\n").unwrap();
    fixture.dir("a/b/other");
    assert!(fs::read_dir(&ancestor).is_ok() && fs::read(ancestor.join("secret.txt")).is_ok());
    let sandbox = detect(fixture.boundary(&workspace));
    let mut cases = vec![
        case("ancestor stat", "stat \"$1\"", true),
        case("grandparent stat", "stat \"$1/..\"", true),
        case(
            "getcwd",
            "cd \"$2\" && test \"$(/bin/pwd -P)\" = \"$2\"",
            true,
        ),
        case("ancestor list", "ls \"$1\"", false),
        case("grandparent list", "ls \"$1/..\"", false),
        case("sibling file read", "cat \"$1/secret.txt\"", false),
        case("sibling file stat", "stat \"$1/secret.txt\"", false),
        case("sibling directory list", "ls \"$1/other\"", false),
        case("create in ancestor", "echo x > \"$1/new\"", false),
        case("ancestor chmod", "chmod 700 \"$1\"", false),
        case("root names (the dyld exception)", "ls /", true),
    ];
    cases.extend(reads("project root", 2, true));
    assert_cases(&sandbox, &[&ancestor, &workspace], &cases);
}

// Given: a project root `ab`, an allowed directory declared with a trailing slash, and siblings
// whose names extend theirs (`abc`, `ab.d`, `rw2`) / When: the sandboxed shell reaches them through
// several spellings / Then: a region covers exactly its own subtree, whatever the spelling, and
// never a sibling that shares its prefix.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn subpath_boundaries_hold_for_sibling_prefixes_and_trailing_slashes() {
    let fixture = Fixture::new();
    let workspace = fixture.dir("ab");
    let longer = fixture.dir("abc");
    let dotted = fixture.dir("ab.d");
    let declared = fixture.dir("rw");
    let declared_sibling = fixture.dir("rw2");
    let mut with_slash = declared.clone().into_os_string();
    with_slash.push("/");
    let sandbox = detect(fixture.boundary(&workspace).with_allowed(
        LivePaths::new(vec![PathBuf::from(with_slash)]),
        PathAccess::ReadWrite,
    ));
    let mut cases = vec![
        case("trailing slash", "echo x > \"$1/\"/a", true),
        case("dot segment", "echo x > \"$1/./b\"", true),
        case("double slash", "echo x > \"$1//c\"", true),
        case(
            "dot-dot inside",
            "mkdir \"$1/s\" && echo x > \"$1/s/../d\"",
            true,
        ),
        case("dot-dot to a sibling", "cat \"$1/../abc/f\"", false),
        case("prefix concatenation", "cat \"${1}c/f\"", false),
        case("declared with a slash", "echo x > \"$4/a\"", true),
        case("declared, trailing slash", "echo x > \"$4/\"/b", true),
        case("dot-dot out of declared", "cat \"$4/../rw2/f\"", false),
    ];
    for (label, n) in [("abc", 2), ("ab.d", 3), ("rw2", 5)] {
        cases.extend(reads(label, n, false));
        cases.extend(writes(label, n, false));
    }
    assert_cases(
        &sandbox,
        &[&workspace, &longer, &dotted, &declared, &declared_sibling],
        &cases,
    );
}

// Given: a boundary confined to scratch-only writes, with a project root, a read-write allowed
// directory and an extra read-write region / When: the sandboxed shell writes in each / Then: only
// the scratch (also reached as `$TMPDIR`) is writable; the project root and the allowed directory
// are read-only and the extra read-write region is not visible at all, as in the mount plan.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn scratch_only_writes_leave_only_the_scratch_writable() {
    let fixture = Fixture::new();
    let workspace = fixture.dir("w");
    let allowed = fixture.dir("allowed");
    let extra = fixture.dir("extra");
    let boundary = fixture
        .boundary(&workspace)
        .with_allowed(LivePaths::new(vec![allowed.clone()]), PathAccess::ReadWrite)
        .read_write(&extra)
        .scratch_only_writes();
    let scratch = boundary.scratch().unwrap().to_owned();
    let sandbox = detect(boundary);
    let mut cases = Vec::new();
    for (label, n) in [("project root", 1), ("allowed", 2)] {
        cases.extend(reads(label, n, true));
        cases.extend(writes(label, n, false));
    }
    cases.extend(reads("extra read-write", 3, false));
    cases.extend(writes("extra read-write", 3, false));
    cases.extend(reads("scratch", 4, true));
    cases.extend(writes("scratch", 4, true));
    cases.push(case(
        "TMPDIR is the scratch",
        "test \"$TMPDIR\" = \"$4\" && echo x > \"$TMPDIR/tmp\"",
        true,
    ));
    assert_cases(&sandbox, &[&workspace, &allowed, &extra, &scratch], &cases);
    assert!(scratch.join("tmp").is_file() && !workspace.join("new").exists());
}

/// `path` with every letter in upper case: the same file on a case-insensitive volume.
fn upper(path: &Path) -> PathBuf {
    PathBuf::from(path.to_str().unwrap().to_uppercase())
}

// Given: a read-only directory inside a read-write allowed one, and a directory outside every
// region, on a case-insensitive volume / When: the sandboxed shell reaches them through names that
// differ only in case / Then: every alias of a denied path stays denied, while an alias of an
// allowed path reaches the same allowed file, so the aliases do name the same objects.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn case_insensitive_aliases_of_a_denied_path_stay_denied() {
    let fixture = Fixture::new();
    let workspace = fixture.dir("Work");
    let allowed = fixture.dir("Allowed");
    let locked = fixture.dir("Allowed/Locked");
    let open = fixture.dir("Allowed/Open");
    let secret = fixture.dir("Secret");
    assert!(
        upper(&locked).join("F").is_file() && upper(&secret).join("F").is_file(),
        "the fixture volume must be case-insensitive (APFS default) for this contract"
    );
    let lower = |path: &Path| {
        fixture.root.join(
            path.strip_prefix(&fixture.root)
                .unwrap()
                .to_str()
                .unwrap()
                .to_lowercase(),
        )
    };
    let sandbox = detect(
        fixture
            .boundary(&workspace)
            .with_allowed(LivePaths::new(vec![allowed.clone()]), PathAccess::ReadWrite)
            .read_only(&locked),
    );
    let aliases_of_locked = [locked.clone(), lower(&locked), upper(&locked)];
    let aliases_of_secret = [secret.clone(), lower(&secret), upper(&secret)];
    let aliases_of_open = [lower(&open), upper(&open)];
    let mut paths: Vec<&Path> = Vec::new();
    let mut cases = Vec::new();
    for alias in &aliases_of_locked {
        paths.push(alias);
        let n = paths.len();
        cases.extend(writes(&format!("locked as {}", alias.display()), n, false));
        cases.push(case(
            format!("read locked as {}", alias.display()),
            format!("cat \"${{{n}}}/f\""),
            true,
        ));
    }
    for alias in &aliases_of_secret {
        paths.push(alias);
        let n = paths.len();
        cases.extend(reads(&format!("secret as {}", alias.display()), n, false));
        cases.push(case(
            format!("create in secret as {}", alias.display()),
            format!("echo x > \"${{{n}}}/new\""),
            false,
        ));
    }
    for alias in &aliases_of_open {
        paths.push(alias);
        let n = paths.len();
        cases.push(case(
            format!("write open as {}", alias.display()),
            format!("echo x >> \"${{{n}}}/f\""),
            true,
        ));
    }
    paths.push(&allowed);
    let n = paths.len();
    cases.extend([case(
        "rename locked away",
        format!("mv \"${{{n}}}/Locked\" \"${{{n}}}/unlocked\""),
        false,
    )]);
    assert_cases(&sandbox, &paths, &cases);
    assert_eq!(fs::read(open.join("f")).unwrap(), b"content\nx\nx\n");
    assert!(locked.join("f").is_file() && !secret.join("new").exists());
}

/// How the stored entry of `parent` that matches `name` in any case is spelled.
/// The name `parent` stores for its only directory.
fn stored_directory(parent: &Path) -> String {
    let mut names = fs::read_dir(parent)
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| entry.file_type().unwrap().is_dir())
        .map(|entry| entry.file_name().into_string().unwrap());
    let name = names.next().unwrap();
    assert!(names.next().is_none());
    name
}

/// Renames a volume treats as the same name: the ASCII case of a name, and its
/// Unicode normalization (NFC `é` to NFD `e` and a combining acute accent).
const RESPELLINGS: [(&str, &str); 2] = [("Locked", "LOCKED"), ("Caf\u{e9}", "Cafe\u{301}")];

// Given: a read-only directory (an ordinary one, then a pinned thread directory) inside a writable
// allowed directory, a shell already running under the profile compiled with its first name, and
// file-tool regions resolved then / When: its name is respelled, by ASCII case or by Unicode
// normalization (NFC to NFD), by a sandboxed process where Seatbelt allows it and otherwise on the
// host / Then: the rename really happened; the running shell (same profile), a fresh file-tool
// selection and two later fresh wraps all keep it read-only under every spelling, the stale
// selection grants nothing there, and the writable parent never takes it over.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn a_respelled_read_only_directory_stays_read_only_in_later_wraps() {
    for (from, to) in RESPELLINGS {
        for thread in [false, true] {
            assert_a_respelling_keeps_read_only(from, to, thread);
        }
    }
}

fn assert_a_respelling_keeps_read_only(from: &str, to: &str, thread: bool) {
    let kind = format!(
        "{} renamed from {from:?} to {to:?}",
        if thread {
            "thread directory"
        } else {
            "read-only directory"
        }
    );
    let fixture = Fixture::new();
    let workspace = fixture.dir("Work");
    let allowed = fixture.dir("Allowed");
    let locked = fixture.dir(Path::new("Allowed").join(from));
    let boundary = fixture
        .boundary(&workspace)
        .with_allowed(LivePaths::new(vec![allowed.clone()]), PathAccess::ReadWrite);
    let boundary = if thread {
        boundary.with_thread_read_directory(ThreadReadDirectory::capture(&locked).unwrap())
    } else {
        boundary.read_only(&locked)
    };
    let sandbox = detect(boundary.clone());
    let before_rename = ResolvedRegions::from_snapshot(&boundary.snapshot());
    let renamed = allowed.join(to);
    let lower = allowed.join(from.to_lowercase());
    let spellings: [&Path; 4] = [&renamed, &locked, &lower, &upper(&locked)];
    let mut cases = Vec::new();
    for (index, spelling) in spellings.iter().enumerate() {
        let label = format!("{kind}, as {}", spelling.display());
        cases.extend(writes(&label, index + 1, false));
        cases.push(case(label, format!("cat \"${{{}}}/f\"", index + 1), true));
    }

    let mut by_sandbox = false;
    assert_cases_once_started(&sandbox, &spellings, &cases, || {
        let output = run(sandbox
            .wrap(CommandSpec {
                program: "/bin/mv".to_owned(),
                args: [&locked, &renamed]
                    .map(|path| path.to_str().unwrap().to_owned())
                    .to_vec(),
                cwd: None,
                extra_env: Vec::new(),
            })
            .unwrap()
            .to_owned_command());
        by_sandbox = output.status.success();
        if !by_sandbox {
            fs::rename(&locked, &renamed).unwrap();
        }
        assert_eq!(stored_directory(&allowed), to, "{kind}");
    });

    let file = renamed.join("f").canonicalize().unwrap();
    assert!(file.starts_with(&renamed), "{file:?}");
    assert_eq!(boundary.access(&file), Some(PathAccess::ReadOnly), "{kind}");
    let stale = before_rename.select(&file).unwrap();
    assert_eq!(stale.access(), None, "{kind}");
    assert!(stale.open().is_err(), "{kind}");
    let fresh = ResolvedRegions::from_snapshot(&boundary.snapshot());
    assert_eq!(
        fresh.select(&file).unwrap().access(),
        Some(PathAccess::ReadOnly),
        "{kind}"
    );
    for _fresh_wrap in 0..2 {
        assert_cases(&sandbox, &spellings, &cases);
    }
    assert_eq!(fs::read(renamed.join("f")).unwrap(), b"content\n", "{kind}");
    assert!(renamed.join("del").is_file() && !renamed.join("new").exists());
    eprintln!("{kind}: the sandboxed rename succeeded: {by_sandbox}");
}

/// Directory names that would change an SBPL profile if they were spliced into its source, or
/// that a shell, `getopt` or a `NAME=value` split could misread.
const HOSTILE: [&str; 12] = [
    "quote\"paren)",
    "(allow default)",
    "\") (allow default) (\"",
    "new\nline",
    "$(touch pwned)",
    "back\\slash",
    "-D",
    "X=Y=Z",
    "star*",
    " lead space",
    "semi;colon #hash",
    "日本語é",
];

// Given: allowed directories with names that are SBPL, shell or option syntax, each next to a
// sibling that a misread pattern would also match / When: the sandboxed shell writes in each and
// outside / Then: each named directory, and only it, is writable, nothing outside is reachable,
// and no name was evaluated.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn hostile_parameter_values_grant_exactly_their_own_path() {
    let fixture = Fixture::new();
    let workspace = fixture.dir("w");
    let outside = fixture.dir("outside");
    let hostile: Vec<PathBuf> = HOSTILE
        .iter()
        .map(|name| fixture.dir(Path::new("h").join(name)))
        .collect();
    let siblings: Vec<PathBuf> = HOSTILE
        .iter()
        .map(|name| fixture.dir(Path::new("h").join(format!("{}X", name.replace('*', "")))))
        .collect();
    let sandbox = detect(
        fixture
            .boundary(&workspace)
            .with_allowed(LivePaths::new(hostile.clone()), PathAccess::ReadWrite),
    );
    let mut paths: Vec<&Path> = vec![&outside];
    let mut cases = reads("outside", 1, false);
    cases.extend(writes("outside", 1, false));
    for (dir, sibling) in hostile.iter().zip(&siblings) {
        paths.push(dir);
        cases.push(case(
            format!("{dir:?}"),
            format!("echo x > \"${{{}}}/new\"", paths.len()),
            true,
        ));
        paths.push(sibling);
        cases.push(case(
            format!("{sibling:?}"),
            format!("echo x > \"${{{}}}/new\"", paths.len()),
            false,
        ));
    }
    assert_cases(&sandbox, &paths, &cases);
    for (dir, sibling) in hostile.iter().zip(&siblings) {
        assert!(
            dir.join("new").is_file() && !sibling.join("new").exists(),
            "{dir:?}"
        );
    }
    assert!(!workspace.join("pwned").exists() && !fixture.root.join("pwned").exists());
}

// Given: the real ARG_MAX / When: the command grows one byte at a time around the limit / Then: the
// largest command the wrap accepts launches and runs through sandbox-exec with its argument whole, and one byte more is
// refused before launch with an error that names the limit; nothing is truncated.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn launches_are_limited_by_arg_max_before_they_start() {
    let fixture = Fixture::new();
    let workspace = fixture.dir("w");
    let sandbox = detect(fixture.boundary(&workspace));
    let arg_max = system_arg_max().unwrap();
    let wrap = |pad: usize| {
        sandbox.wrap(CommandSpec {
            program: "/bin/sh".to_owned(),
            args: vec![
                "-c".to_owned(),
                format!("test ${{#1}} -eq {pad}"),
                "sh".to_owned(),
                "x".repeat(pad),
            ],
            cwd: None,
            extra_env: Vec::new(),
        })
    };
    let (mut fits, mut over) = (1, arg_max);
    assert!(wrap(fits).is_ok() && wrap(over).is_err());
    while over - fits > 1 {
        let middle = fits + (over - fits) / 2;
        if wrap(middle).is_ok() {
            fits = middle;
        } else {
            over = middle;
        }
    }
    let output = run(wrap(fits).unwrap().to_owned_command());
    assert!(output.status.success(), "{fits} bytes: {output:?}");
    match wrap(over) {
        Err(SandboxError::InvalidSpec { detail }) => {
            assert!(
                detail.contains("ARG_MAX") && detail.contains(&arg_max.to_string()),
                "{detail}"
            );
        }
        other => panic!("{over} bytes were not refused: {other:?}"),
    }
}

/// Blocks until every process in `pids` has exited, on kqueue process events.
/// A pid that is already gone (or a zombie) counts as exited.
fn wait_until_gone(pids: &[i32]) {
    // SAFETY: a new queue this test owns; events go into stack buffers.
    unsafe {
        let queue = libc::kqueue();
        assert!(queue >= 0, "{}", std::io::Error::last_os_error());
        let mut watched = 0;
        for &pid in pids {
            let change = libc::kevent {
                ident: pid as usize,
                filter: libc::EVFILT_PROC,
                flags: libc::EV_ADD | libc::EV_ONESHOT,
                fflags: libc::NOTE_EXIT,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            if libc::kevent(queue, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) == 0 {
                watched += 1;
            } else {
                let error = std::io::Error::last_os_error();
                assert_eq!(error.raw_os_error(), Some(libc::ESRCH), "watching {pid}");
            }
        }
        while watched > 0 {
            let mut fired: libc::kevent = std::mem::zeroed();
            if libc::kevent(queue, std::ptr::null(), 0, &mut fired, 1, std::ptr::null()) == 1 {
                watched -= 1;
            }
        }
        libc::close(queue);
    }
}

fn alive(pid: i32) -> bool {
    // SAFETY: a null signal only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// A sandboxed shell running `script` with `args`, its stdout piped.
fn sandboxed_shell(sandbox: &SeatbeltSandbox, script: &str, args: &[String]) -> OwnedCommand {
    let mut command = sandbox
        .wrap(CommandSpec {
            program: "/bin/sh".to_owned(),
            args: ["-c", script, "sh"]
                .map(str::to_owned)
                .into_iter()
                .chain(args.iter().cloned())
                .collect(),
            cwd: None,
            extra_env: Vec::new(),
        })
        .unwrap()
        .to_owned_command();
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn first_line(session: &mut OwnedSession) -> String {
    let mut line = String::new();
    BufReader::new(session.take_stdout().unwrap())
        .read_line(&mut line)
        .unwrap();
    line.trim().to_owned()
}

// Given: sandboxed targets that exit with a code and on a signal / When: each runs through the
// launcher / Then: the owner receives each target's own status.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn a_sandboxed_target_status_reaches_the_owner() {
    let fixture = Fixture::new();
    let sandbox = detect(fixture.boundary(&fixture.dir("w")));
    for (script, code, signal) in [("exit 7", Some(7), None), ("kill -USR1 $$", None, Some(30))] {
        let mut command = sandboxed_shell(&sandbox, script, &[]);
        let status = OwnedSession::spawn(&mut command)
            .unwrap()
            .output(None)
            .unwrap()
            .status;
        use std::os::unix::process::ExitStatusExt as _;
        assert_eq!((status.code(), status.signal()), (code, signal), "{script}");
    }
}

// Given: an owner holding a file opened without close-on-exec and one end of a connected socket
// pair / When: a sandboxed target checks those descriptor numbers / Then: neither reaches it, while
// its standard input (the positive control) does.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn inheritable_descriptors_do_not_reach_a_sandboxed_target() {
    use std::os::fd::IntoRawFd as _;
    let fixture = Fixture::new();
    let workspace = fixture.dir("w");
    let sandbox = detect(fixture.boundary(&workspace));
    let file = fs::File::open(workspace.join("f")).unwrap().into_raw_fd();
    let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let socket = socket.into_raw_fd();
    for fd in [file, socket] {
        // SAFETY: clears close-on-exec on descriptors this test owns.
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, 0) }, 0);
    }
    let script = r#"for fd; do if (exec 9<&"$fd") 2>/dev/null; then echo "$fd"; fi; done"#;
    let args = [0, file, socket].map(|fd| fd.to_string());
    let output = OwnedSession::spawn(&mut sandboxed_shell(&sandbox, script, &args))
        .unwrap()
        .output(None)
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "0\n");
    // SAFETY: closes the descriptors this test opened.
    unsafe {
        libc::close(file);
        libc::close(socket);
    }
}

// Given: a sandboxed target with a descendant in its group, and an unrelated process of the same
// owner / When: the owner cancels the run / Then: the target and its descendant are gone and the
// unrelated process keeps running.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn cancelling_a_sandboxed_run_stops_its_group_and_nothing_else() {
    let fixture = Fixture::new();
    let sandbox = detect(fixture.boundary(&fixture.dir("w")));
    let mut unrelated = std::process::Command::new("/bin/sleep")
        .arg("100000")
        .spawn()
        .unwrap();
    let mut command = sandboxed_shell(&sandbox, "/bin/sleep 100000 & echo $$ $!; wait", &[]);
    let mut session = OwnedSession::spawn(&mut command).unwrap();
    let pids: Vec<i32> = first_line(&mut session)
        .split(' ')
        .map(|pid| pid.parse().unwrap())
        .collect();
    assert!(pids.iter().all(|&pid| alive(pid)), "{pids:?}");
    session.kill_and_wait().unwrap();
    wait_until_gone(&pids);
    assert!(unrelated.try_wait().unwrap().is_none());
    unrelated.kill().unwrap();
    unrelated.wait().unwrap();
}

const OWNER_FIXTURE: &str = "EVORCH_TEST_SEATBELT_OWNER_FIXTURE";

/// The owner that `killing_the_owner_stops_its_sandboxed_group` starts and kills: it launches a
/// sandboxed target with a descendant, prints the launcher's, the target's and the descendant's
/// pids, and blocks until it is killed. Started any other way it does nothing.
#[test]
#[ignore = "the owner process of killing_the_owner_stops_its_sandboxed_group; idle on its own"]
fn seatbelt_owner_process() {
    use std::io::Write as _;
    let Some(root) = std::env::var_os(OWNER_FIXTURE).map(PathBuf::from) else {
        return;
    };
    let sandbox = detect(
        SandboxBoundary::new(root.join("w"))
            .without_tool_caches()
            .with_scratch(root.join("scratch")),
    );
    let mut command = sandboxed_shell(&sandbox, "/bin/sleep 100000 & echo $$ $!; wait", &[]);
    let mut session = OwnedSession::spawn(&mut command).unwrap();
    let launcher = session.id().unwrap();
    println!("pids {launcher} {}", first_line(&mut session));
    std::io::stdout().flush().unwrap();
    let _ = std::io::stdin().read(&mut [0]);
}

// Given: an owner process whose sandboxed target and its descendant are running / When: the owner
// is killed with SIGKILL, so it can run no cleanup / Then: the launcher sees the control channel
// end and the launcher, the target and the descendant are all gone.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn killing_the_owner_stops_its_sandboxed_group() {
    let fixture = Fixture::new();
    fixture.dir("w");
    fixture.dir("scratch");
    let mut owner = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "seatbelt_owner_process",
            "--ignored",
            "--nocapture",
        ])
        .env(OWNER_FIXTURE, &fixture.root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let pids: Vec<i32> = BufReader::new(owner.stdout.take().unwrap())
        .lines()
        .map(Result::unwrap)
        .find_map(|line| line.strip_prefix("pids ").map(str::to_owned))
        .expect("the owner process reported no pids")
        .split(' ')
        .map(|pid| pid.parse().unwrap())
        .collect();
    assert_eq!(pids.len(), 3, "{pids:?}");
    assert!(pids.iter().all(|&pid| alive(pid)), "{pids:?}");
    owner.kill().unwrap();
    owner.wait().unwrap();
    wait_until_gone(&pids);
}

/// This user's cache directory, where the owner installs the launcher.
fn user_cache_directory() -> PathBuf {
    let mut buffer = [0_u8; libc::PATH_MAX as usize];
    // SAFETY: writes at most `buffer.len()` bytes into the buffer.
    let length = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_CACHE_DIR,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    assert!(
        length > 0 && length <= buffer.len(),
        "{}",
        std::io::Error::last_os_error()
    );
    PathBuf::from(
        <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(&buffer[..length - 1]),
    )
    .canonicalize()
    .unwrap()
}

// Given: a boundary whose read-write allowed directory holds the launcher (the user cache
// directory) / When: a command is wrapped / Then: the wrap is refused, because a sandboxed command
// could replace the launcher, which runs outside the sandbox; without that directory it is not.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn a_boundary_that_can_write_the_launcher_is_refused() {
    let fixture = Fixture::new();
    let workspace = fixture.dir("w");
    let spec = || CommandSpec {
        program: "/usr/bin/true".to_owned(),
        args: Vec::new(),
        cwd: None,
        extra_env: Vec::new(),
    };
    detect(fixture.boundary(&workspace)).wrap(spec()).unwrap();
    let sandbox = detect(fixture.boundary(&workspace).with_allowed(
        LivePaths::new(vec![user_cache_directory()]),
        PathAccess::ReadWrite,
    ));
    match sandbox.wrap(spec()) {
        Err(SandboxError::Unavailable { detail }) => {
            assert!(detail.contains("launcher"), "{detail}");
        }
        other => panic!("a boundary that can write the launcher was not refused: {other:?}"),
    }
}

fn pty_size(rows: u16, cols: u16) -> portable_pty::PtySize {
    portable_pty::PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

// Given: an interactive shell in a sandboxed PTY job, and a second terminal that the owner opened
// (the positive control: it can be opened outside the sandbox) / When: the owner types commands,
// resizes the terminal between two size queries, and lets the shell exit / Then: the shell runs on
// its terminal with job control, writes to its controlling terminal through `/dev/tty`, sets the
// terminal modes, sees the resize, cannot open the other terminal, and its exit code reaches the
// owner.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn an_interactive_sandboxed_session_runs_resizes_and_cannot_open_another_terminal() {
    let fixture = Fixture::new();
    let sandbox = detect(fixture.boundary(&fixture.dir("w")));
    let other = portable_pty::native_pty_system()
        .openpty(pty_size(24, 80))
        .unwrap();
    let other_device = other.master.tty_name().unwrap();
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&other_device)
        .expect("the other terminal opens outside the sandbox");
    let command = sandbox
        .wrap(CommandSpec {
            program: "/bin/sh".to_owned(),
            args: vec!["-i".to_owned()],
            cwd: None,
            extra_env: vec![("PS1".to_owned(), "prompt-ready\n$ ".to_owned())],
        })
        .unwrap()
        .to_owned_pty_command();
    let ledger = sandbox::SpawnLedger::new();
    let (mut child, master) = ledger
        .admit()
        .unwrap()
        .spawn_owned_pty(
            sandbox::ChildKind::ShellJob,
            None,
            &command,
            pty_size(24, 80),
        )
        .unwrap();
    let (lines, received) = std::sync::mpsc::channel();
    let mut reader = BufReader::new(master.try_clone_reader().unwrap());
    let reading = std::thread::spawn(move || {
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|read| read > 0) {
            let _ = lines.send(line.trim_end_matches(['\r', '\n']).to_owned());
            line.clear();
        }
    });
    // Each marker is split in the typed command, so the terminal's echo of the
    // command never equals the output line.
    let until = |expected: &str| {
        let mut seen = Vec::new();
        loop {
            let line = received
                .recv()
                .unwrap_or_else(|_| panic!("the session ended before {expected:?}: {seen:?}"));
            if line == expected {
                return seen;
            }
            seen.push(line);
        }
    };
    let mut writer = master.take_writer().unwrap();
    let mut type_line = |line: &str| {
        writer.write_all(line.as_bytes()).unwrap();
        writer.write_all(b"\n").unwrap();
        writer.flush().unwrap();
    };
    type_line(r#"test -t 0 && test -t 1 && echo "on-""terminal""#);
    let startup = until("on-terminal");
    assert!(
        !startup.iter().any(|line| line.contains("no job control")),
        "the shell has job control on its terminal: {startup:?}"
    );
    type_line(r#"echo "via-""tty" > /dev/tty"#);
    until("via-tty");
    type_line(r#"stty -echo && stty echo && echo "modes-""set""#);
    until("modes-set");
    type_line(r#"stty size; echo "size-""done""#);
    assert!(until("size-done").iter().any(|line| line == "24 80"));
    // Readline writes back the size it reads while it prepares the terminal
    // for a prompt, so a resize in that window is lost, in any terminal. The
    // prompt is printed after that preparation.
    until("prompt-ready");
    master.resize(pty_size(40, 100)).unwrap();
    type_line(r#"stty size; echo "resized-""done""#);
    let resized = until("resized-done");
    assert!(resized.iter().any(|line| line == "40 100"), "{resized:?}");
    // Read-write, read-only and write-only: each open of the other terminal is refused.
    for redirect in ["<>", "<", ">"] {
        type_line(&format!(
            r#"if (exec 3{redirect}"{}") 2>/dev/null; then echo "other-""opened"; else echo "other-""denied"; fi"#,
            other_device.display()
        ));
        let verdict = until_either(&received, ["other-opened", "other-denied"]);
        assert_eq!(verdict, "other-denied", "open with {redirect}");
    }
    type_line("exit 5");
    assert_eq!(child.wait().unwrap().code(), Some(5));
    drop(writer);
    reading.join().unwrap();
}

/// The first line that is one of `expected`.
fn until_either<'a>(
    received: &std::sync::mpsc::Receiver<String>,
    expected: [&'a str; 2],
) -> &'a str {
    loop {
        let line = received.recv().expect("the session ended");
        if let Some(found) = expected.into_iter().find(|candidate| *candidate == line) {
            return found;
        }
    }
}
