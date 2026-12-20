//! Process and PTY supervision for shell jobs.
use super::super::io_failed;
use super::{Completion, Input, Job, JobGroup};
use crate::ToolError;
use crate::tools::shell_escalation::PinnedEnv;
use sandbox::ledger::ChildKind;
use sandbox::owned::{OwnedChild, OwnedGroup, OwnedPtyChild};
use sandbox::{WrappedCommand, exec::ShellLaunch};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

// A distinct launch contract, shared pipe, input and completion semantics.
enum PipeChild {
    Command(OwnedChild),
    #[cfg(windows)]
    Isolated(sandbox::windows::Child),
}

impl PipeChild {
    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match self {
            Self::Command(child) => child.wait().await,
            #[cfg(windows)]
            Self::Isolated(child) => child.wait().await,
        }
    }

    async fn kill_and_wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match self {
            Self::Command(child) => child.kill_and_wait().await,
            #[cfg(windows)]
            Self::Isolated(child) => child.kill_and_wait().await,
        }
    }
}

pub(super) async fn run_pipe(
    wrapped: ShellLaunch,
    pinned_env: Option<&PinnedEnv>,
    job: &Arc<Job>,
    mut input: mpsc::Receiver<Input>,
    mut cancel: watch::Receiver<bool>,
    timeout: Option<Duration>,
    cpu: Option<sandbox::ShellCpuPlacement>,
) -> Result<Completion, ToolError> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if *cancel.borrow() {
        return Ok(Completion {
            status: "cancelled",
            exit_code: None,
            error: None,
        });
    }
    let (mut child, remaining) = match wrapped {
        ShellLaunch::Command(wrapped) => {
            let mut command = wrapped.to_owned_command();
            if let Some(env) = pinned_env {
                env.apply(&mut command);
            }
            command
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .stdin(if job.synchronous {
                    std::process::Stdio::null()
                } else {
                    std::process::Stdio::piped()
                });
            // Dropping this future mid-launch leaves the child to its owner's Drop,
            // which kills and reaps its group.
            let child = OwnedChild::spawn_blocking_with_cpu(
                job.ledger.clone(),
                ChildKind::ShellJob,
                Some("shell-pipe".to_owned()),
                command,
                cpu,
            )
            .await
            .map_err(|error| job.launch_failed(&wrapped.program, error))?;

            (PipeChild::Command(child), timeout)
        }
        #[cfg(windows)]
        ShellLaunch::Isolated(plan) => {
            if pinned_env.is_some() {
                return Err(io_failed(
                    "isolated shells cannot inherit an approved host environment",
                ));
            }
            // Preparation (including the snapshot) counts against this
            // launch's single timeout. Its worker waits through retirement.
            let end = timeout.map(|value| std::time::Instant::now() + value);
            let launched = plan
                .spawn(job.ledger.as_ref(), cancel.clone(), end, job.synchronous)
                .await;
            let child = match launched {
                Ok(child) => child,
                Err(error)
                    if error.kind() == std::io::ErrorKind::Interrupted && *cancel.borrow() =>
                {
                    return Ok(Completion {
                        status: "cancelled",
                        exit_code: None,
                        error: None,
                    });
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::TimedOut
                        && end.is_some_and(|at| at <= std::time::Instant::now()) =>
                {
                    return Ok(Completion {
                        status: "timed_out",
                        exit_code: None,
                        error: Some("timeout preparing the isolated command".into()),
                    });
                }
                Err(error) => return Err(job.launch_failed("isolated Windows command", error)),
            };
            (
                PipeChild::Isolated(child),
                end.map(|at| at.saturating_duration_since(std::time::Instant::now())),
            )
        }
    };
    let (group, mut stdin, stdout, stderr) = match &mut child {
        PipeChild::Command(child) => (
            child.group().clone(),
            child.take_stdin(),
            child.take_stdout(),
            child.take_stderr(),
        ),
        #[cfg(windows)]
        PipeChild::Isolated(child) => (
            child.group().clone(),
            child.take_stdin(),
            child.take_stdout(),
            child.take_stderr(),
        ),
    };
    job.register_process(Some(JobGroup::Owned(group)));
    let result = async {
        let mut stdout = stdout.ok_or_else(|| io_failed("missing stdout"))?;
        let mut stderr = stderr.ok_or_else(|| io_failed("missing stderr"))?;
        let timer = deadline(remaining);
        tokio::pin!(timer);
        let mut out = [0u8; 8192];
        let mut err = [0u8; 8192];
        let mut out_open = true;
        let mut err_open = true;
        let mut exit = None;
        let mut stopped = None;
        loop {
            if exit.is_some() && !out_open && !err_open {
                break;
            }
            tokio::select! {
                biased;
                _ = async { let _ = cancel.wait_for(|value| *value).await; }, if stopped.is_none() => { child.kill_and_wait().await.map_err(io_failed)?; job.mark_exited(); exit = Some(-1); stdin = None; stopped = Some(Completion { status: "cancelled", exit_code: None, error: None }); }
                _ = &mut timer, if stopped.is_none() => { child.kill_and_wait().await.map_err(io_failed)?; job.mark_exited(); exit = Some(-1); stdin = None; stopped = Some(Completion { status: "timed_out", exit_code: None, error: Some(format!("timed out after {} ms; process group stopped", timeout.expect("timer only resolves with a timeout").as_millis())) }); }
                // A shell exiting must not leave detached descendants holding the
                // output pipes or mutating the workspace after completion: waiting
                // kills them before it reaps the shell.
                status = child.wait(), if exit.is_none() => {
                    exit = Some(status.map_err(io_failed)?.code().unwrap_or(-1));
                    job.mark_exited();
                    stdin = None;
                }
                request = input.recv() => if let Some(request) = request {
                    let written = match stdin.as_mut() {
                        Some(writer) => tokio::time::timeout(Duration::from_secs(2), writer.write_all(&request.bytes)).await.map_err(|_| "stdin write timed out; input may be partial".to_owned()).and_then(|result| result.map_err(|error| error.to_string())),
                        None => Err("stdin is closed".into()),
                    };
                    if request.close { stdin = None; }
                    let _ = request.result.send(written);
                },
                read = stdout.read(&mut out), if out_open => { let count = read.map_err(io_failed)?; out_open = count > 0; job.push(0, &out[..count]); }
                read = stderr.read(&mut err), if err_open => { let count = read.map_err(io_failed)?; err_open = count > 0; job.push(1, &err[..count]); }
            }
        }
        if let Some(completion) = stopped { return Ok(completion); }
        let code = exit.unwrap_or(-1);
        Ok(Completion {
            status: if code == 0 { "completed" } else { "failed" },
            exit_code: Some(code),
            error: None,
        })
    }.await;
    let reaped = child.kill_and_wait().await;
    #[cfg(windows)]
    if let PipeChild::Isolated(child) = &child
        && child.retirement_confirmed()
    {
        // Report any file cleanup error without stranding the run's drain.
        job.confirm_teardown();
        job.mark_exited();
    }
    reaped.map_err(io_failed)?;
    job.mark_exited();
    result
}

#[cfg(windows)]
const PTY_EOF: &[u8] = b"\x1a\r";
#[cfg(unix)]
const PTY_EOF: &[u8] = b"\x04";

pub(super) async fn run_pty(
    wrapped: &WrappedCommand,
    job: &Arc<Job>,
    mut input: mpsc::Receiver<Input>,
    mut cancel: watch::Receiver<bool>,
    timeout: Option<Duration>,
    cpu: Option<sandbox::ShellCpuPlacement>,
) -> Result<Completion, ToolError> {
    if *cancel.borrow() {
        return Ok(Completion {
            status: "cancelled",
            exit_code: None,
            error: None,
        });
    }
    let (mut child, master) = OwnedPtyChild::spawn_blocking_with_cpu(
        job.ledger.clone(),
        ChildKind::ShellJob,
        Some("shell-pty".into()),
        wrapped.to_owned_pty_command(),
        portable_pty::PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        },
        cpu,
    )
    .await
    .map_err(|error| job.launch_failed(&wrapped.program, error))?;
    let group = child.group().clone();
    // Also covers abandonment after the child moves into the blocking waiter.
    let _stop_on_drop = StopPty(group.clone());
    job.register_process(Some(JobGroup::Pty(group.clone())));
    let mut reader = master.try_clone_reader().map_err(io_failed)?;
    let writer = PtyInputWriter::new(master.take_writer().map_err(io_failed)?);
    let output_job = Arc::clone(job);
    let (read_error_tx, mut read_error_rx) = tokio::sync::oneshot::channel();
    let reader_task = tokio::task::spawn_blocking(move || -> Result<(), ToolError> {
        let mut buffer = [0u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => output_job.push(0, &buffer[..count]),
                #[cfg(unix)]
                Err(error) if error.raw_os_error() == Some(5) => break,
                #[cfg(windows)]
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => break,
                Err(error) => {
                    let _ = read_error_tx.send(());
                    return Err(io_failed(error));
                }
            }
        }
        Ok(())
    });
    if job.synchronous {
        let writer = Arc::clone(writer.shared());
        tokio::task::spawn_blocking(move || {
            let mut input = writer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            #[cfg(windows)]
            if let Some(writer) = input.as_mut() {
                let _ = writer.write_all(PTY_EOF);
            }
            *input = None;
        })
        .await
        .map_err(io_failed)?;
    }
    let mut waiting = tokio::task::spawn_blocking(move || child.wait());
    let mut writing: Option<tokio::task::JoinHandle<()>> = None;
    let timer = deadline(timeout);
    tokio::pin!(timer);
    let mut reaped = false;
    let mut read_error_seen = false;
    let mut wait_error = None;
    let completion = loop {
        tokio::select! {
            biased;
            _ = async { let _ = cancel.wait_for(|value| *value).await; } => { break Completion { status: "cancelled", exit_code: None, error: None }; }
            _ = &mut timer => { break Completion { status: "timed_out", exit_code: None, error: Some(format!("timed out after {} ms; process group stopped", timeout.expect("timer only resolves with a timeout").as_millis())) }; }
            read_error = &mut read_error_rx, if !read_error_seen => if read_error.is_ok() {
                break Completion { status: "failed", exit_code: None, error: None };
            } else {
                read_error_seen = true;
            },
            status = &mut waiting => {
                reaped = true;
                break match status.map_err(io_failed).and_then(|status| status.map_err(io_failed)) {
                    Ok(status) => { job.mark_exited(); let code = status.code().unwrap_or(1); Completion { status: if code == 0 { "completed" } else { "failed" }, exit_code: Some(code), error: None } },
                    Err(error) => { wait_error = Some(error); Completion { status: "failed", exit_code: None, error: None } },
                };
            }
            _ = async { if let Some(task) = writing.as_mut() { let _ = task.await; } else { std::future::pending::<()>().await; } } => { writing = None; }
            request = input.recv(), if writing.is_none() => if let Some(request) = request {
                let writer = Arc::clone(writer.shared());
                // Blocking PTY writes run off the async executor. Cancellation
                // kills the peer, making a blocked writer return an error.
                writing = Some(tokio::task::spawn_blocking(move || {
                    let mut writer = writer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let result = match writer.as_mut() {
                        Some(writer) => writer.write_all(&request.bytes).and_then(|()| {
                            if request.close { writer.write_all(PTY_EOF)?; }
                            writer.flush()
                        }).map_err(|error| error.to_string()),
                        None => Err("stdin is closed".into()),
                    };
                    if request.close { *writer = None; }
                    let _ = request.result.send(result);
                }));
            },
        }
    };
    let killed = group.kill();
    drop(master);
    // FinalStatus confirms root reap and group KILL submission, not all
    // descendants' exit/reap. Join the waiter before reporting completion.
    if !reaped {
        waiting.await.map_err(io_failed)?.map_err(io_failed)?;
        job.mark_exited();
    }
    let read_result = reader_task.await;
    killed.map_err(io_failed)?;
    if let Some(writing) = writing {
        let _ = writing.await;
    }
    read_result.map_err(io_failed)??;
    if let Some(error) = wait_error {
        return Err(error);
    }
    Ok(completion)
}

async fn deadline(timeout: Option<Duration>) {
    match timeout {
        Some(timeout) => tokio::time::sleep(timeout).await,
        None => std::future::pending::<()>().await,
    }
}

/// A typed stop capability, not a receipt and never a bare numeric PGID.
struct StopPty(OwnedGroup);
impl Drop for StopPty {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

// portable-pty sends EOT from writer Drop. The only async-owned Arc is this
// wrapper: on completion, IO failure or task abandonment its last release runs
// off-worker; temporary clones are held only by blocking write tasks.
type SharedPtyWriter = Arc<Mutex<Option<Box<dyn Write + Send>>>>;
pub(super) struct PtyInputWriter(Option<SharedPtyWriter>);
impl PtyInputWriter {
    pub(super) fn new(writer: Box<dyn Write + Send>) -> Self {
        Self(Some(Arc::new(Mutex::new(Some(writer)))))
    }
    fn shared(&self) -> &SharedPtyWriter {
        self.0.as_ref().expect("writer cleanup not started")
    }
}
impl Drop for PtyInputWriter {
    fn drop(&mut self) {
        if let Some(writer) = self.0.take() {
            let _ = std::thread::Builder::new()
                .name("pty-writer-cleanup".into())
                .spawn(move || drop(writer));
        }
    }
}
