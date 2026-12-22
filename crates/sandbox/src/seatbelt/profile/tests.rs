use super::*;
use crate::boundary::{LivePaths, SandboxBoundary, SnapshotRegion};
use std::fs;

use PathAccess::{ReadOnly, ReadWrite};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Read,
    Metadata,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    None,
    MetadataOnly,
    ReadOnly,
    ReadWrite,
}

/// Seatbelt's rule for the subset the compiler emits, written from the SBPL
/// semantics and not from the compiler: default deny, the last matching rule
/// decides, `file-read*` covers data and metadata reads, `subpath` covers a
/// path and everything below it, `literal` covers one path.
fn evaluate(profile: &SeatbeltProfile, op: Op, path: &Path) -> bool {
    let params: HashMap<&str, &Path> = profile
        .params()
        .iter()
        .map(|(name, path)| (name.as_str(), path.as_path()))
        .collect();
    let mut lines = profile.source().lines();
    assert_eq!(lines.next(), Some("(version 1)"));
    assert_eq!(lines.next(), Some("(deny default)"));
    let mut allowed = false;
    for line in lines {
        let (action, operation, filter, name) = rule(line);
        let root = params[name];
        let covers_op = match operation {
            "file-read*" => matches!(op, Op::Read | Op::Metadata),
            "file-read-metadata" => op == Op::Metadata,
            "file-write*" => op == Op::Write,
            other => panic!("unexpected operation {other}"),
        };
        let covers_path = match filter {
            "subpath" => path.starts_with(root),
            "literal" => path == root,
            other => panic!("unexpected filter {other}"),
        };
        if covers_op && covers_path {
            allowed = match action {
                "allow" => true,
                "deny" => false,
                other => panic!("unexpected action {other}"),
            };
        }
    }
    allowed
}

/// One rule of the exact form `(ACTION OPERATION (FILTER (param "NAME")))`, the only form the
/// compiler emits. Anything else, such as a missing parenthesis, fails the test.
fn rule(line: &str) -> (&str, &str, &str, &str) {
    let parse = || {
        let body = line.strip_prefix('(')?.strip_suffix(")))")?;
        let (action, rest) = body.split_once(' ')?;
        let (operation, rest) = rest.split_once(" (")?;
        let (filter, rest) = rest.split_once(" (param \"")?;
        let name = rest.strip_suffix('"')?;
        [action, operation, filter, name]
            .iter()
            .all(|word| !word.is_empty() && !word.contains(['(', ')', ' ', '"']))
            .then_some((action, operation, filter, name))
    };
    parse().unwrap_or_else(|| panic!("malformed rule {line:?}"))
}

fn access(profile: &SeatbeltProfile, path: &Path) -> Expect {
    let check = |op| evaluate(profile, op, path);
    match (check(Op::Metadata), check(Op::Read), check(Op::Write)) {
        (false, false, false) => Expect::None,
        (true, false, false) => Expect::MetadataOnly,
        (true, true, false) => Expect::ReadOnly,
        (true, true, true) => Expect::ReadWrite,
        other => panic!("inconsistent access {other:?} at {}", path.display()),
    }
}

fn assert_access(profile: &SeatbeltProfile, table: &[(&str, Expect)]) {
    for (path, expected) in table {
        assert_eq!(
            access(profile, Path::new(path)),
            *expected,
            "{path}\n{}",
            profile.source()
        );
    }
}

fn snapshot(regions: &[(&str, PathAccess)]) -> BoundarySnapshot {
    BoundarySnapshot::from_regions(
        regions
            .iter()
            .map(|(root, access)| SnapshotRegion {
                root: root.into(),
                access: Some(*access),
                identity: None,
            })
            .collect(),
    )
}

fn compile(regions: &[(&str, PathAccess)]) -> SeatbeltProfile {
    SeatbeltProfile::compile(&snapshot(regions)).unwrap()
}

// Given: a read-write region inside a read-only one, and the reverse / When: compiled / Then: the
// inner, later region decides below its root and the outer one everywhere else in its subtree.
#[test]
fn a_later_region_wins_where_it_overlaps_in_either_direction() {
    let writable_inside = compile(&[("/a", ReadOnly), ("/a/b", ReadWrite)]);
    assert_access(
        &writable_inside,
        &[
            ("/a", Expect::ReadOnly),
            ("/a/x", Expect::ReadOnly),
            ("/a/b", Expect::ReadWrite),
            ("/a/b/c", Expect::ReadWrite),
            ("/a/bc", Expect::ReadOnly),
            ("/", Expect::MetadataOnly),
            ("/z", Expect::None),
        ],
    );
    let read_only_inside = compile(&[("/a", ReadWrite), ("/a/b", ReadOnly)]);
    assert_access(
        &read_only_inside,
        &[
            ("/a/x", Expect::ReadWrite),
            ("/a/b", Expect::ReadOnly),
            ("/a/b/c", Expect::ReadOnly),
            ("/a/bc", Expect::ReadWrite),
        ],
    );
}

// Given: an inner region followed by a broader one / When: compiled / Then: the broader, later
// region decides in the whole subtree and the overridden one emits no rule or parameter.
#[test]
fn a_region_overridden_by_a_later_one_at_or_above_it_is_left_out() {
    let profile = compile(&[
        ("/a/b", ReadWrite),
        ("/a", ReadOnly),
        ("/c", ReadOnly),
        ("/c", ReadWrite),
    ]);
    assert_access(
        &profile,
        &[("/a/b/c", Expect::ReadOnly), ("/c/d", Expect::ReadWrite)],
    );
    let named: Vec<_> = profile.params().iter().map(|(_, p)| p.as_path()).collect();
    assert_eq!(named, [Path::new("/"), Path::new("/a"), Path::new("/c")]);
    assert_eq!(profile.source().matches("subpath").count(), 4);
}

// Given: regions sharing ancestors / When: compiled / Then: every ancestor allows metadata reads
// only, once, and the metadata grant does not reach siblings or children of an ancestor.
#[test]
fn ancestors_allow_metadata_only_once_each() {
    let profile = compile(&[("/w/p/one", ReadWrite), ("/w/p/two", ReadOnly)]);
    assert_access(
        &profile,
        &[
            ("/", Expect::MetadataOnly),
            ("/w", Expect::MetadataOnly),
            ("/w/p", Expect::MetadataOnly),
            ("/w/p/three", Expect::None),
            ("/w/q", Expect::None),
            ("/w/p/one/f", Expect::ReadWrite),
            ("/w/p/two/f", Expect::ReadOnly),
        ],
    );
    let names: BTreeSet<_> = profile.params().iter().map(|(_, p)| p).collect();
    assert_eq!(names.len(), profile.params().len());
    assert_eq!(profile.source().matches("literal").count(), 3);
}

// Given: roots whose names hold SBPL syntax, quotes, newlines and non-UTF-8 bytes / When:
// compiled / Then: the source carries none of that text, and each root reaches sandbox-exec as one
// `-D NAME=value` argument with the value byte for byte.
#[test]
fn paths_reach_the_profile_only_as_parameters() {
    use std::os::unix::ffi::OsStringExt;
    let hostile = [
        "/w/\") (allow default) (\"",
        "/w/line\n(allow file-write* (subpath \"/\"))",
        "/w/a=b;c",
    ];
    let mut regions: Vec<_> = hostile.iter().map(|p| (*p, ReadOnly)).collect();
    regions.push(("/w/x", ReadWrite));
    let mut snapshot = snapshot(&regions);
    let raw = PathBuf::from(OsString::from_vec(b"/w/\xff\xfe".to_vec()));
    snapshot = BoundarySnapshot::from_regions(
        snapshot
            .regions()
            .iter()
            .cloned()
            .chain([SnapshotRegion {
                root: raw.clone(),
                access: Some(ReadWrite),
                identity: None,
            }])
            .collect(),
    );
    let profile = SeatbeltProfile::compile(&snapshot).unwrap();
    for line in profile.source().lines().skip(2) {
        assert!(
            line.starts_with("(allow file-read")
                || line.starts_with("(allow file-write*")
                || line.starts_with("(deny file-write*"),
            "{line:?}"
        );
        assert!(!line.contains("/w"), "{line:?}");
    }
    let ancestors = profile.params().len() - 5;
    assert_eq!(profile.source().lines().count(), 2 + ancestors + 2 * 5);

    let args = profile.sandbox_exec_args();
    assert_eq!(args[0], "-p");
    assert_eq!(args[1], profile.source());
    let defines: Vec<_> = args[2..].chunks(2).collect();
    assert_eq!(defines.len(), profile.params().len());
    for (define, (name, path)) in defines.iter().zip(profile.params()) {
        assert_eq!(define[0], "-D");
        let mut expected = format!("{name}=").into_bytes();
        expected.extend(path.as_os_str().as_bytes());
        assert_eq!(define[1].as_bytes(), expected);
    }
    for root in hostile.iter().map(Path::new).chain([raw.as_path()]) {
        assert!(profile.params().iter().any(|(_, p)| p == root));
    }
    assert_eq!(access(&profile, &raw.join("f")), Expect::ReadWrite);
    assert_eq!(
        access(&profile, &Path::new(hostile[0]).join("f")),
        Expect::ReadOnly
    );
    assert_eq!(access(&profile, Path::new("/other")), Expect::None);
}

// Given: a relative root / When: compiled / Then: it is refused, since it could only be resolved
// against the launcher's working directory.
#[test]
fn a_relative_root_is_refused() {
    let error =
        SeatbeltProfile::compile(&snapshot(&[("/a", ReadOnly), ("rel", ReadWrite)])).unwrap_err();
    assert!(error.to_string().contains("rel"), "{error}");
}

// Given: the same regions twice / When: compiled / Then: the profiles are identical, so an
// unchanged boundary yields an unchanged launch.
#[test]
fn equal_snapshots_compile_to_equal_profiles() {
    let regions = [
        ("/b", ReadOnly),
        ("/a/x", ReadWrite),
        ("/a", ReadOnly),
        ("/a/y", ReadWrite),
    ];
    assert_eq!(compile(&regions), compile(&regions));
}

// Given: a profile, a command and an environment / When: their exec size is checked against
// limits just at and just below it / Then: the first passes, the second is refused with an error
// that names the limit and the sizes, and nothing is shortened.
#[test]
fn a_launch_over_the_argument_limit_is_refused_and_not_truncated() {
    let profile = compile(&[("/usr", ReadOnly), ("/w/project", ReadWrite)]);
    let program = OsStr::new("/usr/bin/sandbox-exec");
    let command = [
        OsString::from("/bin/sh"),
        OsString::from("-c"),
        OsString::from("echo hi"),
    ];
    let env = [(OsString::from("HOME"), OsString::from("/w/scratch/home"))];

    let mut argv = vec![program.to_owned()];
    argv.extend(profile.sandbox_exec_args());
    argv.extend(command.iter().cloned());
    let strings: usize =
        argv.iter().map(|a| a.len() + 1).sum::<usize>() + "HOME=/w/scratch/home".len() + 1;
    let pointers = (argv.len() + 1 + env.len() + 1) * std::mem::size_of::<usize>();
    let needed = strings + pointers;

    profile
        .check_exec_size(&[], program, &command, &env, needed)
        .unwrap();
    let error = profile
        .check_exec_size(&[], program, &command, &env, needed - 1)
        .unwrap_err()
        .to_string();
    assert!(error.contains(&needed.to_string()), "{error}");
    assert!(error.contains(&(needed - 1).to_string()), "{error}");
    assert!(error.contains("ARG_MAX"), "{error}");
}

// Given: this host / When: ARG_MAX is read / Then: it is a positive limit the check can use.
#[test]
fn the_system_argument_limit_is_readable() {
    assert!(system_arg_max().is_some_and(|limit| limit >= 4096));
}

struct Layout {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Layout {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        Self { _dir: dir, root }
    }

    fn dir(&self, name: &str) -> PathBuf {
        let path = self.root.join(name);
        fs::create_dir_all(&path).unwrap();
        path
    }
}

fn boundary_access(profile: &SeatbeltProfile, table: &[(&Path, Expect)]) {
    for (path, expected) in table {
        assert_eq!(
            access(profile, path),
            *expected,
            "{}\n{}",
            path.display(),
            profile.source()
        );
    }
}

// Given: a boundary with an allowed directory, a thread read-only directory inside it, and the
// project root inside a read-only region / When: its snapshot is compiled / Then: the thread
// directory wins over the allowed one, and the project root, last in the plan, wins over the
// read-only region around it.
#[test]
fn a_compiled_boundary_keeps_the_mount_plan_precedence() {
    let layout = Layout::new();
    let shared = layout.dir("shared");
    let project = layout.dir("shared/project");
    let allowed = layout.dir("allowed");
    let thread = layout.dir("allowed/thread");
    let scratch = layout.dir("scratch");
    let boundary = SandboxBoundary::new(project.clone())
        .without_tool_caches()
        .with_scratch(&scratch)
        .read_only(&shared)
        .with_allowed(LivePaths::new(vec![allowed.clone()]), ReadWrite)
        .with_thread_read_directory(
            crate::boundary::ThreadReadDirectory::capture(&thread).unwrap(),
        );
    let profile = SeatbeltProfile::compile(&boundary.snapshot()).unwrap();
    boundary_access(
        &profile,
        &[
            (&shared.join("f"), Expect::ReadOnly),
            (&project.join("f"), Expect::ReadWrite),
            (&allowed.join("f"), Expect::ReadWrite),
            (&thread.join("f"), Expect::ReadOnly),
            (&scratch.join("f"), Expect::ReadWrite),
            (&layout.root, Expect::MetadataOnly),
            (&layout.root.join("other"), Expect::None),
        ],
    );
}

// Given: a scratch-only-writes boundary / When: its snapshot is compiled / Then: only the scratch
// is writable; the project root and the allowed directories can be read but not written.
#[test]
fn a_compiled_scratch_only_boundary_writes_only_the_scratch() {
    let layout = Layout::new();
    let project = layout.dir("project");
    let allowed = layout.dir("allowed");
    let scratch = layout.dir("scratch");
    let boundary = SandboxBoundary::new(project.clone())
        .without_tool_caches()
        .with_scratch(&scratch)
        .read_write(layout.dir("runtime"))
        .with_allowed(LivePaths::new(vec![allowed.clone()]), ReadWrite)
        .scratch_only_writes();
    let profile = SeatbeltProfile::compile(&boundary.snapshot()).unwrap();
    boundary_access(
        &profile,
        &[
            (&project.join("f"), Expect::ReadOnly),
            (&allowed.join("f"), Expect::ReadOnly),
            (&layout.root.join("runtime/f"), Expect::None),
            (&scratch.join("f"), Expect::ReadWrite),
        ],
    );
}

// Given: a boundary whose project root does not exist / When: its snapshot is compiled / Then:
// compiling fails and names the root, instead of emitting a profile without it.
#[test]
fn a_snapshot_missing_its_project_root_is_refused() {
    let layout = Layout::new();
    let project = layout.root.join("absent");
    let snapshot = SandboxBoundary::new(project.clone())
        .without_tool_caches()
        .snapshot();
    let error = SeatbeltProfile::compile(&snapshot).unwrap_err();
    assert!(
        error.to_string().contains(&*project.to_string_lossy()),
        "{error}"
    );
}

// Given: two overlapping regions / When: compiled / Then: the source and the parameters are
// exactly the expected text, so the grammar the evaluator relies on is pinned as well.
#[test]
fn a_small_boundary_compiles_to_exactly_the_expected_source() {
    let profile = compile(&[("/a", ReadOnly), ("/a/b", ReadWrite)]);
    assert_eq!(
        profile.source(),
        "(version 1)\n\
         (deny default)\n\
         (allow file-read-metadata (literal (param \"P0\")))\n\
         (allow file-read* (subpath (param \"P1\")))\n\
         (deny file-write* (subpath (param \"P1\")))\n\
         (allow file-read* (subpath (param \"P2\")))\n\
         (allow file-write* (subpath (param \"P2\")))\n"
    );
    assert_eq!(
        profile.params(),
        [
            ("P0".to_owned(), PathBuf::from("/")),
            ("P1".to_owned(), PathBuf::from("/a")),
            ("P2".to_owned(), PathBuf::from("/a/b")),
        ]
    );
}

// Given: rules with a missing or extra parenthesis, a stray quote, or a missing parameter / When:
// the test evaluator reads them / Then: it rejects each, so it cannot accept malformed SBPL.
#[test]
fn the_evaluator_rejects_malformed_rules() {
    for line in [
        "(allow file-read* (subpath (param \"P0\"))",
        "(allow file-read* (subpath (param \"P0\"))))",
        "allow file-read* (subpath (param \"P0\")))",
        "(allow file-read* (subpath (param \"P\"0\")))",
        "(allow file-read* (subpath (param \"\")))",
        "(allow file-read* (subpath \"/\"))",
    ] {
        assert!(
            std::panic::catch_unwind(|| rule(line)).is_err(),
            "accepted {line:?}"
        );
    }
    assert_eq!(
        rule("(deny file-write* (literal (param \"P7\")))"),
        ("deny", "file-write*", "literal", "P7")
    );
}

// Given: a launch profile / When: its rules are read / Then: the regions keep their order between
// the base rules, every base operation is one of the reviewed kinds, the base writes only the null
// and zero devices, names no boundary path, and allows no network, Mach or Apple Events access.
#[test]
fn a_launch_profile_adds_only_the_reviewed_base_rules_around_the_regions() {
    let regions = compile(&[("/w", ReadWrite), ("/w/ro", ReadOnly)]);
    let launch =
        SeatbeltProfile::compile_launch(&snapshot(&[("/w", ReadWrite), ("/w/ro", ReadOnly)]))
            .unwrap();
    assert_eq!(launch.params(), regions.params());
    let body = &regions.source()[HEADER.len()..];
    assert_eq!(
        launch.source(),
        format!(
            "{HEADER}{}{body}{}",
            super::super::base::BEFORE_REGIONS,
            super::super::base::AFTER_REGIONS
        )
    );
    let reviewed = [
        "process-fork",
        "process-exec",
        "file-map-executable",
        "file-read-data",
        "file-read-metadata",
        "file-read*",
        "sysctl-read",
        "process-info*",
        "signal",
    ];
    for base in [
        super::super::base::BEFORE_REGIONS,
        super::super::base::AFTER_REGIONS,
    ] {
        assert!(!base.contains("(param"), "{base}");
        assert!(!base.contains("(deny"), "{base}");
        for rule in base.split("(allow ").skip(1) {
            let operations: Vec<&str> = rule
                .split([' ', '\n', ')'])
                .take_while(|word| !word.is_empty() && !word.starts_with('('))
                .collect();
            let targets = rule.trim_end();
            for operation in &operations {
                if *operation == "file-write-data" {
                    assert!(
                        targets.ends_with("(literal \"/dev/null\") (literal \"/dev/zero\"))")
                            && rule.matches("(literal \"").count() == 2
                            || targets.ends_with(" (literal \"/dev/tty\"))"),
                        "a write beyond the null devices and /dev/tty: {rule}"
                    );
                } else if *operation == "mach-lookup" {
                    let names: Vec<&str> = rule
                        .split("(global-name \"")
                        .skip(1)
                        .map(|name| name.split('"').next().unwrap())
                        .collect();
                    assert_eq!(
                        names,
                        [
                            "com.apple.system.opendirectoryd.libinfo",
                            "com.apple.system.opendirectoryd.membership"
                        ],
                        "an unreviewed Mach service: {rule}"
                    );
                    assert_eq!(
                        rule.matches('(').count(),
                        names.len(),
                        "a Mach rule beyond exact global names: {rule}"
                    );
                } else if *operation == "file-ioctl" {
                    assert!(
                        targets.ends_with(" (literal \"/dev/tty\"))")
                            || targets == "file-ioctl (regex #\"^/dev/ttys[0-9]+$\"))",
                        "an ioctl beyond the terminals: {rule}"
                    );
                } else {
                    assert!(
                        reviewed.contains(operation),
                        "unreviewed {operation} in {rule}"
                    );
                }
            }
        }
    }
}

// Given: a writable region and two paths inside it to protect, one of them also a region root /
// When: the launch profile is compiled with them / Then: each gets one write denial on its literal
// path after every region and before the device rules, reusing the parameter of an equal root, and
// a relative path is refused.
#[test]
fn protected_paths_are_denied_writes_after_every_region() {
    let snapshot = snapshot(&[("/w", ReadWrite), ("/w/home/link", ReadWrite)]);
    let protected = [PathBuf::from("/w/home/link"), PathBuf::from("/w/home/dir")];
    let profile = SeatbeltProfile::compile_launch_protecting(&snapshot, &protected, false).unwrap();
    let launch = SeatbeltProfile::compile_launch(&snapshot).unwrap();
    let params = profile.params();
    let name = |path: &str| {
        params
            .iter()
            .find(|(_, value)| value == Path::new(path))
            .map(|(name, _)| name.clone())
            .unwrap()
    };
    assert_eq!(params.len(), launch.params().len() + 1);
    let denials = format!(
        "(deny file-write* (literal (param \"{}\")))\n(deny file-write* (literal (param \"{}\")))\n",
        name("/w/home/link"),
        name("/w/home/dir")
    );
    let regions_end = launch.source().len() - super::super::base::AFTER_REGIONS.len();
    assert_eq!(
        profile.source(),
        format!(
            "{}{denials}{}",
            &launch.source()[..regions_end],
            super::super::base::AFTER_REGIONS
        )
    );
    assert!(matches!(
        SeatbeltProfile::compile_launch_protecting(&snapshot, &[PathBuf::from("home/link")], false),
        Err(SandboxError::InvalidSpec { .. })
    ));
}

// Given: a boundary / When: its launch profile is compiled for the network variant / Then: it is the
// isolated profile with the network rules last, so no region rule changes, and only the variant
// names a socket or the trust agent.
#[test]
fn the_network_variant_adds_only_the_network_rules() {
    let snapshot = snapshot(&[("/w", ReadWrite)]);
    let isolated = SeatbeltProfile::compile_launch_protecting(&snapshot, &[], false).unwrap();
    let network = SeatbeltProfile::compile_launch_protecting(&snapshot, &[], true).unwrap();
    assert_eq!(
        network.source(),
        format!("{}{}", isolated.source(), super::super::base::NETWORK)
    );
    assert_eq!(network.params(), isolated.params());
    for rule in [
        "(allow network-outbound (remote ip))",
        "(allow network-inbound (local ip))",
        "(allow network-bind (local ip))",
        "(allow network-outbound (literal \"/private/var/run/mDNSResponder\"))",
        "(allow mach-lookup (global-name \"com.apple.trustd.agent\"))",
    ] {
        assert!(!isolated.source().contains(rule), "{rule}");
        assert!(network.source().contains(rule), "{rule}");
    }
    assert_eq!(super::super::base::NETWORK.matches("(allow ").count(), 5);
}

// Given: a read-only prefix, an excluded directory inside it, and a read-write region declared
// later inside the excluded one / When: compiled / Then: the excluded directory can be neither read
// nor written, the prefix around it stays read-only, and the later region wins below its root, as
// the file-tool check of the same snapshot says.
#[test]
fn an_excluded_region_grants_nothing_and_a_later_region_still_wins() {
    let region = |root: &str, access| SnapshotRegion {
        root: root.into(),
        access,
        identity: None,
    };
    let snapshot = BoundarySnapshot::from_regions(vec![
        region("/opt/brew", Some(ReadOnly)),
        region("/opt/brew/var", None),
        region("/opt/brew/var/project", Some(ReadWrite)),
    ]);
    let profile = SeatbeltProfile::compile(&snapshot).unwrap();
    let table = [
        ("/opt/brew/bin", Expect::ReadOnly),
        ("/opt/brew/variant", Expect::ReadOnly),
        ("/opt/brew/var", Expect::None),
        ("/opt/brew/var/db/secret", Expect::None),
        ("/opt/brew/var/project/file", Expect::ReadWrite),
    ];
    assert_access(&profile, &table);
    for (path, expected) in table {
        let tool = match snapshot.access(Path::new(path)) {
            None => Expect::None,
            Some(ReadOnly) => Expect::ReadOnly,
            Some(ReadWrite) => Expect::ReadWrite,
        };
        assert_eq!(tool, expected, "{path}");
    }
}

// Given: the run_js worker, two libraries and its temporary directory / When: compiled / Then:
// the worker alone may run, the libraries are read-only, only the temporary directory is
// writable, and the fixed part follows.
#[test]
fn the_minimal_profile_names_only_the_worker_its_libraries_and_its_directory() {
    let profile = SeatbeltProfile::compile_minimal(
        Path::new("/w/evorch-js-worker"),
        &["/nix/a.dylib".into(), "/nix/b.dylib".into()],
        Path::new("/t/run"),
    )
    .unwrap();
    assert_eq!(
        profile.source(),
        format!(
            "(version 1)\n(deny default)\n\
             (allow process-exec (literal (param \"P0\")))\n\
             (allow file-read* (literal (param \"P0\")))\n\
             (allow file-read* (literal (param \"P1\")))\n\
             (allow file-read* (literal (param \"P2\")))\n\
             (allow file-read* file-write* (subpath (param \"P3\")))\n{}",
            super::super::base::MINIMAL
        )
    );
    assert_eq!(
        profile.params(),
        [
            ("P0".to_owned(), "/w/evorch-js-worker".into()),
            ("P1".to_owned(), "/nix/a.dylib".into()),
            ("P2".to_owned(), "/nix/b.dylib".into()),
            ("P3".to_owned(), "/t/run".into()),
        ]
    );
    assert!(SeatbeltProfile::compile_minimal(Path::new("worker"), &[], Path::new("/t")).is_err());
}

// Given: the fixed part of the worker's profile / When: read / Then: it grants no fork, no Mach
// service, no network, no IPC and not the host name: the replacements for bubblewrap's PID, UTS,
// IPC and network namespaces and its dropped capabilities (ADR 0052, step 10).
#[test]
fn the_minimal_profile_opens_no_fork_mach_network_ipc_or_host_name() {
    let fixed = super::super::base::MINIMAL;
    for absent in [
        "process-fork",
        "mach-",
        "network",
        "ipc-",
        "kern.hostname",
        "file-write* (subpath",
    ] {
        assert!(!fixed.contains(absent), "{absent}");
    }
    assert!(fixed.contains("(allow signal (target same-sandbox))"));
    assert!(fixed.contains("(allow process-info* (target same-sandbox))"));
    assert!(super::super::base::BEFORE_REGIONS.contains("kern.hostname"));
}
