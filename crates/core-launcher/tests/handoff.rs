#![cfg(all(target_os = "linux", feature = "handoff-test-support"))]
use core_instance::{ConfigIdentity, LaunchGuard};
use core_launcher::{
    CoreBinary,
    handoff::{HandoffTarget, ProbeLimits},
};
use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};
fn fixture() -> PathBuf {
    std::env::var_os("CARGO_BIN_EXE_core-handoff-fixture")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let test = std::env::current_exe().unwrap();
            test.parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("core-handoff-fixture")
        })
}
fn quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}
fn wrapper(dir: &Path, extra: &str, pause: bool) -> PathBuf {
    let path = dir.join("wrapper");
    // makeWrapper-equivalent: add PATH, then exec the final ELF.
    let wait = if pause {
        "if [ \"$1\" != --describe-handoff ]; then printf 'wrapper\\n'; IFS= read -r token; fi\n"
    } else {
        ""
    };
    let bash = std::process::Command::new("bash")
        .args(["-c", "printf '%s' \"$BASH\""])
        .output()
        .unwrap();
    assert!(bash.status.success());
    let bash = String::from_utf8(bash.stdout).unwrap();
    fs::write(
        &path,
        format!(
            "#!{bash}\nexport PATH=/fixture/bin:\"$PATH\"\n{wait}exec -a \"$0\" {} {extra} \"$@\"\n",
            quote(&fixture())
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

// Prevent paused time's automatic advancement while a real OS child works.
// This is event-driven, not a completion timeout; nextest owns hang detection.
struct ClockHold {
    tx: Option<std::sync::mpsc::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}
impl ClockHold {
    async fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let (ready, wait) = tokio::sync::oneshot::channel();
        let task = tokio::task::spawn_blocking(move || {
            ready.send(()).unwrap();
            let _ = rx.recv();
        });
        wait.await.unwrap();
        Self { tx: Some(tx), task }
    }
    async fn finish(mut self) {
        self.tx.take().unwrap().send(()).unwrap();
        self.task.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn probes_same_wrapper_and_rejects_invalid_limits_output_build_and_symlink() {
    let clock = ClockHold::new().await;
    let dir = tempfile::tempdir().unwrap();
    let path = wrapper(dir.path(), "", false);
    let target = HandoffTarget::probe(&path, ProbeLimits::default())
        .await
        .unwrap();
    let d = target.description();
    assert_eq!(d.tool_catalog, "fixture-catalog-v1");
    assert_eq!(d.elf_path, fixture());
    d.require(1, 1, 1, 62, 1, &format!("linux-{}", std::env::consts::ARCH))
        .unwrap();
    target.reprobe(ProbeLimits::default()).await.unwrap();
    for behavior in ["invalid", "large", "wrong-build"] {
        let p = wrapper(dir.path(), &format!("--probe-behavior {behavior}"), false);
        assert!(
            HandoffTarget::probe(&p, ProbeLimits::default())
                .await
                .is_err()
        );
    }
    let p = wrapper(dir.path(), "--probe-behavior old", false);
    let old = HandoffTarget::probe(&p, ProbeLimits::default())
        .await
        .unwrap();
    assert!(
        old.description()
            .require(1, 1, 1, 62, 1, &old.description().platform)
            .is_err()
    );
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&p, &link).unwrap();
    assert!(CoreBinary::explicit(&link).is_err());
    assert!(
        HandoffTarget::probe(&link, ProbeLimits::default())
            .await
            .is_err()
    );
    for limits in [
        ProbeLimits {
            timeout: Duration::ZERO,
            output_bytes: 1,
        },
        ProbeLimits {
            timeout: Duration::from_secs(61),
            output_bytes: 1,
        },
        ProbeLimits {
            timeout: Duration::from_secs(1),
            output_bytes: 0,
        },
        ProbeLimits {
            timeout: Duration::from_secs(1),
            output_bytes: 65537,
        },
    ] {
        assert_eq!(
            HandoffTarget::probe(&p, limits).await.err().unwrap().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    assert!(target.revalidate().is_err()); // entrypoint overwritten after probe
    clock.finish().await;
}

async fn probe_script_with_paused_host_clock(script: &str, timeout: Duration) -> io::Error {
    let clock = ClockHold::new().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("probe");
    fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let result = HandoffTarget::probe(
        &path,
        ProbeLimits {
            timeout,
            output_bytes: 4096,
        },
    )
    .await;
    clock.finish().await;
    result.err().expect("probe unexpectedly succeeded")
}

#[tokio::test(start_paused = true)]
async fn supervisor_deadline_is_reported_as_timeout() {
    // The supervisor's whole-millisecond budget is zero, so its deadline is
    // already due. The host clock stays paused; the probe cannot exit on its
    // own and we wait for the actual supervisor to finish.
    let error = probe_script_with_paused_host_clock("kill -STOP $$", Duration::from_nanos(1)).await;
    assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
}

#[tokio::test(start_paused = true)]
async fn probe_exit_124_is_not_reported_as_timeout() {
    let error = probe_script_with_paused_host_clock("exit 124", Duration::from_secs(60)).await;
    assert_eq!(error.kind(), io::ErrorKind::Other, "{error}");
}

enum ProbeEnd {
    Timeout,
    Cancel,
    LeaderExit,
    Drop,
}
async fn probe_cleanup(behavior: &str, end: ProbeEnd) {
    let clock = ClockHold::new().await;
    let dir = test_socket_dir::SocketDir::new();
    let socket = dir.path().join("n");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let dist = tempfile::tempdir().unwrap();
    let path = wrapper(
        dist.path(),
        &format!("--probe-behavior {behavior} --notify {}", quote(&socket)),
        false,
    );
    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        HandoffTarget::probe_cancellable(
            &path,
            ProbeLimits {
                timeout: Duration::from_secs(5),
                output_bytes: 4096,
            },
            async {
                let _ = rx.await;
            },
        )
        .await
    });
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut pids = String::new();
    stream.read_to_string(&mut pids).await.unwrap();
    let expected = match end {
        ProbeEnd::Timeout => {
            tokio::time::advance(Duration::from_secs(5)).await;
            Some(io::ErrorKind::TimedOut)
        }
        ProbeEnd::Cancel => {
            tx.send(()).unwrap();
            Some(io::ErrorKind::Interrupted)
        }
        ProbeEnd::LeaderExit => Some(io::ErrorKind::UnexpectedEof),
        ProbeEnd::Drop => {
            task.abort();
            None
        }
    };
    if let Some(expected) = expected {
        assert_eq!(task.await.unwrap().err().unwrap().kind(), expected);
    } else {
        // Joining cancellation observes the future's Drop cleanup, including
        // the supervisor waiter join, before inspecting any descendant PID.
        assert!(task.await.err().unwrap().is_cancelled());
    }
    for pid in pids.split_whitespace() {
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "unreaped descendant {pid}"
        );
    }
    clock.finish().await;
}
#[tokio::test(start_paused = true)]
async fn timeout_reaps_group_and_grandchildren() {
    probe_cleanup("hang", ProbeEnd::Timeout).await;
}
#[tokio::test(start_paused = true)]
async fn cancellation_reaps_escaped_session_and_its_child() {
    probe_cleanup("escape", ProbeEnd::Cancel).await;
}
#[tokio::test(start_paused = true)]
async fn timeout_reaps_escaped_session_and_its_child() {
    probe_cleanup("escape", ProbeEnd::Timeout).await;
}

#[tokio::test(start_paused = true)]
async fn leader_exit_reaps_escaped_session_and_its_child() {
    probe_cleanup("escape-exit", ProbeEnd::LeaderExit).await;
}

#[tokio::test(start_paused = true)]
async fn dropping_probe_future_reaps_supervisor_and_escaped_descendants() {
    probe_cleanup("escape", ProbeEnd::Drop).await;
}

struct Process {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}
impl Process {
    fn start(config: &Path, ipc: &Path, target: &Path, scenario: &str) -> Self {
        let mut child = Command::new(fixture())
            .args(["--scenario", scenario, "--config"])
            .arg(config)
            .arg("--ipc-parent")
            .arg(ipc)
            .arg("--target")
            .arg(target)
            .current_dir(config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            input,
            output,
        }
    }
    async fn line(&mut self) -> String {
        let mut s = String::new();
        assert!(
            self.output.read_line(&mut s).await.unwrap() > 0,
            "fixture exited: {:?}",
            self.child.try_wait()
        );
        s.trim().into()
    }
    async fn go(&mut self) {
        self.input.write_all(b"x").await.unwrap();
    }
    async fn finish(mut self) {
        assert!(self.child.wait().await.unwrap().success());
    }
}
#[tokio::test]
async fn multithread_shell_wrapper_exec_preserves_lock_fd_allowlist_signals_cwd_env_and_pid() {
    let config = tempfile::tempdir().unwrap();
    let ipc = test_socket_dir::SocketDir::new();
    let dist = tempfile::tempdir().unwrap();
    let path = wrapper(dist.path(), "", true);
    let mut p = Process::start(config.path(), ipc.path(), &path, "multithread");
    let pid = p.child.id().unwrap();
    assert_eq!(p.line().await, "before-exec");
    let identity = ConfigIdentity::new(config.path()).unwrap();
    let launch = LaunchGuard::acquire(&identity).unwrap();
    assert!(!launch.lifetime_available().unwrap());
    // Queue both signals while the predecessor still has multiple threads.
    // They must cross raw execve AND the bash wrapper's exec as pending signals.
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGINT) }, 0);
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGTERM) }, 0);
    p.go().await;
    assert_eq!(p.line().await, "wrapper");
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let pending = u64::from_str_radix(
        status
            .lines()
            .find_map(|l| l.strip_prefix("ShdPnd:"))
            .unwrap()
            .trim(),
        16,
    )
    .unwrap();
    let both = (1 << (libc::SIGINT - 1)) | (1 << (libc::SIGTERM - 1));
    assert_eq!(pending & both, both);
    p.input.write_all(b"continue\n").await.unwrap();
    let line = p.line().await;
    assert!(
        line.starts_with(&format!("adopted {pid} 1 signals=3 path=/fixture/bin:")),
        "{line}"
    );
    assert!(!launch.lifetime_available().unwrap());
    p.go().await;
    p.finish().await;
    assert!(launch.lifetime_available().unwrap());
}
#[tokio::test]
async fn repeated_wrapper_exec_uses_new_ticket_without_stale_launch_arguments() {
    let config = tempfile::tempdir().unwrap();
    let ipc = test_socket_dir::SocketDir::new();
    let dist = tempfile::tempdir().unwrap();
    let path = wrapper(dist.path(), "", false);
    let mut p = Process::start(config.path(), ipc.path(), &path, "twice");
    let pid = p.child.id().unwrap();
    assert_eq!(p.line().await, "before-exec");
    p.go().await;
    assert!(p.line().await.starts_with(&format!("adopted {pid} 1 ")));
    assert_eq!(p.line().await, "before-exec");
    p.go().await;
    let line = p.line().await;
    assert!(line.starts_with(&format!("adopted {pid} 2 ")));
    assert!(line.contains("path=/fixture/bin:/fixture/bin:"));
    p.go().await;
    p.finish().await;
}
#[tokio::test]
async fn fallback_wrapper_exec_with_concurrent_cloexec_open_and_close() {
    let config = tempfile::tempdir().unwrap();
    let ipc = test_socket_dir::SocketDir::new();
    let dist = tempfile::tempdir().unwrap();
    let path = wrapper(dist.path(), "", false);
    let mut p = Process::start(config.path(), ipc.path(), &path, "fallback-churn");
    let pid = p.child.id().unwrap();
    assert_eq!(p.line().await, "before-exec");
    let identity = ConfigIdentity::new(config.path()).unwrap();
    let launch = LaunchGuard::acquire(&identity).unwrap();
    assert!(!launch.lifetime_available().unwrap());
    p.go().await;
    assert!(
        p.line()
            .await
            .starts_with(&format!("adopted {pid} 1 signals=0 path=/fixture/bin:"))
    );
    assert!(!launch.lifetime_available().unwrap());
    p.go().await;
    p.finish().await;
    assert!(launch.lifetime_available().unwrap());
}
#[tokio::test]
async fn db_stage_failures_do_not_fall_back_after_physical_adopt() {
    for (scenario, message) in [
        ("leak", "rejected-fds"),
        ("mismatch", "rejected-adoption"),
        ("callback-fails", "rejected-adoption"),
    ] {
        let config = tempfile::tempdir().unwrap();
        let ipc = test_socket_dir::SocketDir::new();
        let mut p = Process::start(config.path(), ipc.path(), &fixture(), scenario);
        assert_eq!(p.line().await, "before-exec");
        p.go().await;
        assert_eq!(p.line().await, message);
        if scenario != "leak" {
            let identity = ConfigIdentity::new(config.path()).unwrap();
            assert!(
                !LaunchGuard::acquire(&identity)
                    .unwrap()
                    .lifetime_available()
                    .unwrap()
            );
            p.go().await;
        }
        p.finish().await;
    }
}

#[tokio::test]
async fn configured_target_freezes_selection_and_checks_all_three_boundaries() {
    use core_launcher::handoff::{
        CurrentElf,
        targets::{RestartTarget, TargetRequirements, TargetSelection},
    };
    let dist = tempfile::tempdir().unwrap();
    let path = wrapper(dist.path(), "", false);
    let current = CurrentElf::record().unwrap();
    let platform = format!("linux-{}", std::env::consts::ARCH);
    let requirements = || TargetRequirements {
        handoff: 1,
        restart: 1,
        snapshot: 1,
        storage_schema: 63,
        protocol: 1,
        platform: &platform,
    };
    let selection = || TargetSelection {
        id: "next",
        configured_path: Some(&path),
        timeout: Duration::from_secs(47),
    };
    let request = RestartTarget::preflight(
        selection(),
        &current,
        requirements(),
        ProbeLimits::default(),
        std::future::pending(),
    )
    .await
    .unwrap();
    assert_eq!(request.id(), "next");
    assert_eq!(request.timeout(), Duration::from_secs(47));
    assert_eq!(request.description().schema.maximum, 63);
    let checked = request
        .before_capture(&current, ProbeLimits::default(), std::future::pending())
        .await
        .unwrap();
    assert_eq!(checked.request().timeout(), Duration::from_secs(47));
    checked.before_exec(&current).unwrap();
    fs::write(&path, "#!/missing-interpreter\n").unwrap();
    assert!(checked.before_exec(&current).is_err());
    wrapper(dist.path(), "", false);
    let request = RestartTarget::preflight(
        selection(),
        &current,
        requirements(),
        ProbeLimits::default(),
        std::future::pending(),
    )
    .await
    .unwrap();
    fs::write(&path, "#!/missing-interpreter\n").unwrap();
    assert!(
        request
            .before_capture(&current, ProbeLimits::default(), std::future::pending())
            .await
            .is_err()
    );
    wrapper(dist.path(), "", false);
    let incompatible = TargetRequirements {
        storage_schema: 64,
        ..requirements()
    };
    assert!(
        RestartTarget::preflight(
            selection(),
            &current,
            incompatible,
            ProbeLimits::default(),
            std::future::pending()
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn resolved_target_rejects_a_symlinked_parent_that_escapes_the_build_output() {
    use core_launcher::handoff::{
        CurrentElf,
        targets::{RestartTarget, TargetRequirements, TargetSelection},
    };
    let dist = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let started = outside.path().join("probe-started");
    let escaped = outside.path().join("core");
    fs::write(&escaped, format!("#!/bin/sh\n: > {}\n", quote(&started))).unwrap();
    fs::set_permissions(&escaped, fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink(outside.path(), dist.path().join("bin")).unwrap();
    let path = dist.path().join("bin/core");
    let current = CurrentElf::record().unwrap();
    let platform = format!("linux-{}", std::env::consts::ARCH);
    let preflight = RestartTarget::preflight_resolved(
        TargetSelection {
            id: "next",
            configured_path: Some(&path),
            timeout: Duration::from_secs(300),
        },
        dist.path(),
        &current,
        TargetRequirements {
            handoff: 1,
            restart: 1,
            snapshot: 1,
            storage_schema: 63,
            protocol: 1,
            platform: &platform,
        },
        ProbeLimits::default(),
        std::future::pending(),
    )
    .await;
    assert_eq!(preflight.err().unwrap().kind(), io::ErrorKind::InvalidData);
    assert!(!started.exists(), "containment is checked before probing");
}

#[tokio::test]
async fn capture_reprobe_does_not_launch_after_an_entry_or_elf_was_replaced() {
    use core_launcher::handoff::{
        CurrentElf,
        targets::{RestartTarget, TargetRequirements, TargetSelection},
    };
    let current = CurrentElf::record().unwrap();
    let platform = format!("linux-{}", std::env::consts::ARCH);
    for replace_entry in [false, true] {
        let dist = tempfile::tempdir().unwrap();
        let elf = dist.path().join("elf");
        fs::copy(fixture(), &elf).unwrap();
        let entry = dist.path().join("entry");
        let original = dist.path().join("original-started");
        fs::write(
            &entry,
            format!(
                "#!/bin/sh\n: > {}\nexec {} \"$@\"\n",
                quote(&original),
                quote(&elf)
            ),
        )
        .unwrap();
        fs::set_permissions(&entry, fs::Permissions::from_mode(0o700)).unwrap();
        let preflight = || {
            RestartTarget::preflight_resolved(
                TargetSelection {
                    id: "next",
                    configured_path: Some(&entry),
                    timeout: Duration::from_secs(300),
                },
                dist.path(),
                &current,
                TargetRequirements {
                    handoff: 1,
                    restart: 1,
                    snapshot: 1,
                    storage_schema: 63,
                    protocol: 1,
                    platform: &platform,
                },
                ProbeLimits::default(),
                std::future::pending(),
            )
        };
        let target = preflight().await.unwrap();
        fs::remove_file(&original).unwrap();
        let launched = dist.path().join("replacement-started");
        let replacement = dist.path().join("replacement");
        fs::write(
            &replacement,
            format!("#!/bin/sh\n: > {}\n", quote(&launched)),
        )
        .unwrap();
        fs::set_permissions(&replacement, fs::Permissions::from_mode(0o700)).unwrap();
        fs::rename(replacement, if replace_entry { &entry } else { &elf }).unwrap();
        assert!(
            target
                .before_capture(&current, ProbeLimits::default(), std::future::pending())
                .await
                .is_err()
        );
        assert!(!original.exists());
        assert!(!launched.exists(), "the replacement was executed");
    }
}

#[tokio::test]
async fn fixed_target_capture_reprobes_the_wrapper_and_rejects_a_changed_elf_selection() {
    use core_launcher::handoff::{
        CurrentElf,
        targets::{RestartTarget, TargetRequirements, TargetSelection},
    };
    let dist = tempfile::tempdir().unwrap();
    let first = dist.path().join("first");
    let second = dist.path().join("second");
    fs::copy(fixture(), &first).unwrap();
    fs::copy(fixture(), &second).unwrap();
    let selected = dist.path().join("selected");
    std::os::unix::fs::symlink(&first, &selected).unwrap();
    let entry = dist.path().join("entry");
    fs::write(
        &entry,
        format!("#!/bin/sh\nexec {} \"$@\"\n", quote(&selected)),
    )
    .unwrap();
    fs::set_permissions(&entry, fs::Permissions::from_mode(0o700)).unwrap();

    let current = CurrentElf::record().unwrap();
    let target = RestartTarget::preflight(
        TargetSelection {
            id: "next",
            configured_path: Some(&entry),
            timeout: Duration::from_secs(300),
        },
        &current,
        TargetRequirements {
            handoff: 1,
            restart: 1,
            snapshot: 1,
            storage_schema: 63,
            protocol: 1,
            platform: &format!("linux-{}", std::env::consts::ARCH),
        },
        ProbeLimits::default(),
        std::future::pending(),
    )
    .await
    .unwrap();

    fs::remove_file(&selected).unwrap();
    std::os::unix::fs::symlink(&second, &selected).unwrap();
    let error = target
        .before_capture(&current, ProbeLimits::default(), std::future::pending())
        .await
        .err()
        .expect("the unchanged wrapper now chooses a different ELF");
    assert_eq!(error.to_string(), "handoff target changed");
}

#[tokio::test]
async fn failed_exec_restores_attributes_and_keeps_lifetime_lock() {
    let config = tempfile::tempdir().unwrap();
    let ipc = test_socket_dir::SocketDir::new();
    let mut p = Process::start(config.path(), ipc.path(), &fixture(), "exec-failure");
    assert_eq!(p.line().await, "exec-failed-restored");
    let identity = ConfigIdentity::new(config.path()).unwrap();
    let launch = LaunchGuard::acquire(&identity).unwrap();
    assert!(!launch.lifetime_available().unwrap());
    p.go().await;
    p.finish().await;
    assert!(launch.lifetime_available().unwrap());
}
#[tokio::test]
async fn final_fence_rejects_worker_that_unblocks_shutdown_signals() {
    let config = tempfile::tempdir().unwrap();
    let ipc = test_socket_dir::SocketDir::new();
    let mut p = Process::start(config.path(), ipc.path(), &fixture(), "thread-fence");
    assert_eq!(p.line().await, "thread-fence-rejected");
    p.finish().await;
}

#[tokio::test]
async fn parent_death_stops_supervisor_and_reaps_escaped_descendants() {
    let dir = test_socket_dir::SocketDir::new();
    let socket = dir.path().join("n");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let dist = tempfile::tempdir().unwrap();
    let path = wrapper(
        dist.path(),
        &format!("--probe-behavior escape --notify {}", quote(&socket)),
        false,
    );
    let mut child = Command::new(fixture())
        .arg("--probe-parent")
        .arg("--target")
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut pids = String::new();
    stream.read_to_string(&mut pids).await.unwrap();
    let supervisor = pids.split_whitespace().next().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{supervisor}\n").as_bytes())
        .await
        .unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        "parent-death-cleaned"
    );
    for pid in pids.split_whitespace() {
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "unreaped descendant {pid}"
        );
    }
}
