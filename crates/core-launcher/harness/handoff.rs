//! Feature-gated process fixture. Not a product core and has no DB/runtime.
#[cfg(target_os = "linux")]
mod linux {
    use core_instance::handoff::BlockedShutdownSignals;
    use core_launcher::handoff::{HandoffDescription, HandoffTarget, ProbeLimits, SchemaRange};
    use std::{
        ffi::OsString,
        io::{self, Write},
        os::{fd::AsRawFd, unix::net::UnixStream},
        path::Path,
    };
    fn say(s: &str) {
        println!("{s}");
        io::stdout().flush().unwrap();
    }
    fn value(args: &[OsString], key: &str) -> Option<OsString> {
        args.windows(2).find(|a| a[0] == key).map(|a| a[1].clone())
    }
    fn probe_mode(args: &[OsString]) {
        match value(args, "--probe-behavior")
            .and_then(|v| v.into_string().ok())
            .as_deref()
        {
            Some("invalid") => say("not-json"),
            Some("large") => {
                let b = [b'x'; 4096];
                loop {
                    if io::stdout().write_all(&b).is_err() {
                        break;
                    }
                }
            }
            Some("hang") | Some("escape") | Some("escape-exit") => {
                let behavior = value(args, "--probe-behavior").unwrap();
                let escape = behavior != "hang";
                let notify = value(args, "--notify").unwrap();
                let mut stream = UnixStream::connect(notify).unwrap();
                // Only this single-threaded fixture forks. Parent waits on a pipe
                // until the escaped grandchild and its child are both established.
                let mut ready = [0; 2];
                assert_eq!(unsafe { libc::pipe(ready.as_mut_ptr()) }, 0);
                let supervisor = unsafe { libc::getppid() };
                let child = unsafe { libc::fork() };
                assert!(child >= 0);
                if child == 0 {
                    unsafe {
                        libc::close(stream.as_raw_fd());
                        libc::close(ready[0]);
                        if escape {
                            assert!(libc::setsid() > 0);
                        }
                        let grandchild = libc::fork();
                        assert!(grandchild >= 0);
                        if grandchild == 0 {
                            libc::close(ready[1]);
                            loop {
                                libc::pause();
                            }
                        }
                        let text = format!(
                            "{supervisor} {} {} {}",
                            libc::getppid(),
                            libc::getpid(),
                            grandchild
                        );
                        libc::write(ready[1], text.as_ptr().cast(), text.len());
                        libc::close(ready[1]);
                        loop {
                            libc::pause();
                        }
                    }
                }
                unsafe {
                    libc::close(ready[1]);
                }
                let mut b = [0; 128];
                let n = unsafe { libc::read(ready[0], b.as_mut_ptr().cast(), b.len()) };
                assert!(n > 0);
                unsafe {
                    libc::close(ready[0]);
                }
                stream.write_all(&b[..n as usize]).unwrap();
                drop(stream);
                if behavior == "escape-exit" {
                    return;
                }
                loop {
                    unsafe {
                        libc::pause();
                    }
                }
            }
            Some("old") => {
                let mut d = description();
                d.protocol += 1;
                say(&serde_json::to_string(&d).unwrap());
            }
            Some("wrong-build") => {
                let mut d = description();
                d.build_identity = "sha256:old".into();
                say(&serde_json::to_string(&d).unwrap());
            }
            _ => {
                let entry = core_instance::handoff::entry::EntryOptions::parse([OsString::from(
                    "--describe-handoff",
                )])
                .unwrap();
                assert!(
                    core_launcher::handoff::targets::describe_at_entry(
                        &entry,
                        || Ok(description()),
                        io::stdout()
                    )
                    .unwrap()
                );
            }
        }
    }
    fn description() -> HandoffDescription {
        HandoffDescription::for_running(
            1,
            1,
            1,
            SchemaRange {
                minimum: 62,
                maximum: 63,
            },
            1,
            "fixture-catalog-v1".into(),
        )
        .unwrap()
    }

    pub fn run() {
        let _signals = BlockedShutdownSignals::at_entry().unwrap();
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        if args.iter().any(|a| a == "--probe-parent") {
            // A separate test process owns this subreaper setting; neither the
            // product host nor the test runner's process state is modified.
            assert_eq!(
                unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
                0
            );
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--probe-host")
                .arg("--target")
                .arg(value(&args, "--target").unwrap())
                .spawn()
                .unwrap();
            let mut pid = String::new();
            io::stdin().read_line(&mut pid).unwrap();
            let pid = pid.trim().parse::<i32>().unwrap();
            child.kill().unwrap();
            child.wait().unwrap();
            // The supervisor is a child of the killed host, which has a
            // waiter thread blocked in waitpid on it. While the host dies that
            // thread may still reap the supervisor's exit before the kernel
            // reparents it to this subreaper, so either side can be the reaper.
            // Both mean "stopped and reaped"; ECHILD must then leave no process
            // behind, a zombie or live supervisor would still answer kill(0).
            let mut status = 0;
            loop {
                let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
                if rc == pid {
                    assert!(libc::WIFEXITED(status));
                    break;
                }
                match io::Error::last_os_error().raw_os_error() {
                    Some(libc::EINTR) => {}
                    Some(libc::ECHILD) => {
                        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
                        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
                        break;
                    }
                    other => panic!("waitpid({pid}) failed: {other:?}"),
                }
            }
            say("parent-death-cleaned");
            return;
        }
        if args.iter().any(|a| a == "--probe-host") {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let target = value(&args, "--target").unwrap();
            let _ = runtime.block_on(HandoffTarget::probe(
                Path::new(&target),
                ProbeLimits {
                    timeout: std::time::Duration::from_secs(60),
                    output_bytes: 4096,
                },
            ));
            panic!("probe host must be killed by the fixture parent");
        }
        // Self-description happens before config, lock, listener or executor init.
        if args.iter().any(|a| a == "--describe-handoff") {
            probe_mode(&args);
            return;
        }
        panic!("core-handoff-fixture: expected --probe-parent, --probe-host or --describe-handoff");
    }
}
fn main() {
    #[cfg(target_os = "linux")]
    linux::run();
}
