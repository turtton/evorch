//! Probe only a verified, pinned copy of the currently mapped executable.
//! A job closes the whole probe tree on cancellation, timeout or dropped future.
use super::ProbeLimits;
use core_instance::handoff::PinnedImage;
use std::{future::Future, io, os::windows::io::BorrowedHandle, path::Path, process::Stdio};
use tokio::{io::AsyncReadExt, process::Command};
use windows_security::job;

pub(super) async fn probe(
    path: &Path,
    limits: ProbeLimits,
    cancel: impl Future<Output = ()>,
) -> io::Result<(Vec<u8>, PinnedImage)> {
    let image = path.to_owned();
    let request = async {
        let pins = tokio::task::spawn_blocking(move || PinnedImage::compatible(&image))
            .await
            .map_err(io::Error::other)??;
        let mut command = Command::new(pins.path());
        command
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
