//! The optional verification command, run in a replay's final workspace under
//! the same network-isolated sandbox as the replay's tools (ADR 0036 §7).

use std::collections::VecDeque;
use std::path::Path;
use std::time::{Duration, Instant};

use sandbox::{Sandbox, SpawnLedger, exec::ProcessSpec};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::driver::CancelSignal;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
const TAIL_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verification {
    pub command: String,
    pub passed: bool,
    /// `None` when the command did not exit on its own.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub elapsed_ms: u64,
    pub stdout_tail: String,
    pub stderr_tail: String,
    /// Why the command could not be started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Verification {
    pub(crate) fn unstarted(command: &str, error: String) -> Self {
        Self {
            command: command.to_owned(),
            passed: false,
            exit_code: None,
            timed_out: false,
            elapsed_ms: 0,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            error: Some(error),
        }
    }
}

/// Run a verification script inside the replay sandbox. Unix uses sh -c.
/// Windows requires an owned sandbox and a read-only isolated snapshot.
/// Only a zero exit within the timeout passes.
///
/// When `cancel` is already set the command is not started; when it is set
/// while the command runs, the command and what it left running are killed and
/// reaped before this returns, and the result is a failure that says so.
pub async fn run(
    sandbox: &dyn Sandbox,
    command: &str,
    cwd: &Path,
    env: Vec<(String, String)>,
    timeout: Duration,
    cancel: Option<&CancelSignal>,
) -> Verification {
    run_with_ledger(sandbox, command, cwd, env, timeout, cancel, None).await
}

/// The caller retains the ledger and retires it before accepting the result.
/// A Windows replay always supplies its phase ledger.
pub async fn run_with_ledger(
    sandbox: &dyn Sandbox,
    command: &str,
    cwd: &Path,
    env: Vec<(String, String)>,
    timeout: Duration,
    cancel: Option<&CancelSignal>,
    ledger: Option<SpawnLedger>,
) -> Verification {
    if cancel.is_some_and(|cancel| *cancel.borrow()) {
        return Verification::unstarted(command, CANCELLED.to_owned());
    }
    let started = Instant::now();
    let Some(deadline) = started
        .checked_add(timeout)
        .map(tokio::time::Instant::from_std)
    else {
        return Verification::unstarted(command, "verification timeout is too large".into());
    };
    let launch = match sandbox.prepare_process(ProcessSpec::EvalVerification {
        script: command.to_owned(),
        cwd: cwd.to_owned(),
        extra_env: env,
    }) {
        Ok(launch) => launch,
        Err(error) => return Verification::unstarted(command, error.to_string()),
    };
    let (_keep, signal) = tokio::sync::watch::channel(false);
    let signal = cancel.unwrap_or(&signal);
    // Staging and process creation use the same absolute deadline as the
    // command and both drains. The launcher owns cancellation through reap.
    let mut child = match launch.spawn_until(ledger, signal, deadline).await {
        Ok(child) => child,
        Err(error) => {
            let mut result = Verification::unstarted(command, error.to_string());
            result.elapsed_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
            if !sandbox::owned::launch_cleanup_unconfirmed(&error) {
                if *signal.borrow() {
                    result.error = Some(CANCELLED.to_owned());
                } else if error.kind() == std::io::ErrorKind::TimedOut
                    || started.elapsed() >= timeout
                {
                    result.timed_out = true;
                    result.error = None;
                }
            }
            return result;
        }
    };
    let (mut stdout, mut stderr) = (child.take_stdout(), child.take_stderr());
    let mut out = Tail::default();
    let mut err = Tail::default();
    // Unix retains the exited leader while draining, and Windows retains
    // the Job. Neither can signal a reused process group.
    let finished = tokio::select! {
        biased;
        () = cancelled(cancel) => Ok(None),
        finished = tokio::time::timeout_at(deadline, async {
            let (exited, (), ()) = tokio::join!(
                child.exited(),
                drain(stdout.as_mut(), &mut out),
                drain(stderr.as_mut(), &mut err)
            );
            exited
        }) => finished.map(Some),
    };
    // Stop what the command left running (after a timeout, the command too)
    // and reap it.
    let reaped = tokio::time::timeout(Duration::from_secs(1), child.kill_and_wait()).await;
    let (exit_code, timed_out, error) = match (finished, reaped) {
        (Err(_), _) => (None, true, None),
        (Ok(None), Ok(Ok(_))) => (None, false, Some(CANCELLED.to_owned())),
        (Ok(None), Ok(Err(error))) => (None, false, Some(format!("{CANCELLED}: {error}"))),
        (Ok(None), Err(_)) => (
            None,
            false,
            Some(format!("{CANCELLED}; the command was not reaped")),
        ),
        (Ok(Some(Err(error))), _) | (Ok(Some(Ok(()))), Ok(Err(error))) => {
            (None, false, Some(error.to_string()))
        }
        (Ok(Some(Ok(()))), Ok(Ok(status))) => (status.code(), false, None),
        (Ok(Some(Ok(()))), Err(_)) => (
            None,
            false,
            Some("the exited command was not reaped".into()),
        ),
    };
    Verification {
        command: command.to_owned(),
        passed: exit_code == Some(0),
        exit_code,
        timed_out,
        elapsed_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
        stdout_tail: out.text(),
        stderr_tail: err.text(),
        error,
    }
}

const CANCELLED: &str = "cancelled: the evaluation was asked to stop";

/// Resolves when the evaluation is asked to stop, and never without a signal.
async fn cancelled(cancel: Option<&CancelSignal>) {
    if let Some(cancel) = cancel {
        let mut cancel = cancel.clone();
        if cancel.wait_for(|requested| *requested).await.is_ok() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

/// The last `TAIL_BYTES` of a stream, marking that earlier output was dropped.
struct Tail {
    bytes: VecDeque<u8>,
    dropped: bool,
    redactor: secret_guard::SecretRedactor,
    limit: usize,
}

impl Default for Tail {
    fn default() -> Self {
        let redactor = secret_guard::SecretRedactor::from_env();
        let limit = TAIL_BYTES
            .saturating_add(redactor.max_credential_len())
            .saturating_add(4);
        Self {
            bytes: VecDeque::new(),
            dropped: false,
            redactor,
            limit,
        }
    }
}

impl Tail {
    fn push(&mut self, chunk: &[u8]) {
        let excess = self
            .bytes
            .len()
            .saturating_add(chunk.len())
            .saturating_sub(self.limit);
        self.dropped |= excess > 0;
        if chunk.len() >= self.limit {
            self.bytes.clear();
            self.bytes.extend(&chunk[chunk.len() - self.limit..]);
        } else {
            self.bytes.drain(..excess);
            self.bytes.extend(chunk);
        }
    }

    fn text(&self) -> String {
        let bytes: Vec<u8> = self.bytes.iter().copied().collect();
        let start = bytes.len().saturating_sub(TAIL_BYTES);
        let text = String::from_utf8_lossy(&bytes[start..]);
        let left = String::from_utf8_lossy(&bytes[..start]);
        let safe = secret_guard::project_window_with_origin(
            &self.redactor,
            &left,
            &text,
            "",
            !self.dropped,
        );
        let start_safe = safe
            .text
            .ceil_char_boundary(safe.text.len().saturating_sub(TAIL_BYTES.max(text.len())));
        let text = &safe.text[start_safe..];
        if self.dropped || start > 0 {
            format!("[earlier output omitted]\n{text}")
        } else {
            text.to_owned()
        }
    }
}

async fn drain(reader: Option<&mut (impl AsyncRead + Unpin)>, tail: &mut Tail) {
    let Some(reader) = reader else {
        return;
    };
    let mut buffer = [0_u8; 8192];
    while let Ok(read) = reader.read(&mut buffer).await {
        if read == 0 {
            break;
        }
        tail.push(&buffer[..read]);
    }
}

#[cfg(test)]
mod parity_tests;

#[cfg(test)]
mod tests {
    use sandbox::DirectSandbox;

    use super::*;

    async fn verify(command: &str, timeout: Duration) -> Verification {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("marker"), "present").unwrap();
        run(
            &DirectSandbox::new_unchecked(),
            command,
            dir.path(),
            vec![("EVAL_FLAG".into(), "set".into())],
            timeout,
            None,
        )
        .await
    }

    #[tokio::test]
    async fn physical_window_verification_tails() {
        let (first, last) = ("orchard-", "barometer");
        let value = [first, last].concat();
        const CHILD: &str = "EVORCH_TEST_VERIFY_WINDOW_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let (_, module) = module_path!().split_once("::").unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    &format!("{module}::physical_window_verification_tails"),
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("OPENAI_API_KEY", &value)
                .status()
                .unwrap();
            assert!(status.success(), "configured subprocess failed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let ordinary = " ordinary output\n";
        let rest = "y".repeat(TAIL_BYTES - last.len() - ordinary.len());
        let split_value = [&"x".repeat(TAIL_BYTES), " ", &value, ordinary, &rest].concat();
        std::fs::write(dir.path().join("both"), split_value).unwrap();
        let verification = run(
            &DirectSandbox::new_unchecked(),
            "cat both; cat both >&2",
            dir.path(),
            vec![],
            DEFAULT_TIMEOUT,
            None,
        )
        .await;
        assert!(
            verification.passed && !verification.timed_out,
            "verification did not pass"
        );
        for text in [&verification.stdout_tail, &verification.stderr_tail] {
            assert!(!text.contains(last), "verification tail contains fragment");
            assert!(
                text.starts_with("[earlier output omitted]\n"),
                "missing cap notice"
            );
            assert!(text.contains(ordinary), "ordinary suffix lost");
        }
        std::fs::write(dir.path().join("out"), first).unwrap();
        std::fs::write(dir.path().join("err"), last).unwrap();
        let split_streams = run(
            &DirectSandbox::new_unchecked(),
            "cat out; cat err >&2",
            dir.path(),
            vec![],
            DEFAULT_TIMEOUT,
            None,
        )
        .await;
        assert!(
            split_streams.passed
                && split_streams.stdout_tail == first
                && split_streams.stderr_tail == last,
            "independent stdout and stderr were joined for detection"
        );
    }

    #[test]
    fn physical_window_tail_preserves_lossy_decoder_and_memory_bound() {
        for length in [TAIL_BYTES - 1, TAIL_BYTES, TAIL_BYTES + 1, TAIL_BYTES * 5] {
            let mut bytes = vec![b'x'; length];
            bytes[length - 2] = 0xff;
            for chunk_size in [1, 8192, bytes.len()] {
                let mut tail = Tail::default();
                for chunk in bytes.chunks(chunk_size) {
                    tail.push(chunk);
                    assert!(
                        tail.bytes.len() <= tail.limit,
                        "verification context exceeded bound"
                    );
                    assert!(
                        tail.bytes.capacity() <= tail.limit.next_power_of_two(),
                        "verification allocation grew with the input chunk"
                    );
                }
                let raw = String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(TAIL_BYTES)..]);
                let expected = if length > TAIL_BYTES {
                    format!("[earlier output omitted]\n{raw}")
                } else {
                    raw.into_owned()
                };
                assert!(
                    tail.text() == expected,
                    "non-secret verification tail changed"
                );
            }
        }
    }

    #[tokio::test]
    async fn passing_and_failing_commands_record_their_exit_and_output() {
        // Given / When: a command that reads the workspace and the environment, and one that fails.
        let passed = verify("cat marker; echo \" $EVAL_FLAG\"", DEFAULT_TIMEOUT).await;
        let failed = verify("echo broken >&2; exit 3", DEFAULT_TIMEOUT).await;

        // Then: the first passes in the workspace with the extra environment; the second fails.
        assert!(passed.passed, "{passed:?}");
        assert_eq!(passed.exit_code, Some(0));
        assert_eq!(passed.stdout_tail, "present set\n");
        assert!(!failed.passed);
        assert_eq!(failed.exit_code, Some(3));
        assert_eq!(failed.stderr_tail, "broken\n");
        assert!(!failed.timed_out);
    }

    #[tokio::test]
    async fn a_command_that_outlives_its_timeout_fails() {
        // Given / When: a command that would run far longer than its timeout.
        let verification = verify("echo started; sleep 30", Duration::from_millis(200)).await;

        // Then: it is stopped well before it would end and counted as failed.
        assert!(verification.timed_out);
        assert!(!verification.passed);
        assert_eq!(verification.exit_code, None);
        assert!(verification.elapsed_ms < 30_000);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_timeout_also_stops_what_the_command_started_in_the_background() {
        // Given / When: a command that leaves a background helper and outlives its timeout.
        let verification = verify("sleep 30 & echo $!; wait", Duration::from_millis(500)).await;

        // Then: the helper stops with the command's process group.
        assert!(verification.timed_out, "{verification:?}");
        let helper = verification.stdout_tail.trim().to_owned();
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::fs::read_to_string(format!("/proc/{helper}/stat")).is_ok_and(|stat| {
            stat.rsplit_once(')')
                .is_some_and(|(_, rest)| !rest.trim_start().starts_with('Z'))
        }) {
            assert!(Instant::now() < deadline, "helper {helper} still runs");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_command_runs_in_its_own_session_without_evorch_descriptors() {
        use std::os::fd::AsRawFd;
        // Given: evorch holds a descriptor without O_CLOEXEC.
        let held = tempfile::NamedTempFile::new().unwrap();
        let fd = rustix::io::fcntl_dupfd_cloexec(&held, 100).unwrap();
        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::empty()).unwrap();

        // When: the verification command reports its pid, its session and that descriptor.
        let verification = verify(
            &format!(
                "echo $$; cut -d' ' -f6 /proc/$$/stat; readlink /proc/$$/fd/{} || echo descriptor-closed",
                fd.as_raw_fd()
            ),
            DEFAULT_TIMEOUT,
        )
        .await;

        // Then: it leads a session of its own and the descriptor did not reach it.
        let lines: Vec<&str> = verification.stdout_tail.lines().collect();
        let [pid, session, descriptor] = lines[..] else {
            panic!("{verification:?}");
        };
        assert!(pid.parse::<u32>().is_ok(), "{verification:?}");
        assert_eq!(session, pid, "{verification:?}");
        assert_eq!(descriptor, "descriptor-closed", "{verification:?}");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancelling_a_running_command_kills_and_reaps_it_before_returning() {
        use std::io::Read as _;
        // Given: a command that reports its pid and that it runs, then would
        // outlive the test and leave a mark.
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &ready,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RWXU,
            0,
        )
        .unwrap();
        let (cancel, signal) = tokio::sync::watch::channel(false);
        let command = "echo $$ > pid; echo ready > ready; sleep 30; touch after";
        let sandbox = DirectSandbox::new_unchecked();

        // When: it is cancelled once it says it runs.
        let (verification, ()) = tokio::join!(
            run(
                &sandbox,
                command,
                dir.path(),
                Vec::new(),
                DEFAULT_TIMEOUT,
                Some(&signal),
            ),
            async {
                let fifo = ready.clone();
                tokio::task::spawn_blocking(move || {
                    let mut text = String::new();
                    std::fs::File::open(fifo)
                        .unwrap()
                        .read_to_string(&mut text)
                        .unwrap();
                })
                .await
                .unwrap();
                cancel.send(true).unwrap();
            }
        );

        // Then: it failed as cancelled, its process is gone and reaped, and
        // nothing ran after the cancellation.
        assert!(!verification.passed);
        assert!(!verification.timed_out);
        assert_eq!(verification.exit_code, None);
        assert_eq!(verification.error.as_deref(), Some(CANCELLED));
        let pid = std::fs::read_to_string(dir.path().join("pid")).unwrap();
        assert!(
            !Path::new(&format!("/proc/{}", pid.trim())).exists(),
            "{pid} was not reaped"
        );
        assert!(!dir.path().join("after").exists());
    }

    #[tokio::test]
    async fn a_command_is_not_started_once_cancellation_was_requested() {
        // Given: the evaluation was already asked to stop.
        let dir = tempfile::tempdir().unwrap();
        let (_cancel, signal) = tokio::sync::watch::channel(true);

        // When: a verification is run.
        let verification = run(
            &DirectSandbox::new_unchecked(),
            "touch started",
            dir.path(),
            Vec::new(),
            DEFAULT_TIMEOUT,
            Some(&signal),
        )
        .await;

        // Then: nothing started.
        assert!(!verification.passed);
        assert_eq!(verification.error.as_deref(), Some(CANCELLED));
        assert!(!dir.path().join("started").exists());
    }

    #[test]
    fn long_output_keeps_only_its_tail() {
        // Given: more output than the tail holds.
        let mut tail = Tail::default();
        tail.push(&vec![b'a'; TAIL_BYTES]);
        tail.push(b"end");

        // When / Then: the beginning is dropped and marked.
        let text = tail.text();
        assert!(text.starts_with("[earlier output omitted]\n"));
        assert!(text.ends_with("aend"));
        assert_eq!(text.len(), "[earlier output omitted]\n".len() + TAIL_BYTES);
    }
}
