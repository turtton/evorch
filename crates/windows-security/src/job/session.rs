//! Pipe and Job ownership across the suspended-to-running transition.
use super::{ProcessGroup, suspended::Suspended};
use crate::denied;
use std::{io, os::windows::io::AsHandle, time::Duration};

pub struct Pipes {
    pub input: io::PipeWriter,
    pub output: io::PipeReader,
    pub error: io::PipeReader,
    pub group: ProcessGroup,
}

/// The leader and every Job member are gone. File cleanup is distinct
/// from the proof needed to retire the spawn ledger entry.
pub struct Retired {
    pub cleanup: io::Result<()>,
}

#[derive(Default)]
pub(crate) struct PipeSession {
    process: Option<Suspended>,
    control: Option<ProcessGroup>,
    resumed: bool,
}

impl PipeSession {
    pub(crate) fn start(
        &mut self,
        create: impl FnOnce(&io::PipeReader, &io::PipeWriter, &io::PipeWriter) -> io::Result<Suspended>,
        verify: impl FnOnce(&Suspended) -> io::Result<()>,
    ) -> io::Result<Pipes> {
        if self.process.is_some() {
            return Err(denied());
        }
        let (stdin, input) = io::pipe()?;
        let (output, stdout) = io::pipe()?;
        let (error, stderr) = io::pipe()?;
        let child = self.process.insert(create(&stdin, &stdout, &stderr)?);
        verify(child)?;
        let group = ProcessGroup::from_job(child.process.as_handle(), child.job.try_clone()?)?;
        self.control = Some(group.clone());
        Ok(Pipes {
            input,
            output,
            error,
            group,
        })
    }

    /// The caller holds spawn admission through registration and resume.
    pub fn resume(&mut self) -> io::Result<()> {
        if self.resumed
            || self
                .control
                .as_ref()
                .and_then(ProcessGroup::leader)
                .is_none()
        {
            return Err(denied());
        }
        self.process.as_ref().ok_or_else(denied)?.resume()?;
        self.resumed = true;
        Ok(())
    }

    pub(crate) fn resumed(&self) -> bool {
        self.resumed
    }

    pub fn wait(&self, timeout: Duration) -> io::Result<u32> {
        if !self.resumed {
            return Err(denied());
        }
        self.process.as_ref().ok_or_else(denied)?.wait(timeout)
    }

    pub(crate) fn finish(&mut self) -> io::Result<()> {
        let proof = self.process.as_ref().map_or(Ok(()), Suspended::retire);
        if let Some(group) = self.control.take() {
            group.release();
        }
        drop(self.process.take());

        proof
    }
}

impl Drop for PipeSession {
    fn drop(&mut self) {
        if let Err(e) = self.finish() {
            eprintln!("could not retire Windows Job: {e}");
        }
    }
}
