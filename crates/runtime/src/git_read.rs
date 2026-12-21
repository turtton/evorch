//! Read-only git with the limits every caller needs: a bounded read of a git command's
//! output under a deadline, with the environment and configuration that could make a read
//! write, prompt, fetch or run user programs turned off.
//!
//! The reader is blocking and owns its inputs, so a service on an async runtime runs it on
//! the blocking pool ([`GitReader::run_blocking`]). It is shared by the thread start capture
//! ([`crate::thread_start`]) and the pull request checkout resolver
//! ([`crate::pull_requests::checkout`]).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

use sandbox::owned::{OwnedCommand, OwnedSession};
use sandbox::{ChildKind, SpawnLedger};

/// The most stderr bytes read from a git command.
pub(crate) const STDERR_LIMIT: usize = 64 * 1024;

/// Why a git read gave no output at all (a command that ran and failed has an exit
/// status in [`GitOutput`] instead).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GitReadError {
    /// The deadline passed; the command was killed.
    TimedOut,
    /// Stdout was longer than the limit; the command was killed.
    TooLarge,
    /// The command could not be started, or its output could not be read.
    Failed,
}

pub(crate) struct GitOutput {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) stderr: Vec<u8>,
}

/// Runs read-only git commands until `deadline`.
#[derive(Debug, Clone)]
pub(crate) struct GitReader {
    deadline: Instant,
    /// The core's ledger, when the read is the core's; the git process is
    /// registered in it and none starts once its fence is closed.
    ledger: Option<SpawnLedger>,
    /// Replaces the user's global config; tests only.
    #[cfg_attr(not(test), allow(dead_code))]
    global_config: Option<PathBuf>,
}

impl GitReader {
    pub(crate) fn new(deadline: Instant) -> Self {
        Self {
            deadline,
            ledger: None,
            global_config: None,
        }
    }

    /// A reader whose git processes are registered in `ledger`, when there is
    /// one: the core's reads pass its ledger, a read outside the core passes
    /// `None`.
    pub(crate) fn owned(deadline: Instant, ledger: Option<SpawnLedger>) -> Self {
        Self {
            ledger,
            ..Self::new(deadline)
        }
    }

    /// Registers every git process this reader starts in `ledger`.
    #[must_use]
    #[cfg(test)]
    pub(crate) fn with_ledger(mut self, ledger: SpawnLedger) -> Self {
        self.ledger = Some(ledger);
        self
    }

    /// Reads `path` instead of the user's global git config. Tests use it to isolate a
    /// run from the machine's configuration.
    #[cfg(test)]
    pub(crate) fn with_global_config(mut self, path: PathBuf) -> Self {
        self.global_config = Some(path);
        self
    }

    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }

    /// [`Self::run`] on the blocking pool, for a caller on an async runtime.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn run_blocking(
        &self,
        dir: PathBuf,
        arguments: Vec<String>,
        limit: usize,
    ) -> Result<GitOutput, GitReadError> {
        let reader = self.clone();
        tokio::task::spawn_blocking(move || {
            let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
            reader.run(&dir, &arguments, limit)
        })
        .await
        .unwrap_or(Err(GitReadError::Failed))
    }

    /// Run a read-only git command, killing it at the deadline or once stdout exceeds `limit`.
    pub(crate) fn run(
        &self,
        dir: &Path,
        arguments: &[&str],
        limit: usize,
    ) -> Result<GitOutput, GitReadError> {
        #[cfg(not(windows))]
        {
            let mut command = OwnedCommand::new("git");
            command.current_dir(dir);
            self.read(command, arguments, limit)
        }
        #[cfg(windows)]
        windows::run(self, dir, arguments, limit)
    }

    fn read(
        &self,
        mut command: OwnedCommand,
        arguments: &[&str],
        limit: usize,
    ) -> Result<GitOutput, GitReadError> {
        let deadline = self.deadline;
        // Inherited GIT_DIR/GIT_INDEX_FILE must not point the read at another repository.
        command.remove_inherited_git_environment();
        #[cfg(windows)]
        command.env("GIT_ALLOW_PROTOCOL", "");
        // The user's global config stays readable so its core.excludesFile still
        // hides ignored files; everything that could write, prompt, fetch or run
        // user programs is turned off.
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("LC_ALL", "C")
            // `git diff` rewrites a stat-dirty index even without optional locks.
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "diff.autoRefreshIndex=false",
            ])
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(path) = &self.global_config {
            command.env("GIT_CONFIG_GLOBAL", path);
        }
        if Instant::now() >= deadline {
            return Err(GitReadError::TimedOut);
        }
        // The session kills the command's whole group and reaps it when dropped,
        // so a timeout leaves neither the command nor a helper of it behind.
        #[cfg(windows)]
        let spawn = OwnedSession::spawn_single_owned;
        #[cfg(not(windows))]
        let spawn = OwnedSession::spawn_owned;
        let mut child = spawn(
            self.ledger.as_ref(),
            ChildKind::Other,
            Some("git-read"),
            &mut command,
        )
        .map_err(|_| GitReadError::Failed)?;
        let (sender, streams) = std::sync::mpsc::channel();
        for (index, stream, limit) in [
            (
                0,
                Box::new(child.take_stdout().expect("piped stdout")) as Box<dyn Read + Send>,
                limit,
            ),
            (
                1,
                Box::new(child.take_stderr().expect("piped stderr")),
                STDERR_LIMIT,
            ),
        ] {
            let sender = sender.clone();
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                let read = stream
                    .take(limit as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map(|_| bytes);
                let _ = sender.send((index, read));
            });
        }
        drop(sender);
        let mut output = [None, None];
        let failure = loop {
            if output.iter().all(Option::is_some) {
                break None;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            match streams.recv_timeout(remaining) {
                Ok((index, Ok(bytes))) if bytes.len() > limit && index == 0 => {
                    break Some(GitReadError::TooLarge);
                }
                Ok((index, Ok(bytes))) => output[index] = Some(bytes),
                Ok((_, Err(_))) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    break Some(GitReadError::Failed);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    break Some(GitReadError::TimedOut);
                }
            }
        };
        if let Some(reason) = failure {
            drop(child);
            return Err(reason);
        }
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Ok(None) | Err(_) => {
                    drop(child);
                    return Err(GitReadError::TimedOut);
                }
            }
        };
        let [stdout, stderr] = output.map(Option::unwrap_or_default);
        Ok(GitOutput {
            status,
            stdout,
            stderr,
        })
    }
}

#[cfg(windows)]
mod windows;

#[cfg(test)]
mod tests {
    use super::*;

    fn reader(ledger: &SpawnLedger) -> GitReader {
        GitReader::new(Instant::now() + Duration::from_secs(600)).with_ledger(ledger.clone())
    }

    #[test]
    fn a_read_registers_its_git_and_the_ledger_sees_it_reaped() {
        let ledger = SpawnLedger::new();
        let directory = test_support::files::long_tempdir().unwrap();

        let output = reader(&ledger)
            .run(directory.path(), &["--version"], 4096)
            .unwrap();

        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).starts_with("git version"));
        let stats = ledger.child_stats();
        assert_eq!(
            (stats.registered, stats.reaped, stats.unconfirmed),
            (1, 1, 0)
        );
    }

    #[cfg(windows)]
    #[test]
    fn native_capture_needs_no_git_on_path_and_rejects_included_filters() {
        use crate::thread_start::{CAPTURE_DEADLINE, capture, tests::git};
        use std::fs;
        use storage::thread_start::{NotReplayableReason, ThreadStartCapture};
        const CHILD: &str = "EVORCH_TEST_CAPTURE_GIT";
        if let Some(project) = std::env::var_os(CHILD) {
            let project = PathBuf::from(project);
            let start = Instant::now();
            let ledger = SpawnLedger::new();
            let capture = || {
                capture(
                    &project,
                    Instant::now() + CAPTURE_DEADLINE,
                    Some(ledger.clone()),
                )
            };
            let snapshot = match capture() {
                ThreadStartCapture::Replayable(state) => state,
                other => panic!("System32-only capture: {other:?}"),
            };
            eprintln!("Native thread capture took {:?}", start.elapsed());
            assert_eq!(snapshot.repo_prefix, "作業/");
            assert_eq!(
                snapshot.head_commit,
                std::env::var("EVORCH_TEST_HEAD").unwrap()
            );
            assert!(String::from_utf8_lossy(&snapshot.diff).contains("+after"));
            assert_eq!(snapshot.untracked.len(), 1);
            assert_eq!(snapshot.untracked[0].path, "作業/extra.txt");
            let root = project.parent().unwrap();
            let status = || {
                reader(&ledger).run(
                    root,
                    &["status", "--porcelain=v1", "--untracked-files=all"],
                    STDERR_LIMIT,
                )
            };
            let expected = status().unwrap().stdout;
            let home = PathBuf::from(std::env::var_os("HOME").unwrap());
            let global = home.join(".gitconfig");
            let existing = fs::read_to_string(&global).unwrap();
            fs::write(&global, format!("{existing}\n[filter \"lfs\"]\nclean=git-lfs clean -- %f\nprocess=git-lfs filter-process\nrequired=true\n")).unwrap();
            let start = Instant::now();
            let with_lfs = match capture() {
                ThreadStartCapture::Replayable(state) => state,
                other => panic!("unused global filter: {other:?}"),
            };
            eprintln!(
                "Native thread capture with globally configured LFS took {:?}",
                start.elapsed()
            );
            assert_eq!(with_lfs.diff, snapshot.diff);
            assert_eq!(with_lfs.untracked, snapshot.untracked);
            assert_eq!(expected, status().unwrap().stdout);
            fs::write(root.join(".gitattributes"), "*.txt filter=test\n").unwrap();
            let config = root.join(".git/config");
            let clean = fs::read_to_string(&config).unwrap();
            fs::write(&config, format!("{clean}\n[include]\npath=extra-filters\n")).unwrap();
            for key in ["clean", "process"] {
                fs::write(
                    root.join(".git/extra-filters"),
                    format!("[filter \"test\"]\n{key}=echo unexpected > marker\n"),
                )
                .unwrap();
                assert!(matches!(
                    capture(),
                    ThreadStartCapture::NotReplayable(NotReplayableReason::CaptureFailed)
                ));
                assert!(status().is_err());
                assert!(!root.join("marker").exists());
                assert_eq!(fs::read(project.join("tracked.txt")).unwrap(), b"after!\n");
            }
            let stats = ledger.child_stats();
            assert_eq!(stats.reaped, stats.registered);
            assert_eq!(stats.unconfirmed, 0);
            return;
        }
        let dir = test_support::files::long_tempdir().unwrap();
        let directory = windows_security::installation::Directory::pin(dir.path()).unwrap();
        let home = directory.dos_path().unwrap();
        let repo = home.join("repository");
        let sub = repo.join("作業");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("tracked.txt"), "before\n").unwrap();
        git(&repo, &["init", "--template="]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "initial"]);
        let head = String::from_utf8(git(&repo, &["rev-parse", "HEAD"])).unwrap();
        // Keep the size unchanged so status must really compare content
        // instead of deciding from the stat data that this path is dirty.
        fs::write(sub.join("tracked.txt"), "after!\n").unwrap();
        fs::File::options()
            .write(true)
            .open(sub.join("tracked.txt"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_675_026_054))
            .unwrap();
        fs::write(sub.join("extra.txt"), "extra").unwrap();
        fs::write(sub.join("omit.tmp"), "ignored").unwrap();
        fs::write(home.join("excludes"), "*.tmp\n").unwrap();
        fs::write(
            home.join(".gitconfig"),
            "[core]\nexcludesFile = ~/excludes\n",
        )
        .unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .env(CHILD, sub.canonicalize().unwrap())
            .env("HOME", home)
            .env("EVORCH_TEST_HEAD", head.trim())
            .env("PATH", windows_security::system_directory().unwrap())
            .arg("native_capture_needs_no_git_on_path_and_rejects_included_filters")
            .arg("--nocapture")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn a_closed_fence_starts_no_git() {
        let ledger = SpawnLedger::new();
        ledger.close_fence();
        let directory = test_support::files::long_tempdir().unwrap();

        let error = reader(&ledger)
            .run(directory.path(), &["--version"], 4096)
            .err();

        assert_eq!(error, Some(GitReadError::Failed));
        assert_eq!(ledger.child_stats().registered, 0);
    }
}
