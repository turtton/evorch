//! Process and PTY supervision for shell jobs.
use super::super::io_failed;
use super::{Completion, Input, Job, JobGroup};
use crate::ToolError;
use crate::tools::shell_escalation::PinnedEnv;
use sandbox::exec::ShellLaunch;
use sandbox::ledger::ChildKind;
use sandbox::owned::{OwnedChild, OwnedGroup, OwnedPtyChild, PipeChild};
use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};

#[cfg(any(windows, test))]
mod network;

#[cfg(windows)]
enum IsolatedLaunch {
    Ended(Completion),
    Running(Box<sandbox::windows::Child>, Option<Duration>),
}

#[cfg(windows)]
async fn launch_isolated(
    plan: sandbox::windows::IsolatedProcess,
    job: &Arc<Job>,
    cancel: &watch::Receiver<bool>,
    timeout: Option<Duration>,
    cpu: Option<sandbox::ShellCpuPlacement>,
) -> Result<IsolatedLaunch, ToolError> {
    // Preparation (including the snapshot) counts against this
    // launch's single timeout. Its worker waits through retirement.
    let end = timeout.map(|value| std::time::Instant::now() + value);
    let launched = plan
        .with_shell_cpu(cpu)
        .spawn_supervised(job.ledger.as_ref(), cancel.clone(), end, job.synchronous)
        .await;
    let child = match launched {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::Interrupted && *cancel.borrow() => {
            return Ok(IsolatedLaunch::Ended(Completion {
                status: "cancelled",
                exit_code: None,
                error: None,
            }));
        }
        Err(error)
            if error.kind() == std::io::ErrorKind::TimedOut
                && end.is_some_and(|at| at <= std::time::Instant::now()) =>
        {
            return Ok(IsolatedLaunch::Ended(Completion {
                status: "timed_out",
                exit_code: None,
                error: Some("timeout preparing the isolated command".into()),
            }));
        }
        Err(error) => return Err(job.launch_failed("isolated Windows command", error)),
    };

    Ok(IsolatedLaunch::Running(
        Box::new(child),
        end.map(|at| at.saturating_duration_since(std::time::Instant::now())),
    ))
}

// When a stop races the final transaction, only the owner's receipt can
// say whether an authorized change reached the workspace.
#[cfg(windows)]
fn after_edit(
    outcome: Option<sandbox::windows::EditOutcome>,
    receipt: Result<(), ToolError>,
    streams: Result<Completion, ToolError>,
) -> Result<Completion, ToolError> {
    use sandbox::windows::EditOutcome;
    // An uncertain commit must never be hidden by a secondary I/O error.
    receipt?;
    let completion = streams.map_err(|error| {
        if outcome == Some(EditOutcome::Committed) {
            io_failed(format!(
                "project edit committed, stream handling failed ({error})"
            ))
        } else {
            error
        }
    })?;
    Ok(match outcome {
        Some(EditOutcome::Committed) => Completion {
            status: "completed",
            exit_code: Some(0),
            error: None,
        },
        Some(EditOutcome::TimedOut) => Completion {
            status: "timed_out",
            exit_code: None,
            error: Some("timed out before applying the project edit".into()),
        },
        Some(EditOutcome::Cancelled) if completion.status != "timed_out" => Completion {
            status: "cancelled",
            exit_code: None,
            error: None,
        },
        _ => completion,
    })
}

#[cfg(all(test, windows))]
#[test]
fn final_edit_receipt_precedes_late_stop_or_drain_failure() {
    use sandbox::windows::EditOutcome;
    let drain = || Err(io_failed("lost stream"));
    let receipt = Err(io_failed("project edit outcome unknown"));
    let error = after_edit(None, receipt, drain()).err().unwrap();
    assert!(error.to_string().contains("project edit outcome unknown"));
    let committed = || Some(EditOutcome::Committed);
    let error = after_edit(committed(), Ok(()), drain()).err().unwrap();
    assert!(error.to_string().contains("project edit committed"));
    assert!(error.to_string().contains("lost stream"));
    for status in ["timed_out", "cancelled"] {
        let stopped = Completion {
            status,
            exit_code: None,
            error: None,
        };
        let done = after_edit(committed(), Ok(()), Ok(stopped.clone())).unwrap();
        assert_eq!((done.status, done.exit_code), ("completed", Some(0)));
        assert_eq!(
            after_edit(None, Ok(()), Ok(stopped)).unwrap().status,
            status
        );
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
        ShellLaunch::PublicRead(plan) => {
            drop(input);
            return Ok(network::run(job, plan.into_request(), cancel, timeout).await);
        }
        #[cfg(windows)]
        ShellLaunch::Isolated(plan) => {
            if pinned_env.is_some() {
                return Err(io_failed(
                    "isolated shells cannot inherit an approved host environment",
                ));
            }
            match launch_isolated(plan, job, &cancel, timeout, cpu).await? {
                IsolatedLaunch::Ended(completion) => return Ok(completion),
                IsolatedLaunch::Running(child, remaining) => {
                    (PipeChild::Isolated(*child), remaining)
                }
            }
        }
    };
    let group = child.group().clone();
    let mut stdin = child.take_stdin();
    let stdout = child.take_stdout();
    let stderr = child.take_stderr();
    job.register_process(Some(JobGroup::Owned(group)));
    let result = async {
        let mut stdout = stdout.ok_or_else(|| io_failed("missing stdout"))?;
        let mut stderr = stderr.ok_or_else(|| io_failed("missing stderr"))?;
        #[cfg(windows)]
        if let PipeChild::Isolated(child) = &mut child {
            child.acknowledge_setup();
        }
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
    if let PipeChild::Isolated(child) = &child {
        if child.retirement_confirmed() {
            // Report any file cleanup error without stranding the run's drain.
            job.confirm_teardown();
            job.mark_exited();
        }
        return after_edit(
            child.edit_outcome(),
            reaped.map(|_| ()).map_err(io_failed),
            result,
        );
    }
    reaped.map_err(io_failed)?;
    job.mark_exited();
    result
}

#[cfg(windows)]
const PTY_EOF: &[u8] = b"\x1a\r";
#[cfg(unix)]
const PTY_EOF: &[u8] = b"\x04";

// Keep the blocking wait off the executor. Windows isolation already
// has a registered blocking owner, so receive its retirement proof directly.
enum PtyWait {
    Blocking(tokio::task::JoinHandle<std::io::Result<std::process::ExitStatus>>),
    #[cfg(windows)]
    Isolated(Box<sandbox::windows::Child>),
}

impl PtyWait {
    async fn wait(&mut self, job: &Job) -> Result<std::process::ExitStatus, ToolError> {
        let result = match self {
            Self::Blocking(task) => task.await.map_err(io_failed)?,
            #[cfg(windows)]
            Self::Isolated(child) => {
                let result = child.wait().await;
                if child.retirement_confirmed() {
                    // Workspace cleanup can fail after the Job reached zero.
                    job.confirm_teardown();
                    job.mark_exited();
                }
                result
            }
        };
        let status = result.map_err(io_failed)?;
        job.mark_exited();
        Ok(status)
    }

    fn stop(&self, group: &OwnedGroup) -> std::io::Result<()> {
        match self {
            Self::Blocking(_) => group.kill(),
            #[cfg(windows)]
            Self::Isolated(child) => child.kill(),
        }
    }
}

pub(super) async fn run_pty(
    wrapped: ShellLaunch,
    job: &Arc<Job>,
    input: mpsc::Receiver<Input>,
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
    let (mut waiting, master, group, remaining) = match wrapped {
        ShellLaunch::Command(wrapped) => {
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
            (
                PtyWait::Blocking(tokio::task::spawn_blocking(move || child.wait())),
                master,
                group,
                timeout,
            )
        }
        #[cfg(windows)]
        ShellLaunch::PublicRead(_) => {
            return Err(io_failed("HTTPS reads do not support interactive jobs"));
        }
        #[cfg(windows)]
        ShellLaunch::Isolated(plan) => {
            match launch_isolated(plan, job, &cancel, timeout, cpu).await? {
                IsolatedLaunch::Ended(completion) => return Ok(completion),
                IsolatedLaunch::Running(mut child, remaining) => {
                    let Some(master) = child.take_terminal() else {
                        let result = child.kill_and_wait().await;
                        if child.retirement_confirmed() {
                            job.confirm_teardown();
                            job.mark_exited();
                        }
                        result.map_err(io_failed)?;
                        return Err(io_failed("missing Windows pseudoconsole"));
                    };
                    let group = child.group().clone();
                    (PtyWait::Isolated(child), master, group, remaining)
                }
            }
        }
    };
    // Also covers abandonment after the child moves into the blocking waiter.
    let _stop_on_drop = StopPty(group.clone());
    job.register_process(Some(JobGroup::Pty(group.clone())));
    let setup = master.try_clone_reader().and_then(|reader| {
        let writer = PtyInputWriter::new(input, job.synchronous, || master.take_writer())?;
        Ok((reader, writer))
    });
    let (mut reader, writer) = match setup {
        Ok(pair) => pair,
        Err(error) => {
            let killed = waiting.stop(&group);
            drop(master);
            waiting.wait(job).await?;
            killed.map_err(io_failed)?;
            return Err(io_failed(error));
        }
    };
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
    #[cfg(windows)]
    if let PtyWait::Isolated(child) = &mut waiting {
        child.acknowledge_setup();
    }
    let timer = deadline(remaining);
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
            status = waiting.wait(job) => {
                reaped = true;
                break match status {
                    Ok(status) => { let code = status.code().unwrap_or(1); Completion { status: if code == 0 { "completed" } else { "failed" }, exit_code: Some(code), error: None } },
                    Err(error) => { wait_error = Some(error); Completion { status: "failed", exit_code: None, error: None } },
                };
            }
        }
    };
    let killed = waiting.stop(&group);
    drop(master);
    // FinalStatus confirms root reap and group KILL submission, not all
    // descendants' exit/reap. Join the waiter before reporting completion.
    if !reaped {
        wait_error = waiting.wait(job).await.err();
    }
    let read_result = reader_task.await;
    let streams = writer
        .finish()
        .await
        .map_err(io_failed)
        .and(killed.map_err(io_failed))
        .and(read_result.map_err(io_failed).and_then(|result| result));
    #[cfg(windows)]
    if let PtyWait::Isolated(child) = &waiting {
        return after_edit(
            child.edit_outcome(),
            wait_error.map_or(Ok(()), Err),
            streams.map(|()| completion),
        );
    }
    streams?;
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

// A blocking reader and a process waiter can occupy the entire Tokio
// blocking pool. Give terminal input (including synchronous EOF and the
// writer's potentially blocking Drop) its own worker. It takes ownership
// only after thread creation succeeds. Dropping the supervisor signals it.
pub(super) struct PtyInputWriter {
    stop: tokio::sync::oneshot::Sender<()>,
    finished: tokio::sync::oneshot::Receiver<()>,
}

impl PtyInputWriter {
    pub(super) fn new(
        mut input: mpsc::Receiver<Input>,
        synchronous: bool,
        take: impl FnOnce() -> std::io::Result<Box<dyn Write + Send>>,
    ) -> std::io::Result<Self> {
        use tokio::sync::oneshot;
        let executor = tokio::runtime::Handle::current();
        let (start, ready) = std::sync::mpsc::sync_channel::<Box<dyn Write + Send>>(1);
        let (stop, mut stopping) = oneshot::channel();
        let (done, finished) = oneshot::channel();
        std::thread::Builder::new()
            .name("pty-input".into())
            .spawn(move || {
                let Ok(writer) = ready.recv() else {
                    return;
                };
                let mut writer = Some(writer);
                if synchronous {
                    #[cfg(windows)]
                    if let Some(writer) = writer.as_mut() {
                        let _ = writer.write_all(PTY_EOF);
                    }
                } else {
                    while let Some(request) = executor.block_on(async {
                        tokio::select! {
                            biased;
                            _ = &mut stopping => None,
                            request = input.recv() => request,
                        }
                    }) {
                        let result = match writer.as_mut() {
                            Some(writer) => writer
                                .write_all(&request.bytes)
                                .and_then(|()| {
                                    if request.close {
                                        writer.write_all(PTY_EOF)?;
                                    }
                                    writer.flush()
                                })
                                .map_err(|error| error.to_string()),
                            None => Err("stdin is closed".into()),
                        };
                        if request.close {
                            writer = None;
                        }
                        let _ = request.result.send(result);
                    }
                }
                drop(writer);
                let _ = done.send(());
            })?;
        start
            .send(take()?)
            .map_err(|_| std::io::Error::other("terminal input worker was lost"))?;
        Ok(Self { stop, finished })
    }

    async fn finish(self) -> std::io::Result<()> {
        let _ = self.stop.send(());
        self.finished
            .await
            .map_err(|_| std::io::Error::other("terminal input worker was lost"))
    }
}
