//! Probe the mapped build or a verified, locally configured installation.
//! A job closes the whole probe tree on cancellation, timeout or dropped future.
use super::{ProbeLimits, Source};
use core_instance::handoff::PinnedImage;
use std::{future::Future, io, os::windows::io::BorrowedHandle, path::Path, process::Stdio};
use tokio::{io::AsyncReadExt, process::Command};
use windows_security::job;

pub(super) async fn probe(
    path: &Path,
    source: Source,
    limits: ProbeLimits,
    cancel: impl Future<Output = ()>,
) -> io::Result<(Vec<u8>, PinnedImage)> {
    let image = path.to_owned();
    let request = async {
        // Dropping the future closes this channel even during a blocking
        // file read. Between blocks the worker also checks the original budget.
        let (owner, lifetime) = tokio::sync::oneshot::channel::<()>();
        let deadline = std::time::Instant::now() + limits.timeout;
        let pins = tokio::task::spawn_blocking(move || {
            let mut check = || {
                if owner.is_closed() {
                    Err(io::ErrorKind::Interrupted.into())
                } else if std::time::Instant::now() >= deadline {
                    Err(io::ErrorKind::TimedOut.into())
                } else {
                    Ok(())
                }
            };
            match source {
                Source::Direct => PinnedImage::same_build(&image, &mut check),
                Source::Configured(id) => PinnedImage::configured(&id, &image, &mut check),
                Source::Resolved { id, root } => {
                    check()?;
                    let directory = windows_security::installation::Directory::pin(&root)?;
                    let pins = PinnedImage::configured(&id, &image, &mut check)?;
                    // PinnedImage holds the whole parent chain even after
                    // the directory verifier drops, through reprobe and exec.
                    directory.require_member(pins.path())?;
                    check()?;
                    Ok(pins)
                }
            }
        })
        .await
        .map_err(io::Error::other)??;
        drop(lifetime);
        if std::time::Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut command = Command::new(pins.path());
        command
            .current_dir(pins.path().parent().ok_or(io::ErrorKind::InvalidInput)?)
            .arg("--describe-handoff")
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        job::apply_launch_policy(command.as_std_mut());
        let mut child = command.spawn()?;
        let raw = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("probe exited early"))?;
        // SAFETY: the suspended child owns this handle throughout assignment.
        let _job = job::assign(&unsafe { BorrowedHandle::borrow_raw(raw) })?;
        let mut output = Vec::new();
        child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing probe output"))?
            .take(limits.output_bytes as u64 + 1)
            .read_to_end(&mut output)
            .await?;
        if output.len() > limits.output_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "probe output too large",
            ));
        }
        if !child.wait().await?.success() {
            return Err(io::Error::other("handoff probe failed"));
        }
        Ok((output, pins))
    };
    tokio::select! {
        biased;
        _ = cancel => Err(io::ErrorKind::Interrupted.into()),
        result = tokio::time::timeout(limits.timeout, request) => result.map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?,
    }
}
