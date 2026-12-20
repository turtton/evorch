//! Run only the local target's literal argv, never anything supplied by the client.
use sandbox::SpawnLedger;
#[cfg(target_os = "linux")]
use sandbox::owned::OwnedChild;
#[cfg(windows)]
use sandbox::windows::Child as OwnedChild;
#[cfg(target_os = "linux")]
use sandbox::{ledger::ChildKind, owned::OwnedCommand};
#[cfg(target_os = "linux")]
use std::process::Stdio;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, sink},
    sync::watch,
    time::{Instant, sleep_until},
};

// One UTF-8 path and an optional LF or Windows CRLF. Stderr is counted, not
// retained: even one short line could contain credentials or the build argv.
const PATH_LIMIT: usize = 4096;
const STDOUT_LIMIT: usize = PATH_LIMIT + if cfg!(windows) { 2 } else { 1 };
const STDERR_LIMIT: u64 = 256 * 1024;
#[cfg(target_os = "linux")]
const HOST_ENV: &[&str] = &["HOME", "TMPDIR", "NIX_SSL_CERT_FILE"];

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ResolveError {
    Cancelled,
    TimedOut,
    OutputLimit,
    InvalidOutput,
    Spawn,
    Io,
    Exit,
    Reap,
}
impl ResolveError {
    pub(super) const fn reason(&self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::TimedOut => "resolve deadline exceeded",
            Self::OutputLimit => "resolver output limit exceeded",
            Self::InvalidOutput => "resolver did not return one absolute UTF-8 output directory",
            Self::Spawn => "resolver could not start",
            Self::Io => "resolver I/O failed",
            Self::Exit => "resolver exited unsuccessfully",
            Self::Reap => "resolver cleanup could not be confirmed",
        }
    }
}

pub(super) async fn cancelled(mut cancel: watch::Receiver<bool>) {
    let _ = cancel.wait_for(|cancel| *cancel).await;
}

#[cfg(target_os = "linux")]
fn command(argv: &[String]) -> OwnedCommand {
    let mut command = OwnedCommand::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir("/")
        .env_clear()
        .env("LANG", "C")
        .envs(
            HOST_ENV
                .iter()
                .filter_map(|&key| std::env::var_os(key).map(|value| (key, value))),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

#[cfg(target_os = "linux")]
async fn launch(
    ledger: SpawnLedger,
    argv: &[String],
    cancel: watch::Receiver<bool>,
    deadline: Instant,
) -> std::io::Result<OwnedChild> {
    OwnedChild::spawn_blocking_until(
        ledger,
        ChildKind::RestartResolver,
        command(argv),
        cancel,
        deadline,
    )
    .await
}

#[cfg(windows)]
use sandbox::windows::restart_resolver as launch;

pub(super) async fn resolve(
    argv: &[String],
    budget: Duration,
    ledger: SpawnLedger,
    cancel: watch::Receiver<bool>,
) -> Result<PathBuf, ResolveError> {
    if *cancel.borrow() {
        return Err(ResolveError::Cancelled);
    }
    let deadline = Instant::now() + budget;
    let child = launch(ledger, argv, cancel.clone(), deadline)
        .await
        .map_err(|error| {
            if sandbox::owned::launch_cleanup_unconfirmed(&error) {
                ResolveError::Reap
            } else if *cancel.borrow() {
                ResolveError::Cancelled
            } else if Instant::now() >= deadline {
                ResolveError::TimedOut
            } else {
                ResolveError::Spawn
            }
        })?;
    collect(child, deadline, cancel).await
}

async fn collect(
    mut child: OwnedChild,
    deadline: Instant,
    cancel: watch::Receiver<bool>,
) -> Result<PathBuf, ResolveError> {
    let result = {
        let mut stdout = child
            .take_stdout()
            .expect("resolver stdout is piped")
            .take((STDOUT_LIMIT + 1) as u64);
        let mut stderr = child
            .take_stderr()
            .expect("resolver stderr is piped")
            .take(STDERR_LIMIT + 1);
        tokio::select! {
            biased;
            _ = cancelled(cancel) => Err(ResolveError::Cancelled),
            _ = sleep_until(deadline) => Err(ResolveError::TimedOut),
            result = async {
                let (output, (), status) = tokio::try_join!(async {
                    let mut output = Vec::new();
                    stdout.read_to_end(&mut output).await.map_err(|_| ResolveError::Io)?;
                    if output.len() > STDOUT_LIMIT { return Err(ResolveError::OutputLimit); }
                    Ok(output)
                }, async {
                    let count = tokio::io::copy(&mut stderr, &mut sink()).await.map_err(|_| ResolveError::Io)?;
                    if count > STDERR_LIMIT { return Err(ResolveError::OutputLimit); }
                    Ok(())
                }, async { child.wait().await.map_err(|_| ResolveError::Reap) })?;
                Ok((output, status))
            } => result,
        }
    };
    match result {
        Ok((output, status)) if status.success() => parse(&output),
        Ok(_) => Err(ResolveError::Exit),
        Err(error) => {
            // A sticky wait may already have reaped the group. Even if the
            // kill request errors, require the receipt from wait().
            let _ = child.kill();
            child.wait().await.map_err(|_| ResolveError::Reap)?;
            Err(error)
        }
    }
}

fn parse(output: &[u8]) -> Result<PathBuf, ResolveError> {
    #[cfg(windows)]
    let output = output
        .strip_suffix(b"\r\n")
        .or_else(|| output.strip_suffix(b"\n"))
        .unwrap_or(output);
    #[cfg(target_os = "linux")]
    let output = output.strip_suffix(b"\n").unwrap_or(output);
    let path = std::str::from_utf8(output).map_err(|_| ResolveError::InvalidOutput)?;
    if output.len() > PATH_LIMIT
        || path.chars().any(char::is_control)
        || !Path::new(path).is_absolute()
    {
        return Err(ResolveError::InvalidOutput);
    }
    #[cfg(windows)]
    windows_security::installation::local_name(Path::new(path))
        .map_err(|_| ResolveError::InvalidOutput)?;
    Ok(PathBuf::from(path))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn args(shell: &str) -> Vec<String> {
        ["/bin/sh", "-c", shell].map(str::to_owned).to_vec()
    }

    #[test]
    fn queued_resolver_finishes_on_stop_or_virtual_deadline_without_waiting_for_a_worker() {
        use std::{future::Future, task::Poll};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            for stop in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                let marker = directory.path().join("launched");
                let argv = [
                    "/bin/sh".to_owned(),
                    "-c".to_owned(),
                    "printf started > \"$1\"".to_owned(),
                    "resolver".to_owned(),
                    marker.to_str().unwrap().to_owned(),
                ];
                let (ready, wait_ready) = tokio::sync::oneshot::channel();
                let (release, blocked) = std::sync::mpsc::channel();
                let occupied = tokio::task::spawn_blocking(move || {
                    ready.send(()).unwrap();
                    let _ = blocked.recv();
                });
                wait_ready.await.unwrap();
                let ledger = SpawnLedger::new();
                let (cancel, rx) = watch::channel(false);
                let resolver = resolve(&argv, Duration::from_secs(1), ledger.clone(), rx);
                tokio::pin!(resolver);
                std::future::poll_fn(|cx| {
                    assert!(resolver.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                if stop {
                    cancel.send(true).unwrap();
                } else {
                    tokio::time::advance(Duration::from_secs(1)).await;
                }
                assert_eq!(
                    resolver.await,
                    Err(if stop {
                        ResolveError::Cancelled
                    } else {
                        ResolveError::TimedOut
                    })
                );
                release.send(()).unwrap();
                occupied.await.unwrap();
                // Another item queued on the one-worker pool waits behind the
                // cancelled launch; it cannot run until that item is retired.
                tokio::task::spawn_blocking(|| ()).await.unwrap();
                assert!(!marker.exists());
                assert_eq!(ledger.child_stats().registered, 0);
            }
        });
    }

    #[test]
    fn resolver_stdout_is_one_bounded_utf8_absolute_path() {
        for output in [
            &b""[..],
            b"\n",
            b"relative",
            b" /leading-space",
            b"/one\n/two\n",
            b"/one\n\n",
            b"/with-control\x00",
            b"/store/\xff",
            b"/path\r\n",
        ] {
            assert_eq!(
                parse(output),
                Err(ResolveError::InvalidOutput),
                "{output:?}"
            );
        }
        assert_eq!(parse(b"/path\n").unwrap(), Path::new("/path"));
        assert_eq!(parse(b"/with space").unwrap(), Path::new("/with space"));
        let max = format!("/{}", "a".repeat(4095));
        assert!(parse(format!("{max}\n").as_bytes()).is_ok());
        assert_eq!(
            parse(format!("{max}a").as_bytes()),
            Err(ResolveError::InvalidOutput)
        );
    }

    #[tokio::test]
    async fn resolver_exec_environment_is_allowlisted_with_fixed_io_and_cwd() {
        let argv = ["/usr/bin/env".to_owned(), "-0".to_owned()];
        let mut child =
            OwnedChild::spawn_blocking(None, ChildKind::RestartResolver, None, command(&argv))
                .await
                .unwrap();
        let mut env = Vec::new();
        child
            .take_stdout()
            .unwrap()
            .read_to_end(&mut env)
            .await
            .unwrap();
        assert!(child.wait().await.unwrap().success());
        assert_eq!(
            env.split(|&b| b == 0)
                .filter(|p| !p.is_empty())
                .map(|pair| {
                    let name =
                        std::str::from_utf8(pair.split(|&b| b == b'=').next().unwrap()).unwrap();
                    assert!(
                        name == "LANG" || HOST_ENV.contains(&name),
                        "unexpected variable: {name}"
                    );
                    name
                })
                .count(),
            1 + HOST_ENV
                .iter()
                .filter(|key| std::env::var_os(key).is_some())
                .count(),
        );
        assert!(env.split(|&b| b == 0).any(|v| v == b"LANG=C"));
        let (send, cancel) = watch::channel(false);
        let cwd = resolve(
            &args("if IFS= read -r input; then exit 2; fi; pwd"),
            Duration::from_secs(300),
            SpawnLedger::default(),
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(cwd, Path::new("/"));
        drop(send);
    }

    #[tokio::test]
    async fn resolver_reaps_after_stdout_or_stderr_overflow() {
        for (size, redirect) in [(STDOUT_LIMIT + 1, ""), (STDERR_LIMIT as usize + 1, " >&2")] {
            let (send, cancel) = watch::channel(false);
            let ledger = SpawnLedger::default();
            let result = resolve(
                &args(&format!("printf '%0{size}d' 0{redirect}")),
                Duration::from_secs(300),
                ledger.clone(),
                cancel,
            )
            .await;
            assert_eq!(result, Err(ResolveError::OutputLimit));
            assert_eq!(ledger.child_stats().registered, 1);
            assert_eq!(ledger.child_stats().reaped, 1);
            assert!(ledger.children().is_empty());
            drop(send);
        }
    }

    #[tokio::test]
    async fn resolver_timeout_at_virtual_deadline_confirms_reap() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("block");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let ledger = SpawnLedger::default();
        let child = OwnedChild::spawn_blocking(
            Some(ledger.clone()),
            ChildKind::RestartResolver,
            None,
            command(&args(&format!("IFS= read -r input < '{}'", fifo.display()))),
        )
        .await
        .unwrap();
        assert_eq!(ledger.child_stats().registered, 1);
        let (send, cancel) = watch::channel(false);
        tokio::time::pause();
        let wait = collect(child, Instant::now() + Duration::from_secs(1), cancel);
        let (result, ()) = tokio::join!(wait, async {
            tokio::time::advance(Duration::from_secs(1)).await
        });
        assert_eq!(result, Err(ResolveError::TimedOut));
        assert_eq!(ledger.child_stats().reaped, 1);
        assert_eq!(ledger.child_stats().unconfirmed, 0);
        assert!(ledger.children().is_empty());
        drop(send);
    }
}
