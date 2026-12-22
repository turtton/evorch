use super::*;
use std::os::unix::process::ExitStatusExt;

fn exited(code: i32) -> ExitStatus {
    ExitStatus::from_raw(code << 8)
}

fn detail(result: Result<(), SandboxError>) -> String {
    match result {
        Err(SandboxError::Unavailable { detail }) => detail,
        other => panic!("expected an unavailable backend, got {other:?}"),
    }
}

// Given: the outputs sandbox-exec gives for each failure (measured on macOS 26) / When: the probe
// result is classified / Then: a rejected profile, an unapplicable profile, a nested sandbox and a
// failing target each get their own message, and every one leaves tools disabled.
#[test]
fn probe_failures_are_reported_by_cause() {
    assert!(classify_probe(exited(0), b"").is_ok());
    let cases: [(ExitStatus, &[u8], &str); 5] = [
        (
            exited(65),
            b"sandbox-exec: unbound variable: bogus-op at <input string>, line 1",
            "rejected the probe profile",
        ),
        (
            exited(71),
            b"sandbox-exec: sandbox_apply: Operation not permitted\n",
            "inside another sandbox",
        ),
        (
            exited(71),
            b"sandbox-exec: sandbox_apply: Invalid argument\n",
            "could not apply the profile: sandbox-exec: sandbox_apply: Invalid argument",
        ),
        (
            exited(71),
            b"sandbox-exec: execvp() of '/usr/bin/true' failed: No such file or directory",
            "the probe target /usr/bin/true failed",
        ),
        (
            ExitStatus::from_raw(libc::SIGABRT),
            b"",
            "the probe target /usr/bin/true failed",
        ),
    ];
    for (status, stderr, expected) in cases {
        let detail = detail(classify_probe(status, stderr));
        assert!(detail.contains(expected), "{detail}");
        assert!(detail.ends_with("tools stay disabled"), "{detail}");
    }
    for (status, stderr) in [
        (
            exited(1),
            &b"sandbox-exec: sandbox_apply: Operation not permitted"[..],
        ),
        (exited(71), b"probe: sandbox_apply: Operation not permitted"),
        (exited(65), b"rejected"),
    ] {
        let detail = detail(classify_probe(status, stderr));
        assert!(
            detail.contains("the probe target /usr/bin/true failed"),
            "{detail}"
        );
    }
    let nested = detail(classify_probe(
        exited(71),
        b"sandbox-exec: sandbox_apply: Operation not permitted",
    ));
    assert!(
        nested.contains("sandbox_apply: Operation not permitted"),
        "{nested}"
    );
}

// Given: a closed ledger fence / When: detecting with that ledger / Then: detection fails and no
// process was registered, so the probe goes through the fenced owner and nothing else starts.
#[test]
fn a_closed_fence_starts_no_probe() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = crate::SpawnLedger::new();
    ledger.close_fence();
    let result = SeatbeltSandbox::detect_owned(SandboxConfig::new(dir.path().into()), &ledger);
    assert!(matches!(result, Err(SandboxError::Unavailable { .. })));
    assert_eq!(ledger.child_stats().registered, 0);
}

// Given: a configuration asking for a PID namespace / When: detecting / Then: it is refused before
// any probe, since Seatbelt cannot give one.
#[test]
fn process_isolation_is_refused_before_probing() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = crate::SpawnLedger::new();
    let result = SeatbeltSandbox::detect_owned(
        SandboxConfig::new(dir.path().into()).isolate_processes(),
        &ledger,
    );
    assert!(matches!(result, Err(SandboxError::Unavailable { .. })));
    assert_eq!(ledger.child_stats().registered, 0);
}

// Given: a detected sandbox / When: wrapping a command in it and in its network variant / Then:
// only the variant's profile has the network rules, and both keep the same boundary.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn only_the_network_variant_has_the_network_rules() {
    let root = tempfile::tempdir().unwrap();
    let (sandbox, _) = detected(&root.path().canonicalize().unwrap());
    let network = sandbox.with_network_access().unwrap();
    let spec = || CommandSpec {
        program: "/usr/bin/true".to_owned(),
        args: Vec::new(),
        cwd: None,
        extra_env: Vec::new(),
    };
    let profile = |wrapped: WrappedCommand| {
        let at = wrapped.args.iter().position(|arg| arg == "-p").unwrap();
        wrapped.args[at + 1].clone()
    };
    let isolated = profile(sandbox.wrap(spec()).unwrap());
    let networked = profile(network.wrap(spec()).unwrap());
    assert!(!isolated.contains("network-"), "{isolated}");
    assert!(!isolated.contains("trustd"), "{isolated}");
    assert_eq!(
        networked,
        format!("{isolated}{}", super::super::base::NETWORK)
    );
}

/// A detected sandbox whose project root is `root/w` and whose scratch is `root/scratch`.
fn detected(root: &Path) -> (SeatbeltSandbox, PathBuf) {
    let workspace = root.join("w");
    std::fs::create_dir(&workspace).unwrap();
    let config = SandboxConfig::new(workspace.clone()).scratch_dir(root.join("scratch"));
    let sandbox = SeatbeltSandbox::detect(config)
        .expect("Seatbelt must be available where these tests run; they fail instead of skipping");
    (sandbox, workspace)
}

// Given: a host where sandbox-exec works, and a process already confined by a tool command's
// profile / When: the probe runs inside it / Then: applying the probe profile fails, and that real
// output is reported as nesting inside another sandbox with tools left disabled. (Applying the
// very same profile again is allowed by Seatbelt, so the outer profile is a different one.)
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn a_nested_probe_fails_closed_and_names_nesting() {
    let dir = tempfile::tempdir().unwrap();
    let (sandbox, _workspace) = detected(&dir.path().canonicalize().unwrap());
    let outer =
        SeatbeltProfile::compile_launch(&sandbox.prepare_wrap(&mut |_| {}).unwrap().0).unwrap();
    let probe = SeatbeltProfile::compile_launch(&probe_snapshot()).unwrap();
    let mut command = crate::owned::OwnedCommand::new(SANDBOX_EXEC);
    command
        .args(outer.sandbox_exec_args())
        .args(["--", SANDBOX_EXEC])
        .args(probe.sandbox_exec_args())
        .args(["--", PROBE_TARGET])
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let output = crate::owned::OwnedSession::spawn(&mut command)
        .unwrap()
        .output(None)
        .unwrap();
    let detail = detail(classify_probe(output.status, &output.stderr));
    assert!(detail.contains("inside another sandbox"), "{detail}");
}

// Given: a region root that is not UTF-8 (APFS cannot hold such a name, but another mounted file
// system can), and a directory named as its lossy UTF-8 conversion / When: wrapped, and when the
// compiled profile runs directly / Then: the wrap refuses it instead of passing a different path,
// and the parameter carries the exact bytes, so the lossy-named directory stays denied while the
// rest of the profile still applies.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn a_non_utf8_parameter_is_refused_by_the_wrap_and_carried_exactly_by_the_profile() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (sandbox, workspace) = detected(&root);
    let lossy = root.join("bad\u{fffd}");
    std::fs::create_dir(&lossy).unwrap();
    let raw = root.join(OsStr::from_bytes(b"bad\xff"));
    let mut regions = sandbox
        .prepare_wrap(&mut |_| {})
        .unwrap()
        .0
        .regions()
        .to_vec();
    regions.push(SnapshotRegion {
        root: raw,
        access: Some(PathAccess::ReadWrite),
        identity: None,
    });
    let snapshot = BoundarySnapshot::from_regions(regions);
    let spec = CommandSpec {
        program: "/usr/bin/true".to_owned(),
        args: Vec::new(),
        cwd: None,
        extra_env: Vec::new(),
    };
    assert!(matches!(
        sandbox.wrap_snapshot(&snapshot, &[], spec),
        Err(SandboxError::InvalidSpec { detail }) if detail.contains("UTF-8")
    ));

    let profile = SeatbeltProfile::compile_launch(&snapshot).unwrap();
    let mut command = crate::owned::OwnedCommand::new(SANDBOX_EXEC);
    command
        .args(profile.sandbox_exec_args())
        .args(["--", "/bin/sh", "-c"])
        .arg("echo x > \"$1/new\" && ! (echo x > \"$2/new\") 2>/dev/null")
        .arg("sh")
        .arg(&workspace)
        .arg(&lossy)
        .env_clear()
        .current_dir(&workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = crate::owned::OwnedSession::spawn(&mut command)
        .unwrap()
        .output(None)
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(workspace.join("new").is_file() && !lossy.join("new").exists());
}
