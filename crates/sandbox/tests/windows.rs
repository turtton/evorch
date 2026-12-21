#![cfg(windows)]
use sandbox::{
    CredentialStore, FileCredentialStore, SandboxConfig, ScratchRoot, Secret,
    attachments::{AttachmentRoot, OFlags},
    owned::{OwnedCommand, OwnedSession},
};
use std::{io::Write, process::Stdio};

#[test]
fn unsupported_isolation_never_launches_a_named_program() {
    let root = tempfile::tempdir().unwrap();
    let config = SandboxConfig::new(root.path().to_owned());
    let ledger = sandbox::SpawnLedger::new();
    assert!(sandbox::production_sandbox(config.clone().allow_network(true)).is_err());
    assert!(sandbox::platform::detect_owned(config.clone().allow_network(true), &ledger).is_err());
    let unowned = sandbox::production_sandbox(config.clone()).unwrap();
    let owned = sandbox::platform::detect_owned(config.clone(), &ledger).unwrap();
    for platform in [owned, unowned] {
        let network = platform.with_network_access().unwrap();
        assert!(network.with_network_access().is_err());
        let command = sandbox::CommandSpec {
            program: "cmd.exe".into(),
            args: vec![],
            cwd: None,
            extra_env: vec![],
        };
        assert!(network.wrap(command.clone()).is_err());
        assert!(platform.wrap(command).is_err());
    }
    assert_eq!(ledger.child_stats().registered, 0);
    ledger.close_fence();
    assert!(sandbox::platform::detect_owned(config, &ledger).is_err());
}

#[tokio::test]
async fn planned_shell_keeps_the_ready_gate_and_its_original_ledger() {
    use sandbox::{
        PlannedSandbox, Sandbox, SpawnLedger,
        exec::{ProcessSpec, ShellLaunch, ShellSpec},
    };
    let root = tempfile::tempdir().unwrap();
    let config = SandboxConfig::new(root.path().to_owned());
    let ledger = SpawnLedger::new();
    let sandbox = PlannedSandbox::new(config.clone(), ledger.clone());
    let spec = || ShellSpec {
        script: "exit 0".into(),
        interactive: false,
        cwd: None,
        extra_env: vec![],
    };
    let checker = || ProcessSpec::CommentChecker {
        program: "unused.exe".into(),
        prompt: String::new(),
        cwd: root.path().to_owned(),
        forbidden: vec![].into(),
    };
    assert!(sandbox.with_network_access().is_err());
    assert!(sandbox.prepare_shell(spec()).is_err());
    assert!(sandbox.prepare_process(checker()).is_err());
    assert_eq!(ledger.child_stats().registered, 0);
    sandbox.initialize().unwrap();
    sandbox.initialize().unwrap();
    assert!(sandbox.prepare_process(checker()).is_ok());
    let network = sandbox.with_network_access().unwrap();
    assert!(network.prepare_process(checker()).is_err());
    assert!(network.prepare_shell(spec()).is_err());
    let read = || ShellSpec {
        script: "curl --head https://example.org/artifact".into(),
        ..spec()
    };
    assert!(
        network
            .prepare_shell(ShellSpec {
                interactive: true,
                ..read()
            })
            .is_err()
    );
    assert!(
        network
            .prepare_shell(ShellSpec {
                extra_env: vec![("HOME".into(), "x".into())],
                ..read()
            })
            .is_err()
    );
    let ShellLaunch::PublicRead(plan) = network.prepare_shell(read()).unwrap() else {
        panic!("a network command must not resolve to a child")
    };
    assert!(plan.belongs_to(&ledger));
    assert!(plan.matches_review("curl --head https://example.org/artifact"));
    assert!(!plan.matches_review("curl https://example.org/artifact"));
    assert!(!plan.belongs_to(&SpawnLedger::new()));
    let request = plan.into_request();
    assert!(request.is_head());
    assert_eq!(request.url().as_str(), "https://example.org/artifact");
    assert_eq!(ledger.child_stats().registered, 0);
    let (_sender, cancel) = tokio::sync::watch::channel(false);
    let unowned = sandbox::platform::detect(config).unwrap();
    let ShellLaunch::Isolated(plan) = unowned.prepare_shell(spec()).unwrap() else {
        panic!("must remain isolated")
    };
    assert!(plan.spawn(None, cancel.clone(), None, true).await.is_err());
    let ShellLaunch::Isolated(plan) = sandbox.prepare_shell(spec()).unwrap() else {
        panic!("must remain isolated")
    };
    assert!(
        plan.spawn(Some(&SpawnLedger::new()), cancel.clone(), None, true)
            .await
            .is_err()
    );
    let ShellLaunch::Isolated(plan) = sandbox.prepare_shell(spec()).unwrap() else {
        panic!("must remain isolated")
    };
    let mut child = plan.spawn(None, cancel, None, true).await.unwrap();
    assert!(child.wait().await.unwrap().success());
    ledger.close_fence();
    ledger.join_workers().await.unwrap();
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (1, 1, 0)
    );
}

// Given a missing parent, every named operation rejects a Windows alias before
// it can create the parent, open a device or detach a different directory.
#[test]
fn scratch_rejects_windows_aliases_before_accessing_the_parent() {
    use std::io::ErrorKind::InvalidInput;
    let temp = tempfile::tempdir().unwrap();
    let root = ScratchRoot::at(temp.path().join("scratch"));
    for name in ["NUL.txt", "com1.log", "trailing."] {
        assert_eq!(root.dir(name).unwrap_err().kind(), InvalidInput);
        assert_eq!(root.prepare(name).unwrap_err().kind(), InvalidInput);
        assert_eq!(root.exists(name).unwrap_err().kind(), InvalidInput);
        assert_eq!(
            root.discard_deferred(name).unwrap_err().kind(),
            InvalidInput
        );
        let error = root.remove_bounded(name, 1).unwrap_err();
        assert_eq!(error.source.kind(), InvalidInput);
        assert_eq!(error.removed_entries, 0);
        assert!(!root.parent().try_exists().unwrap());
    }
}

#[test]
fn private_scopes_retain_files_and_refuse_aliases() {
    let temp = tempfile::tempdir().unwrap();
    let root = ScratchRoot::at(temp.path().join("scratch"));
    assert!(!root.exists("thread").unwrap());
    let dir = root.prepare("thread").unwrap();
    assert!(root.exists("thread").unwrap());
    std::fs::write(dir.join("output"), b"hello").unwrap();
    let first = root.remove_bounded("thread", 1).unwrap();
    assert_eq!(first.removed_entries, 1);
    assert!(!first.complete);
    assert!(root.exists("thread").unwrap());
    assert!(root.remove_bounded("thread", 8).unwrap().complete);
    assert!(!root.exists("thread").unwrap());
    let attachments = AttachmentRoot::at(temp.path().join("attachments"));
    let lock = attachments.lock_thread("t").unwrap();
    assert!(attachments.try_lock_thread("t").is_err());
    drop(lock);
    let _lock = attachments.try_lock_thread("t").unwrap();
    let files = attachments.files("t").unwrap();
    assert!(files.file("CON", OFlags::RDONLY).is_err());
    let mut source = files
        .file("input", OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY)
        .unwrap();
    source.write_all(b"hello").unwrap();
    files.promote_to("input", &files, "out").unwrap();
    assert_eq!(files.names().unwrap(), vec!["out"]);
    drop(source);
    drop(files);
    attachments.remove_thread("t").unwrap();
}

#[test]
fn credentials_round_trip_below_a_private_dacl() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("credentials");
    let store = FileCredentialStore::open(&dir).unwrap();
    store
        .set("example", &Secret::from("test".to_owned()))
        .unwrap();
    drop(store);
    let store = FileCredentialStore::open(&dir).unwrap();
    assert_eq!(store.get("example").unwrap().unwrap().expose(), "test");
    store.delete("example").unwrap();
    assert!(store.get("example").unwrap().is_none());
}

#[test]
fn trusted_child_is_owned_before_its_first_instruction() {
    let mut command = OwnedCommand::new(
        std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32")
            .join("cmd.exe"),
    );
    command
        .args(["/d", "/c", "echo", "hello"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = OwnedSession::spawn(&mut command).unwrap();
    assert!(child.id().is_some());
    let mut stdout = child.take_stdout().unwrap();
    let mut stderr = child.take_stderr().unwrap();
    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "{status}: {}",
        std::io::read_to_string(&mut stderr).unwrap()
    );
    assert_eq!(
        std::io::read_to_string(&mut stdout).unwrap().trim(),
        "hello"
    );
    assert!(child.id().is_none());
}

#[test]
fn directory_walk_uses_bounded_fresh_cursors_and_rejects_links() {
    use sandbox::{PathAccess, pinned::*};
    let base = tempfile::tempdir().unwrap();
    let root = base.path().canonicalize().unwrap();
    let inside = root.join("project");
    std::fs::create_dir(&inside).unwrap();
    std::fs::write(inside.join("alpha"), b"first").unwrap();
    std::fs::write(inside.join("beta"), b"second").unwrap();
    let regions = ResolvedRegions::single(&inside, PathAccess::ReadOnly);
    let directory = regions.select(&inside).unwrap().open().unwrap().into_fd();
    assert_eq!(
        list_directory_names_bounded(&directory, 1).unwrap().len(),
        1
    );
    assert_eq!(list_directory_names(&directory).unwrap().len(), 2);
    assert!(open_child_file(&directory, std::ffi::OsStr::new("alpha:stream")).is_err());
    assert!(open_child_file(&directory, std::ffi::OsStr::new("..")).is_err());
    std::fs::hard_link(inside.join("alpha"), root.join("outside")).unwrap();
    assert!(
        regions
            .select(&inside.join("alpha"))
            .unwrap()
            .open()
            .is_err()
    );
}

#[test]
fn upload_names_and_regions_are_checked_twice() {
    use sandbox::{BoundaryRegion, PathAccess, upload::UploadBatch};
    let base = tempfile::tempdir().unwrap();
    let mut batch = UploadBatch::new_in(base.path(), &[]).unwrap();
    batch
        .write(std::ffi::OsStr::new("報告書.txt"), b"report")
        .unwrap();
    assert_eq!(std::fs::read(&batch.paths()[0]).unwrap(), b"report");
    assert!(
        batch
            .write(std::ffi::OsStr::new("file:alternate"), b"")
            .is_err()
    );
    assert!(
        batch
            .check_regions(&[BoundaryRegion {
                path: base.path().to_owned(),
                access: PathAccess::ReadOnly,
                identity: None,
                fixed_root: false,
            }])
            .is_err()
    );
}

#[test]
fn replay_creates_link_parents_before_resolving_directory_targets() {
    let mut links: [(&str, &[u8]); 2] = [("a-link", b"z-dir"), ("z-dir/inner", b"../tracked.txt")];
    for _ in 0..2 {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("tracked.txt"), "original").unwrap();
        if let Err((name, error)) = sandbox::pinned::restore_local_links(tmp.path(), &links) {
            if error.raw_os_error() == Some(1314) && std::env::var_os("GITHUB_ACTIONS").is_none() {
                eprintln!("Creating symbolic links requires Developer Mode or privilege");
                return;
            }
            panic!("{name}: {error}");
        }
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("a-link/inner")).unwrap(),
            "original"
        );
        links.reverse();
    }
}

// The subprocess owns both the worker and its temporary base. Never point a
// test scan at a developer's real temporary directory.
#[test]
fn orphan_collection_requires_proof_age_and_an_idle_root() {
    use sandbox::scratch::{
        request_orphan_scratch_cleanup, resume_scratch_cleanup, stop_scratch_cleanup,
    };
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        path::Path,
        time::{Duration, Instant, UNIX_EPOCH},
    };
    const ENV: &str = "EVORCH_TEST_ORPHAN_BASE";
    let Some(base) = std::env::var_os(ENV) else {
        let temp = tempfile::tempdir().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "orphan_collection_requires_proof_age_and_an_idle_root",
                "--nocapture",
            ])
            .env("TMP", temp.path())
            .env("TEMP", temp.path())
            .env(ENV, temp.path())
            .status()
            .unwrap();
        assert!(result.success());
        return;
    };
    let base = Path::new(&base);
    assert_eq!(
        fs::canonicalize(std::env::temp_dir()).unwrap(),
        fs::canonicalize(base).unwrap()
    );
    let marker = ".evorch-scratch.json";
    let age = |dir: &Path| {
        fs::File::options()
            .write(true)
            .open(dir.join(marker))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(100))
            .unwrap();
    };
    let barrier = || {
        let last = ScratchRoot::ephemeral().unwrap();
        let path = last.parent().to_owned();
        drop(last);
        let start = Instant::now();
        while path.try_exists().unwrap() {
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "cleanup worker stalled"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let scan = || {
        request_orphan_scratch_cleanup().unwrap();
        barrier();
    };
    let owner = base.join("保管元");
    let digest = format!("{:x}", Sha256::digest(owner.as_os_str().as_encoded_bytes()));
    let fixed = ScratchRoot::fixed_for_owner(&digest[..8], &digest, &owner).unwrap();
    fixed.prepare("thread").unwrap();
    let path = fixed.parent().to_owned();
    let attachments = AttachmentRoot::for_scope(&owner);
    let held = attachments.prepare().unwrap();
    let files = attachments.path().to_owned();
    drop(attachments);
    scan();
    assert!(path.exists() && files.exists());
    age(&path);
    age(&files);
    scan();
    assert!(path.exists() && files.exists(), "live leases");
    fs::create_dir(&owner).unwrap();
    drop(held);
    drop(fixed);
    scan();
    assert!(path.exists() && files.exists(), "live owner");
    fs::remove_dir(&owner).unwrap();
    fs::write(path.join(".owner"), "wrong").unwrap();
    scan();
    assert!(
        path.exists() && !files.exists(),
        "digest mismatch retains fixed root"
    );
    fs::write(path.join(".owner"), digest).unwrap();

    let make = |prefix: &str, kind: &str| {
        let dir = base.join(format!("{prefix}{}", uuid::Uuid::new_v4()));
        windows_security::create_private(&dir).unwrap();
        use windows_sys::Win32::Storage::FileSystem::*;
        let mut file = windows_security::create_file(
            &dir.join(marker),
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            0,
            CREATE_NEW,
        )
        .unwrap();
        file.write_all(
            &serde_json::to_vec(&serde_json::json!({"version":1,"kind":kind,"owner":null}))
                .unwrap(),
        )
        .unwrap();
        drop(file);
        age(&dir);
        dir
    };
    let fresh = make("evo-", "standalone");
    fs::File::options()
        .write(true)
        .open(fresh.join(marker))
        .unwrap()
        .set_modified(std::time::SystemTime::now())
        .unwrap();
    let future = make("evo-", "standalone");
    fs::File::options()
        .write(true)
        .open(future.join(marker))
        .unwrap()
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(86400))
        .unwrap();
    let standalone = make("evo-", "standalone");
    let ephemeral = make("evo-user-", "ephemeral");
    let mismatch = make("evo-user-", "standalone");
    let unmarked = make("evo-", "standalone");
    fs::remove_file(unmarked.join(marker)).unwrap();
    let unsafe_tree = make("evo-", "standalone");
    let outside = base.join("outside");
    fs::write(&outside, b"preserved").unwrap();
    fs::hard_link(&outside, unsafe_tree.join("alias")).unwrap();
    request_orphan_scratch_cleanup().unwrap();
    stop_scratch_cleanup().unwrap();
    resume_scratch_cleanup().unwrap();
    barrier();
    assert!(!path.exists(), "idle fixed scratch");
    assert!(!standalone.exists() && !ephemeral.exists());
    assert!(mismatch.exists() && unmarked.exists());
    assert!(fresh.exists() && future.exists());
    assert!(unsafe_tree.join(marker).exists());
    assert_eq!(fs::read(outside).unwrap(), b"preserved");
    stop_scratch_cleanup().unwrap();
}

#[test]
fn conpty_registers_before_return_and_reaps_the_tree() {
    use sandbox::{ChildKind, SpawnLedger, owned::OwnedPtyCommand};
    use std::{io::Read, process::Command, time::Duration};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, WAIT_OBJECT_0},
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };
    const CASE: &str = "conpty_registers_before_return_and_reaps_the_tree";
    const ARG: &str = r#"space "quote" 日本語\"#;
    let exe = std::env::current_exe().unwrap();
    match std::env::var("EVORCH_CONPTY_CHILD").as_deref() {
        Ok("leaf") => {
            std::thread::sleep(Duration::from_secs(45));
            return;
        }
        Ok("parent") => {
            assert!(std::env::args().any(|arg| arg == ARG));
            let mut child = Command::new(&exe)
                .args(["--exact", CASE])
                .env("EVORCH_CONPTY_CHILD", "leaf")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            std::fs::write("pid", child.id().to_string()).unwrap();
            // ConPTY renders screen updates and may coalesce a short
            // message with the following flood. Hold it until acknowledged.
            println!("READY");
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "ack");
            // A disconnected output consumer must not prevent cancellation.
            let _ = std::io::stdout().write_all(&vec![b'x'; 256 * 1024]);
            let _ = child.wait();
            return;
        }
        _ => {}
    }
    let tmp = tempfile::tempdir().unwrap();
    let mut cmd = OwnedPtyCommand::new(&exe);
    cmd.current_dir(tmp.path())
        .args(["--exact", CASE, "--nocapture", "--skip", ARG])
        .env("EVORCH_CONPTY_CHILD", "parent");
    let ledger = SpawnLedger::new();
    let size = portable_pty::PtySize {
        cols: 100,
        rows: 24,
        pixel_width: 0,
        pixel_height: 0,
    };
    let (mut child, master) = ledger
        .admit()
        .unwrap()
        .spawn_owned_pty(ChildKind::ShellJob, None, &cmd, size)
        .unwrap();
    assert_eq!(ledger.child_stats().registered, 1);
    master
        .resize(portable_pty::PtySize { cols: 80, ..size })
        .unwrap();
    let mut read = master.try_clone_reader().unwrap();
    let mut write = master.take_writer().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 1024];
        while let Ok(n) = read.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut output = Vec::new();
    let start = std::time::Instant::now();
    for needle in [b"READY", b"xxxxx"] {
        while !output.windows(needle.len()).any(|w| w == needle) {
            let limit = Duration::from_secs(15).saturating_sub(start.elapsed());
            let chunk = rx.recv_timeout(limit).unwrap_or_else(|error| {
                panic!(
                    "{error:?}, child {:?}, pid {:?}, output {:?}",
                    child.try_wait(),
                    std::fs::read_to_string(tmp.path().join("pid")),
                    String::from_utf8_lossy(&output)
                );
            });
            output.extend(chunk);
            assert!(output.len() < 32768);
        }
        if needle == b"READY" {
            write.write_all(b"ack\n").unwrap();
        }
    }
    drop(rx);
    let pid = std::fs::read_to_string(tmp.path().join("pid"))
        .unwrap_or_else(|e| panic!("{e} {:?}", String::from_utf8_lossy(&output)))
        .parse()
        .unwrap();
    // SAFETY: keep the leaf handle through the wait to avoid PID reuse.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    assert!(!handle.is_null());
    child.kill_and_wait().unwrap();
    drop(master);
    // SAFETY: the successful open above transfers one process handle.
    unsafe {
        let status = WaitForSingleObject(handle, 5000);
        CloseHandle(handle);
        assert_eq!(status, WAIT_OBJECT_0);
    }
    assert_eq!(ledger.child_stats().reaped, 1);
    assert_eq!(ledger.child_stats().unconfirmed, 0);
}

#[tokio::test]
async fn verifier_admits_one_exact_request_on_its_original_ledger() {
    use sandbox::{
        SpawnLedger,
        exec::{ProcessSpec, ShellLaunch, ShellSpec},
        platform::detect_benchmark_verifier,
    };
    use std::{
        collections::BTreeMap,
        path::PathBuf,
        time::{Duration, Instant},
    };
    use windows_security::appcontainer::Verifier;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("verification");
    windows_security::create_private(&root).unwrap();
    let protected = BTreeMap::from([(PathBuf::from("verify.exe"), b"inert".to_vec())]);
    let plan = || {
        Verifier::bind(
            "./verify.exe",
            &["two words".into(), "".into()],
            &protected,
            protected
                .iter()
                .map(|(path, bytes)| (path.as_path(), Some(bytes.as_slice()))),
        )
        .unwrap()
    };
    let ledger = SpawnLedger::new();
    let detect = || detect_benchmark_verifier(root.clone(), &ledger, plan()).unwrap();
    let script = plan().command().to_string();
    let request = || ShellSpec {
        script: script.clone(),
        cwd: Some(root.clone()),
        extra_env: vec![],
        interactive: false,
    };
    let sandbox = detect();
    assert!(sandbox.with_network_access().is_err());
    assert!(
        sandbox
            .prepare_process(ProcessSpec::GitDiff {
                cwd: root.clone(),
                path: None
            })
            .is_err()
    );
    for bad in [
        ShellSpec {
            script: format!("{script} "),
            ..request()
        },
        ShellSpec {
            script: "echo other".into(),
            ..request()
        },
        ShellSpec {
            interactive: true,
            ..request()
        },
        ShellSpec {
            cwd: None,
            ..request()
        },
        ShellSpec {
            cwd: Some(root.join("other")),
            ..request()
        },
        ShellSpec {
            extra_env: vec![("TEST".into(), "value".into())],
            ..request()
        },
    ] {
        assert!(sandbox.prepare_shell(bad).is_err());
    }
    assert!(sandbox.prepare_shell(request()).is_ok());
    assert!(sandbox.prepare_shell(request()).is_err());

    let launch = || {
        let ShellLaunch::Isolated(launch) = detect().prepare_shell(request()).unwrap() else {
            panic!("expected an isolated verifier")
        };
        launch
    };
    let (_cancel, stop) = tokio::sync::watch::channel(false);
    let end = Some(Instant::now() + Duration::from_secs(10));
    let other = SpawnLedger::new();
    for (owner, deadline, synchronous) in [
        (None, end, true),
        (Some(&ledger), None, true),
        (Some(&ledger), end, false),
        (Some(&other), end, true),
    ] {
        assert!(
            launch()
                .spawn_supervised(owner, stop.clone(), deadline, synchronous)
                .await
                .is_err()
        );
    }
    assert!(
        launch()
            .spawn(Some(&ledger), stop.clone(), end, true)
            .await
            .is_err()
    );
    let ready = launch();
    let sandbox = detect();
    ledger.close_fence();
    assert!(detect_benchmark_verifier(root.clone(), &ledger, plan()).is_err());
    assert!(sandbox.prepare_shell(request()).is_err());
    assert!(
        ready
            .spawn_supervised(Some(&ledger), stop, end, true)
            .await
            .is_err()
    );
    for owner in [&ledger, &other] {
        assert_eq!(owner.child_stats().registered, 0);
        assert_eq!(owner.worker_stats().spawned, 0);
    }
}

#[test]
fn benchmark_agents_require_a_private_workspace_and_a_live_owner() {
    use sandbox::{
        SpawnLedger,
        exec::{ProcessSpec, ShellLaunch, ShellSpec},
        platform::detect_benchmark,
    };
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().canonicalize().unwrap();
    let root = parent.join("trial");
    let ledger = SpawnLedger::new();
    let detect = || detect_benchmark(root.clone(), Some(&ledger));
    assert!(detect().is_err());
    windows_security::create_private(&root).unwrap();
    assert!(detect_benchmark(root.clone(), None).is_err());
    let dos = windows_security::installation::Directory::pin(&root).unwrap();
    assert!(detect_benchmark(dos.dos_path().unwrap().to_owned(), Some(&ledger)).is_err());
    let agent = detect().unwrap();
    assert!(agent.with_network_access().is_err());
    assert!(
        agent
            .prepare_process(ProcessSpec::GitDiff {
                cwd: root.clone(),
                path: None
            })
            .is_err()
    );
    let spec = || ShellSpec {
        script: "type answer.txt".into(),
        cwd: Some(root.clone()),
        interactive: false,
        extra_env: vec![],
    };
    assert!(matches!(
        agent.prepare_shell(spec()),
        Ok(ShellLaunch::Isolated(_))
    ));
    for request in [
        ShellSpec {
            interactive: true,
            ..spec()
        },
        ShellSpec {
            extra_env: vec![("HOME".into(), "other".into())],
            ..spec()
        },
        ShellSpec {
            cwd: Some(parent),
            ..spec()
        },
    ] {
        assert!(agent.prepare_shell(request).is_err());
    }
    ledger.close_fence();
    assert!(detect().is_err());
    assert!(agent.prepare_shell(spec()).is_err());
    assert_eq!(ledger.child_stats().registered, 0);
}

#[tokio::test]
async fn replay_measurement_rejects_an_unbound_owner_and_an_expired_launch() {
    use sandbox::{DirectSandbox, Sandbox, SpawnLedger, exec::ProcessSpec, platform};
    use windows_security::measurement::{Baseline, ORIGIN_DIR};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap().join("replay");
    windows_security::create_private(&root).unwrap();
    let git = root.join(".git");
    std::fs::create_dir_all(git.join(ORIGIN_DIR)).unwrap();
    std::fs::write(git.join("config"), "").unwrap();
    std::fs::write(git.join(ORIGIN_DIR).join("config"), "").unwrap();
    let baseline = Baseline::capture(&root, &"a".repeat(40)).unwrap();
    let spec = || ProcessSpec::EvalMeasurement(baseline.clone());
    let config = SandboxConfig::new(root).isolate_processes();
    let ledger = SpawnLedger::new();
    let platform = platform::detect_owned(config.clone(), &ledger).unwrap();
    assert!(
        DirectSandbox::new_unchecked()
            .prepare_process(spec())
            .is_err()
    );
    assert!(
        platform::detect(config)
            .unwrap()
            .prepare_process(spec())
            .is_err()
    );
    assert!(
        platform
            .with_network_access()
            .unwrap()
            .prepare_process(spec())
            .is_err()
    );
    let launch = || platform.prepare_process(spec()).unwrap();
    assert!(launch().spawn(Some(ledger.clone())).await.is_err());
    let (_keep, cancel) = tokio::sync::watch::channel(false);
    let expired = tokio::time::Instant::now();
    assert!(
        launch()
            .spawn_until(Some(SpawnLedger::new()), &cancel, expired)
            .await
            .is_err()
    );
    assert!(
        matches!(launch().spawn_until(Some(ledger.clone()),&cancel,expired).await,
        Err(error) if error.kind()==std::io::ErrorKind::TimedOut)
    );
    ledger.close_fence();
    ledger.join_workers().await.unwrap();
    assert_eq!(ledger.child_stats(), Default::default());
}

#[tokio::test]
async fn limited_pipe_capture_discards_partial_output_and_retires_the_job() {
    use sandbox::{
        SpawnLedger,
        exec::{ShellLaunch, ShellSpec},
        owned::PipeChild,
        platform,
    };
    let dir = tempfile::tempdir().unwrap();
    let ledger = SpawnLedger::new();
    let sandbox =
        platform::detect_owned(SandboxConfig::new(dir.path().to_owned()), &ledger).unwrap();
    for cancel_now in [false, true] {
        let ShellLaunch::Isolated(command) = sandbox
            .prepare_shell(ShellSpec {
                script: "echo partial&&set /p wait=".into(),
                interactive: false,
                cwd: None,
                extra_env: vec![],
            })
            .unwrap()
        else {
            panic!("expected isolation")
        };
        let (stop, cancel) = tokio::sync::watch::channel(false);
        let mut child = PipeChild::Isolated(
            command
                .spawn(Some(&ledger), cancel.clone(), None, false)
                .await
                .unwrap(),
        );
        if cancel_now {
            stop.send(true).unwrap();
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let error = child.output_until(&cancel, deadline, 2).await.unwrap_err();
        assert_eq!(
            error.kind(),
            if cancel_now {
                std::io::ErrorKind::Interrupted
            } else {
                std::io::ErrorKind::FileTooLarge
            }
        );
        assert_eq!(child.group().id(), None);
    }
    ledger.close_fence();
    ledger.join_workers().await.unwrap();
    assert_eq!(ledger.child_stats().reaped, 2);
    assert_eq!(ledger.child_stats().unconfirmed, 0);
}
