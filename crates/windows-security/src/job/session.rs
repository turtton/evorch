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
    consumers: Vec<Suspended>,
    control: Option<ProcessGroup>,
    state: State,
}

impl JobSession {
    pub(crate) const MAX_PIPELINE_STAGES: usize = 4;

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

    /// Wire adjacent primaries directly, retaining all suspended leaders
    /// in this session even when a later creation or verification fails.
    pub(crate) fn start_pipeline<T>(
        &mut self,
        first: impl FnOnce(&io::PipeReader, &io::PipeWriter, &io::PipeWriter) -> io::Result<Suspended>,
        tail: impl ExactSizeIterator<Item = T>,
        mut next: impl FnMut(
            T,
            &io::PipeReader,
            &io::PipeWriter,
            &io::PipeWriter,
            OwnedHandle,
        ) -> io::Result<Suspended>,
        verify: impl FnOnce(&Suspended, &[Suspended]) -> io::Result<()>,
    ) -> io::Result<Pipes> {
        let count = tail.len();
        if !(1..Self::MAX_PIPELINE_STAGES).contains(&count) {
            return Err(denied());
        }
        self.prepare(|session, input, output, error| {
            session.consumers.reserve_exact(count);
            let (mut rx, tx) = io::pipe()?;
            let producer = session.process.insert(first(input, &tx, error)?);
            drop(tx);
            for (i, stage) in tail.enumerate() {
                let edge = (i + 1 < count).then(io::pipe).transpose()?;
                let out = edge.as_ref().map_or(output, |(_, tx)| tx);
                session
                    .consumers
                    .push(next(stage, &rx, out, error, producer.job.try_clone()?)?);
                // No other stage may keep the reader or its writer alive.
                drop(rx);
                let Some((reader, _)) = edge else { break };
                rx = reader;
            }
            if session.consumers.len() != count {
                return Err(denied());
            }
            verify(producer, &session.consumers)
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

    pub(crate) fn resume_with<G>(
        &mut self,
        mut before_resume: impl FnMut() -> io::Result<G>,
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
        // Release the cancellation guard between resumes, while the
        // caller retains a single spawn admission for the whole Job.
        for consumer in self.consumers.iter().rev() {
            let _guard = before_resume()?;
            consumer.resume()?;
            // If the producer cannot resume, a verified consumer may
            // already have written scratch. Preserve its ownership proof.
            self.state = State::ConsumerRunning;
        }
        let _guard = before_resume()?;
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
        let mut code = self.process.as_ref().ok_or_else(denied)?.wait(timeout)?;
        for consumer in &self.consumers {
            let status = consumer.wait(timeout.saturating_sub(start.elapsed()))?;
            // Report the first failure, even when the last reader
            // successfully processed an empty stream.
            if code == 0 {
                code = status;
            }
        }
        Ok(code)
    }

    pub(crate) fn finish(&mut self) -> io::Result<()> {
        let mut result = self.process.as_ref().map_or(Ok(()), Suspended::retire);
        for consumer in &self.consumers {
            // Evaluate every retirement, including after an earlier error.
            result = result.and(consumer.retire());
        }
        if let Some(group) = self.control.take() {
            group.release();
        }
        self.consumers.clear();
        drop(self.process.take());
        result
    }
}

impl Drop for JobSession {
    fn drop(&mut self) {
        if let Err(e) = self.finish() {
            eprintln!("could not retire Windows Job: {e}");
        }
    }
}
