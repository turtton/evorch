//! The private probe supervisor. The host side (reading the description, the deadline, the
//! cancellation and the reap) is shared; the forked supervisor is one module per platform
//! (ADR 0054 D1): a subreaper on Linux, a process-group supervisor on aarch64-darwin.
use super::ProbeLimits;
use std::{
    future::Future,
    io,
    os::fd::{AsRawFd, OwnedFd},
    path::Path,
};
use tokio::io::unix::AsyncFd;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[path = "supervisor/darwin.rs"]
mod sys;
#[cfg(target_os = "linux")]
#[path = "supervisor/linux.rs"]
mod sys;

const EXIT_DEADLINE: i32 = 124;
const EXIT_FAILURE: i32 = 125;

pub(super) async fn probe(
    path: &Path,
    limits: ProbeLimits,
    cancel: impl Future<Output = ()>,
) -> io::Result<Vec<u8>> {
    let (output_read, control_write, pid) = sys::start(path, limits)?;
    let mut guard = CancelOnDrop {
        control: Some(control_write),
        pid,
        waiter: None,
    };
    // This thread owns waitpid even if the async operation is dropped. Control
    // EOF asks the supervisor to kill/reap before exiting, never SIGKILL it.
    let (tx, rx) = tokio::sync::oneshot::channel();
    guard.waiter = Some(std::thread::spawn(move || {
        let _ = tx.send(wait(pid));
    }));
    let output = AsyncFd::new(output_read)?;
    let read = async {
        let mut data = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let mut ready = output.readable().await?;
            let result = ready.try_io(|fd| {
                let n =
                    unsafe { libc::read(fd.as_raw_fd(), chunk.as_mut_ptr().cast(), chunk.len()) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            });
            match result {
                Ok(Ok(0)) => return Ok(data),
                Ok(Ok(n)) => {
                    if n > limits.output_bytes.saturating_sub(data.len()) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "probe output limit",
                        ));
                    }
                    data.extend_from_slice(&chunk[..n]);
                }
                Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
                Ok(Err(e)) => return Err(e),
                Err(_) => continue,
            }
        }
    };
    let mut completion = Box::pin(rx);
    let mut joined = false;
    let operation = async {
        let data = read.await?;
        let status = (&mut completion).await;
        joined = true;
        let status = status.map_err(io::Error::other)??;
        match status {
            0 => Ok(data),
            EXIT_DEADLINE => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "handoff probe supervisor timed out",
            )),
            _ => Err(io::Error::other(format!(
                "self-description supervisor status {status}"
            ))),
        }
    };
    let result = tokio::select! {
        result=tokio::time::timeout(limits.timeout,operation)=>result.unwrap_or_else(|_|Err(io::Error::new(io::ErrorKind::TimedOut,"handoff probe timed out"))),
        _=cancel=>Err(io::Error::new(io::ErrorKind::Interrupted,"handoff probe cancelled")),
    };
    guard.control.take();
    if !joined {
        completion.await.map_err(io::Error::other)??;
    }
    result
}
struct CancelOnDrop {
    control: Option<OwnedFd>,
    pid: i32,
    waiter: Option<std::thread::JoinHandle<()>>,
}
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.control.take();
        if let Some(waiter) = self.waiter.take() {
            let _ = waiter.join();
        } else {
            let _ = wait(self.pid);
        }
    }
}
fn wait(pid: i32) -> io::Result<i32> {
    let mut status = 0;
    loop {
        let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
        if rc == pid {
            return Ok(if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status)
            } else {
                255
            });
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}
