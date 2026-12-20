//! Process and Job ownership across the suspended-to-running transition.
use super::{ProcessGroup, suspended::Suspended};
use crate::denied;
use std::{
    io,
    os::windows::io::{AsHandle, OwnedHandle},
    time::{Duration, Instant},
};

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

#[derive(Default, PartialEq, Eq)]
enum State {
    #[default]
    Suspended,
    Aborted,
    ConsumerRunning,
    Running,
}

#[derive(Default)]
pub(crate) struct JobSession {
    process: Option<Suspended>,
    consumer: Option<Suspended>,
    control: Option<ProcessGroup>,
    state: State,
}

impl JobSession {
    pub(crate) fn start(
        &mut self,
        create: impl FnOnce(&io::PipeReader, &io::PipeWriter, &io::PipeWriter) -> io::Result<Suspended>,
        verify: impl FnOnce(&Suspended) -> io::Result<()>,
    ) -> io::Result<Pipes> {
        self.prepare(|session, input, output, error| {
            let child = session.process.insert(create(input, output, error)?);
            verify(child)
        })
    }

    /// Register both primaries under a single Job. No pipe or resume
    /// capability is returned until both have been verified. A failure
    /// at any step still leaves every child owned by this session.
    pub(crate) fn start_pipeline(
        &mut self,
        first: impl FnOnce(&io::PipeReader, &io::PipeWriter, &io::PipeWriter) -> io::Result<Suspended>,
        second: impl FnOnce(
            &io::PipeReader,
            &io::PipeWriter,
            &io::PipeWriter,
            OwnedHandle,
        ) -> io::Result<Suspended>,
        verify: impl FnOnce(&Suspended, &Suspended) -> io::Result<()>,
    ) -> io::Result<Pipes> {
        self.prepare(|session, input, output, error| {
            let (rx, tx) = io::pipe()?;
            let producer = session.process.insert(first(input, &tx, error)?);
            drop(tx);
            let consumer =
                session
                    .consumer
                    .insert(second(&rx, output, error, producer.job.try_clone()?)?);
            drop(rx);
            verify(producer, consumer)
        })
    }

    fn prepare(
        &mut self,
        launch: impl FnOnce(
            &mut Self,
            &io::PipeReader,
            &io::PipeWriter,
            &io::PipeWriter,
        ) -> io::Result<()>,
    ) -> io::Result<Pipes> {
        if self.process.is_some() {
            return Err(denied());
        }
        let (stdin, input) = io::pipe()?;
        let (output, stdout) = io::pipe()?;
        let (error, stderr) = io::pipe()?;
        launch(self, &stdin, &stdout, &stderr)?;
        let group = self.control()?;
        Ok(Pipes {
            input,
            output,
            error,
            group,
        })
    }

    pub(crate) fn start_terminal(
        &mut self,
        create: impl FnOnce() -> io::Result<Suspended>,
        verify: impl FnOnce(&Suspended) -> io::Result<()>,
    ) -> io::Result<ProcessGroup> {
        if self.process.is_some() {
            return Err(denied());
        }
        let child = self.process.insert(create()?);
        verify(child)?;
        self.control()
    }

    fn control(&mut self) -> io::Result<ProcessGroup> {
        let child = self.process.as_ref().ok_or_else(denied)?;
        let group = ProcessGroup::from_job(child.process.as_handle(), child.job.try_clone()?)?;
        self.control = Some(group.clone());
        Ok(group)
    }

    /// The caller holds spawn admission through registration and resume.
    pub fn resume(&mut self) -> io::Result<()> {
        self.resume_with(|| Ok(()))
    }

    pub(crate) fn resume_with(
        &mut self,
        mut before_resume: impl FnMut() -> io::Result<()>,
    ) -> io::Result<()> {
        if self.state != State::Suspended
            || self
                .control
                .as_ref()
                .and_then(ProcessGroup::leader)
                .is_none()
        {
            return Err(denied());
        }
        // A failed attempt cannot be retried. Only a successful resume
        // can authorize cleanup under the verified child's owner.
        self.state = State::Aborted;
        if let Some(consumer) = &self.consumer {
            before_resume()?;
            consumer.resume()?;
            // If the producer cannot resume, a verified consumer may
            // already have written scratch. Preserve its ownership proof.
            self.state = State::ConsumerRunning;
        }
        before_resume()?;
        self.process.as_ref().ok_or_else(denied)?.resume()?;
        self.state = State::Running;
        Ok(())
    }

    pub(crate) fn resumed(&self) -> bool {
        matches!(self.state, State::ConsumerRunning | State::Running)
    }

    pub fn wait(&self, timeout: Duration) -> io::Result<u32> {
        if self.state != State::Running {
            return Err(denied());
        }
        let start = Instant::now();
        let code = self.process.as_ref().ok_or_else(denied)?.wait(timeout)?;
        let Some(consumer) = &self.consumer else {
            return Ok(code);
        };
        let last = consumer.wait(timeout.saturating_sub(start.elapsed()))?;
        // An upstream error (e.g. refused input) must stay visible even
        // when the consumer successfully processed an empty stream.
        Ok(if code == 0 { last } else { code })
    }

    pub(crate) fn finish(&mut self) -> io::Result<()> {
        let first = self.process.as_ref().map_or(Ok(()), Suspended::retire);
        let second = self.consumer.as_ref().map_or(Ok(()), Suspended::retire);
        if let Some(group) = self.control.take() {
            group.release();
        }
        drop(self.consumer.take());
        drop(self.process.take());
        first.and(second)
    }
}

impl Drop for JobSession {
    fn drop(&mut self) {
        if let Err(e) = self.finish() {
            eprintln!("could not retire Windows Job: {e}");
        }
    }
}
