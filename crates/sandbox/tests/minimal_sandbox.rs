//! The worker sandbox hides everything but its own files (ADR 0039; on macOS
//! ADR 0052 step 10). Needs bubblewrap with user namespaces, or Seatbelt on
//! macOS: `cargo test -p sandbox --test minimal_sandbox -- --ignored`.

use std::path::{Path, PathBuf};

use sandbox::owned::OwnedSession;
use sandbox::{CommandSpec, MinimalSandbox, Sandbox, WrappedCommand};

/// Runs the wrapped command guard-owned: stdin is /dev/null, both output streams piped.
fn run(wrapped: &WrappedCommand) -> std::process::Output {
    let mut command = wrapped.to_owned_command();
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    OwnedSession::spawn(&mut command)
        .unwrap()
        .output(None)
        .unwrap()
}

/// `/bin/sh` on macOS executes bash through `/private/var/select/sh`, a second
/// program the sandbox would refuse.
fn shell() -> PathBuf {
    let shell = if cfg!(target_os = "macos") {
        "/bin/bash"
    } else {
        "/bin/sh"
    };
    PathBuf::from(shell).canonicalize().unwrap()
}

fn run_program(
    program: &Path,
    args: &[&str],
    forward: &[&str],
) -> (std::process::Output, MinimalSandbox) {
    let sandbox =
        MinimalSandbox::detect(program, forward).expect("the sandbox and the program's libraries");
    let wrapped = sandbox
        .wrap(CommandSpec {
            program: sandbox.executable().to_string_lossy().into_owned(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            cwd: None,
            extra_env: Vec::new(),
        })
        .unwrap();
    (run(&wrapped), sandbox)
}

fn run_in_sandbox(script: &str, forward: &[&str]) -> (String, MinimalSandbox) {
    let (output, sandbox) = run_program(&shell(), &["-c", script], forward);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    (String::from_utf8(output.stdout).unwrap(), sandbox)
}

#[test]
#[ignore = "requires the platform sandbox"]
fn the_program_sees_no_host_secret_workspace_or_environment() {
    let host = tempfile::tempdir().unwrap();
    let credential = host.path().join("credential-sentinel");
    std::fs::write(&credential, "TOP-SECRET-FILE").unwrap();
    // SAFETY: this ignored test runs alone in its process.
    unsafe {
        std::env::set_var("EVORCH_SENTINEL_SECRET", "TOP-SECRET-ENV");
        std::env::set_var("LD_LIBRARY_PATH", "/lib-from-host");
    }
    let script = format!(
        "export -p; echo ---; for entry in /* /tmp/*; do echo \"$entry\"; done; echo ---; \
         if [ -e '{credential}' ]; then echo FILE-VISIBLE; fi; \
         for entry in '{host}'/*; do echo \"host:$entry\"; done; \
         if [ -e \"$HOME\" ] && [ -n \"$HOME\" ]; then echo HOME-VISIBLE; fi; \
         if [ -r /proc/net/dev ]; then \
           read -r line < /proc/net/dev && echo \"$line\"; \
           while read -r name rest; do echo \"iface:$name\"; done < /proc/net/dev; \
         fi",
        credential = credential.display(),
        host = host.path().display()
    );
    let (output, sandbox) = run_in_sandbox(&script, &["LD_LIBRARY_PATH"]);

    let (environment, rest) = output.split_once("---\n").unwrap();
    let (listing, probes) = rest.split_once("---\n").unwrap();
    assert!(!output.contains("TOP-SECRET"), "{output}");
    assert!(
        !probes.contains("FILE-VISIBLE") && !probes.contains("HOME-VISIBLE"),
        "{probes}"
    );
    for forbidden in [
        "HOME",
        "PATH",
        "TERM",
        "LANG",
        "LC_ALL",
        "EVORCH_SENTINEL_SECRET",
    ] {
        assert!(
            !environment.contains(&format!("declare -x {forbidden}")),
            "{forbidden} in {environment}"
        );
    }
    assert!(environment.contains("declare -x LD_LIBRARY_PATH=\"/lib-from-host\""));
    assert!(
        probes.contains(&format!("host:{}/*\n", host.path().display())),
        "{probes}"
    );
    if cfg!(target_os = "linux") {
        only_mounted_directories_and_loopback(&sandbox, listing, probes);
    }
}

fn only_mounted_directories_and_loopback(sandbox: &MinimalSandbox, listing: &str, probes: &str) {
    // Only the directories holding mounted files, plus the private tmpfs, /dev and /proc.
    let mut allowed: Vec<String> = ["/dev", "/proc", "/tmp"].map(String::from).into();
    allowed.extend(sandbox.mount_points().iter().filter_map(|path| {
        path.components()
            .nth(1)
            .map(|first| format!("/{}", first.as_os_str().to_string_lossy()))
    }));
    for entry in listing.lines().filter(|entry| !entry.starts_with("/tmp/")) {
        assert!(
            allowed.iter().any(|top| top == entry),
            "unexpected {entry} (allowed {allowed:?})"
        );
    }
    assert!(
        listing
            .lines()
            .all(|entry| !entry.starts_with("/tmp/") || entry == "/tmp/*"),
        "tmpfs is empty: {listing}"
    );
    // No network: only the loopback interface exists, and it is down.
    let interfaces: Vec<_> = probes
        .lines()
        .filter(|line| line.starts_with("iface:"))
        .collect();
    assert!(
        interfaces
            .iter()
            .all(|line| line.contains("Inter-") || line.contains("face") || line.contains("lo:")),
        "{interfaces:?}"
    );
}

#[test]
#[ignore = "requires the platform sandbox"]
fn a_relative_symlinked_program_is_mounted_and_run_by_its_resolved_path() {
    let directory = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(shell(), directory.path().join("tool")).unwrap();
    // The relative path is resolved against the working directory; this ignored test
    // runs alone in its process.
    std::env::set_current_dir(directory.path()).unwrap();

    let sandbox = MinimalSandbox::detect(Path::new("tool"), &[]).expect("the platform sandbox");

    assert_eq!(sandbox.executable(), shell());
    assert!(sandbox.mount_points().contains(&shell()));
    let wrapped = sandbox
        .wrap(CommandSpec {
            program: sandbox.executable().to_string_lossy().into_owned(),
            args: vec!["-c".into(), "echo resolved".into()],
            cwd: None,
            extra_env: Vec::new(),
        })
        .unwrap();
    let output = run(&wrapped);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "resolved\n");
}

/// The macOS replacements for bubblewrap's namespaces (ADR 0052, step 10):
/// each test shows one path the profile closes, next to what stays open.
#[cfg(target_os = "macos")]
mod seatbelt {
    use std::net::TcpListener;
    use std::process::Command;

    use super::*;

    // Given: a sandboxed shell / When: it lists, writes and reads back its TMPDIR /
    // Then: the directory starts empty, is its own, and is removed with the sandbox.
    #[test]
    #[ignore = "requires the platform sandbox"]
    fn the_private_temporary_directory_is_fresh_writable_and_removed() {
        let (output, sandbox) = run_in_sandbox(
            "for entry in \"$TMPDIR\"/*; do echo \"before:$entry\"; done; \
             echo written > \"$TMPDIR/file\"; read -r line < \"$TMPDIR/file\"; \
             echo \"read:$line\"; echo \"dir:$TMPDIR\"",
            &[],
        );
        let temporary = output
            .lines()
            .find_map(|line| line.strip_prefix("dir:"))
            .map(PathBuf::from)
            .unwrap();
        assert!(
            output.contains(&format!("before:{}/*\n", temporary.display())),
            "{output}"
        );
        assert!(output.contains("read:written\n"), "{output}");
        assert!(sandbox.mount_points().contains(&temporary));
        assert!(temporary.join("file").exists());

        drop(sandbox);

        assert!(!temporary.exists(), "{}", temporary.display());
    }

    // Given: a sandboxed shell and an executable script in its readable temporary
    // directory / When: it starts a subshell, then replaces itself with the script /
    // Then: both are refused, as the worker needs neither, while the script runs
    // outside the sandbox.
    #[test]
    #[ignore = "requires the platform sandbox"]
    fn the_program_can_neither_fork_nor_execute_another_file() {
        let (forked, _sandbox) = run_program(
            &shell(),
            &["-c", "if ( exit 0 ); then echo FORKED; fi; echo after"],
            &[],
        );
        assert!(!forked.status.success(), "{forked:?}");
        assert!(
            !String::from_utf8_lossy(&forked.stdout).contains("FORKED"),
            "{forked:?}"
        );
        assert!(
            String::from_utf8_lossy(&forked.stderr).contains("fork: Operation not permitted"),
            "{forked:?}"
        );

        let sandbox = MinimalSandbox::detect(&shell(), &[]).unwrap();
        let temporary = sandbox.mount_points().pop().unwrap();
        let script = temporary.join("script");
        std::fs::write(&script, "#!/bin/bash\necho EXECUTED\n").unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let control = Command::new(&script).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&control.stdout), "EXECUTED\n");
        let executed = run(&sandbox
            .wrap(CommandSpec {
                program: sandbox.executable().to_string_lossy().into_owned(),
                args: vec![
                    "-c".into(),
                    format!(
                        "[ -r '{script}' ] && echo READABLE; exec '{script}'",
                        script = script.display()
                    ),
                ],
                cwd: None,
                extra_env: Vec::new(),
            })
            .unwrap());
        assert!(!executed.status.success(), "{executed:?}");
        assert_eq!(String::from_utf8_lossy(&executed.stdout), "READABLE\n");
        assert!(
            !String::from_utf8_lossy(&executed.stdout).contains("EXECUTED"),
            "{executed:?}"
        );
    }

    // Given: a sandboxed shell / When: it probes itself and this test process
    // with signal 0 / Then: only its own process answers.
    #[test]
    #[ignore = "requires the platform sandbox"]
    fn the_program_signals_only_its_own_sandbox() {
        let (output, _sandbox) = run_in_sandbox(
            &format!(
                "kill -0 $$ && echo SELF; kill -0 {host} 2>/dev/null && echo HOST; echo done",
                host = std::process::id()
            ),
            &[],
        );
        assert_eq!(output, "SELF\ndone\n");
    }

    // Given: this test process / When: `ps` asks for it outside and inside the
    // sandbox / Then: only the outside run sees it, as inspection is limited to the
    // same sandbox.
    #[test]
    #[ignore = "requires the platform sandbox"]
    fn the_program_inspects_only_its_own_sandbox() {
        let ps = Path::new("/bin/ps");
        let host = std::process::id().to_string();
        let args = ["-o", "pid=", "-p", host.as_str()];
        let control = Command::new(ps).args(args).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&control.stdout).trim(), host);

        let (output, _sandbox) = run_program(ps, &args, &[]);

        assert!(!output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "", "{output:?}");
    }

    // Given: the host's name / When: the same shell reads `HOSTNAME` outside and
    // inside the sandbox / Then: only the outside run gets the name, as
    // `kern.hostname` is unreadable.
    #[test]
    #[ignore = "requires the platform sandbox"]
    fn the_host_name_is_unreadable() {
        let host = Command::new("/bin/hostname").output().unwrap();
        let host = String::from_utf8(host.stdout).unwrap();
        let host = host.trim();
        assert!(!host.is_empty());
        let script = "echo \"host:$HOSTNAME\"";
        let control = Command::new(shell())
            .args(["-c", script])
            .env_clear()
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&control.stdout).contains(host),
            "{control:?}"
        );

        let (output, _sandbox) = run_in_sandbox(script, &[]);

        assert!(!output.contains(host), "{output}");
    }

    // Given: `id -un`, which asks opendirectoryd over Mach / When: it runs outside
    // and inside the sandbox / Then: only the outside run names the user; the
    // inside run falls back to the numeric user id.
    #[test]
    #[ignore = "requires the platform sandbox"]
    fn no_mach_service_is_reachable() {
        let id = Path::new("/usr/bin/id");
        let control = Command::new(id).arg("-un").output().unwrap();
        let user = String::from_utf8(control.stdout).unwrap();
        assert!(control.status.success() && !user.trim().is_empty());

        let (output, _sandbox) = run_program(id, &["-un"], &[]);

        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("{uid}\n"),
            "{output:?}"
        );
    }

    /// System V objects the host creates for one test, removed when it ends.
    struct HostIpc {
        key: libc::key_t,
        ids: [libc::c_int; 2],
    }

    impl HostIpc {
        fn create() -> Self {
            let key = 0x4577_0000 | (std::process::id() & 0xffff) as libc::key_t;
            let flags = libc::IPC_CREAT | libc::IPC_EXCL | 0o600;
            // SAFETY: plain System V calls with a fresh key; each id is checked.
            let ids = unsafe { [libc::shmget(key, 64, flags), libc::semget(key, 1, flags)] };
            assert!(
                ids.iter().all(|id| *id >= 0),
                "{}",
                std::io::Error::last_os_error()
            );
            Self { key, ids }
        }
    }

    impl Drop for HostIpc {
        fn drop(&mut self) {
            // SAFETY: removes only the objects `create` made.
            unsafe {
                libc::shmctl(self.ids[0], libc::IPC_RMID, std::ptr::null_mut());
                libc::semctl(self.ids[1], 0, libc::IPC_RMID);
            }
        }
    }

    // Given: a System V segment and semaphore set the host created / When: Perl
    // opens each by its key outside and inside the sandbox / Then: only the
    // outside lookup finds them, as IPC falls to the profile's default deny.
    #[test]
    #[ignore = "requires the platform sandbox"]
    fn host_ipc_objects_stay_closed() {
        let host = HostIpc::create();
        let perl = Path::new("/usr/bin/perl");
        let lookup = r#"my $k = shift; print join(",", (defined(shmget($k, 0, 0)) ? "shm" : ()), (defined(semget($k, 0, 0)) ? "sem" : ()));"#;
        let key = host.key.to_string();
        let control = Command::new(perl)
            .args(["-e", lookup, &key])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&control.stdout),
            "shm,sem",
            "{control:?}"
        );

        let (output, _sandbox) = run_program(perl, &["-e", lookup, &key], &[]);

        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "", "{output:?}");
    }

    // Given: a listener on the host's loopback / When: the same shell connects to
    // it outside and inside the sandbox / Then: only the outside connection reaches
    // the listener.
    #[test]
    #[ignore = "requires the platform sandbox"]
    fn the_network_is_closed() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let script =
            format!("exec 3<>/dev/tcp/127.0.0.1/{port} 2>/dev/null && echo CONNECTED; echo done");
        let control = Command::new(shell())
            .args(["-c", &script])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&control.stdout),
            "CONNECTED\ndone\n"
        );
        assert!(listener.accept().is_ok());

        let (output, _sandbox) = run_in_sandbox(&script, &[]);

        assert_eq!(output, "done\n");
        assert_eq!(
            listener.accept().map_err(|error| error.kind()).err(),
            Some(std::io::ErrorKind::WouldBlock)
        );
    }
}
